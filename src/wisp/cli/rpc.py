"""JSONL stdin/stdout adapter for Wisp's shared RPC command host."""

from __future__ import annotations

import gc
import inspect
import os
import signal
import sys
from collections.abc import AsyncIterator, Callable, Iterator
from contextlib import AsyncExitStack, contextmanager
from pathlib import Path
from queue import Queue
from threading import Thread
from typing import TYPE_CHECKING, Any, cast

import anyio
from anyio.streams.memory import MemoryObjectSendStream

from wisp import __version__
from wisp.rpc.framing import encode_rpc_frame
from wisp.rpc.protocol import (
    MAX_HANDSHAKE_FRAME_BYTES,
    MAX_LIVE_RPC_FRAME_BYTES,
    SUPPORTED_RPC_CAPABILITIES,
    RpcHandshakeAccepted,
    RpcHandshakeResponse,
    RpcTransportLimits,
)

from . import rpc_transport as _rpc_transport

if TYPE_CHECKING:
    from wisp.cli.startup_pipe import StartupPreviewPipe
    from wisp.config.runtime import WispConfig
    from wisp.events import WispEvent
    from wisp.rpc.configuration import _ConfigOverrides
    from wisp.rpc.coordinator import _RpcControlEvent
    from wisp.rpc.host import RpcHost as RpcHost
    from wisp.rpc.host import build_session_runtime as build_session_runtime
    from wisp.runtime.api import WispRuntime


def __getattr__(name: str) -> object:
    if name in {"RpcHost", "build_session_runtime"}:
        import wisp.rpc.host as _rpc_host

        value = getattr(_rpc_host, name)
        globals()[name] = value
        return value
    raise AttributeError(f"module {__name__!r} has no attribute {name!r}")


_RPC_CAPABILITIES: tuple[str, ...] = SUPPORTED_RPC_CAPABILITIES
_RPC_TRANSPORT_LIMITS = RpcTransportLimits(
    max_client_frame_bytes=MAX_LIVE_RPC_FRAME_BYTES,
    max_server_frame_bytes=MAX_LIVE_RPC_FRAME_BYTES,
)
# Commands may contain a full negotiated frame. Keep only one parsed control
# event ahead of the coordinator so the per-frame limit also bounds aggregate
# transport memory under downstream backpressure.
_RPC_CONTROL_STREAM_BUFFER_SIZE = 1
# Closing the terminal sends SIGHUP to the frontend's process group, which includes
# this backend, and process supervisors send SIGTERM. Either would otherwise
# end the process before it stops the managed processes it started, which run in
# their own sessions and would keep running.
_SHUTDOWN_SIGNALS = tuple(
    signum for signum in (getattr(signal, "SIGHUP", None), signal.SIGTERM) if signum is not None
)
_MAX_RPC_STARTUP_ERROR_CHARS = 1_000
_LARGE_SESSION_BYTES = 8 * 1024 * 1024
_DEFAULT_GC_THRESHOLDS = (700, 10, 10)
# A 50k-message resume through the first reply takes about 130 generation-1
# collections. Leave room for the live transcript to settle before a full scan.
_RESUME_GC_THRESHOLDS = (700, 10, 192)


def _write_json_event(event: WispEvent) -> None:
    _write_rpc_frame(
        encode_rpc_frame(event, max_frame_bytes=_RPC_TRANSPORT_LIMITS.max_server_frame_bytes)
    )


def _write_startup_error(message: str) -> None:
    """Write a bounded error after negotiation but before the RPC host owns output."""
    from wisp.events import ErrorEvent

    if len(message) > _MAX_RPC_STARTUP_ERROR_CHARS:
        message = f"{message[: _MAX_RPC_STARTUP_ERROR_CHARS - 3]}..."
    _write_json_event(ErrorEvent(message=message))


async def _render_json_events(
    events: AsyncIterator[WispEvent],
    *,
    write_event: Callable[[WispEvent], None] = _write_json_event,
) -> None:
    from . import output as _cli_output

    await _cli_output._render_json_events(events, write_event=write_event)


async def _run_rpc(
    config: WispConfig,
    all_tools: bool = False,
    allow_read_tools: bool = False,
    allowed_tools: tuple[str, ...] = (),
    resume: str | None = None,
    continue_latest: bool = False,
    approve_unsafe_tools: bool = False,
    max_tool_iterations: int | None = None,
    startup_trusted: bool = False,
    config_overrides: _ConfigOverrides | None = None,
    project_context_root: Path | None = None,
    *,
    handshake_complete: bool = False,
    negotiated_capabilities: tuple[str, ...] = (),
    startup_preview: StartupPreviewPipe | None = None,
    auto_command_read_dir: Path | None = None,
    cwd: Path | None = None,
) -> None:
    try:
        if not handshake_complete:
            handshake = await _negotiate_rpc_connection()
            if not handshake:
                return
            if isinstance(handshake, RpcHandshakeAccepted):
                negotiated_capabilities = handshake.capabilities
        # The host connects MCP servers once it is serving, so a resumed session's
        # transcript does not wait for the slowest server.
        if TYPE_CHECKING:
            runtime_builder = build_session_runtime
        else:
            runtime_builder = sys.modules[__name__].build_session_runtime
        runtime_params = inspect.signature(runtime_builder).parameters
        runtime_kwargs: dict[str, Any] = {"connect_mcp": False}
        if "project_root" in runtime_params:
            runtime_kwargs["project_root"] = project_context_root
        if "trusted" in runtime_params:
            runtime_kwargs["trusted"] = startup_trusted
        runtime = await runtime_builder(config, **runtime_kwargs)
        # The receiver stays open through runtime.aclose(), so a second signal sent while
        # cleanup runs waits in its queue instead of ending the process mid-cleanup.
        with _shutdown_signal_receiver() as shutdown_signals:
            try:
                await _run_rpc_with_runtime(
                    config,
                    runtime,
                    all_tools=all_tools,
                    allow_read_tools=allow_read_tools,
                    allowed_tools=allowed_tools,
                    resume=resume,
                    continue_latest=continue_latest,
                    approve_unsafe_tools=approve_unsafe_tools,
                    max_tool_iterations=max_tool_iterations,
                    startup_trusted=startup_trusted,
                    config_overrides=config_overrides,
                    project_context_root=project_context_root,
                    shutdown_signals=shutdown_signals,
                    negotiated_capabilities=negotiated_capabilities,
                    startup_preview=startup_preview,
                    auto_command_read_dir=auto_command_read_dir,
                    cwd=cwd,
                )
            finally:
                await runtime.aclose()
    finally:
        if startup_preview is not None:
            startup_preview.stream.close()


@contextmanager
def _shutdown_signal_receiver() -> Iterator[AsyncIterator[int] | None]:
    """Receive shutdown signals as events where the platform supports it."""

    if os.name != "posix":
        yield None
        return
    with anyio.open_signal_receiver(*_SHUTDOWN_SIGNALS) as signals:
        yield signals


async def _stop_on_signal(signals: AsyncIterator[int], scope: anyio.CancelScope) -> None:
    async for _signum in signals:
        scope.cancel()
        return


async def _negotiate_rpc_connection() -> RpcHandshakeAccepted | None:
    return await _rpc_transport.read_rpc_stdin_handshake(
        _rpc_binary_stdin(),
        backend_package_version=__version__,
        supported_capabilities=_RPC_CAPABILITIES,
        limits=_RPC_TRANSPORT_LIMITS,
        write_response=_write_rpc_handshake,
    )


async def _run_rpc_with_runtime(
    config: WispConfig,
    runtime: WispRuntime,
    *,
    all_tools: bool = False,
    allow_read_tools: bool = False,
    allowed_tools: tuple[str, ...] = (),
    resume: str | None = None,
    continue_latest: bool = False,
    approve_unsafe_tools: bool = False,
    max_tool_iterations: int | None = None,
    startup_trusted: bool = False,
    config_overrides: _ConfigOverrides | None = None,
    project_context_root: Path | None = None,
    shutdown_signals: AsyncIterator[int] | None = None,
    negotiated_capabilities: tuple[str, ...] = (),
    startup_preview: StartupPreviewPipe | None = None,
    auto_command_read_dir: Path | None = None,
    cwd: Path | None = None,
) -> None:
    """Run the CLI's stdin/stdout adapter over the shared RPC host.

    A signal from ``shutdown_signals`` ends the run as if stdin had closed.
    """
    from wisp.rpc.coordinator import _RpcControlEvent
    from wisp.rpc.host import InProcessOptions

    from . import rpc_output as _rpc_output

    startup_error: Exception | None = None
    async with AsyncExitStack() as cleanup, anyio.create_task_group() as task_group:
        event_writer = _rpc_output.RpcEventWriter(_write_json_event, task_group)
        # Cancelled workers publish their terminal events while the task group exits.
        cleanup.callback(event_writer.close)

        async def render_events(events: AsyncIterator[WispEvent]) -> None:
            await _render_json_events(events, write_event=event_writer)

        stop_reader: anyio.Event | None = None
        if shutdown_signals is not None:
            task_group.start_soon(_stop_on_signal, shutdown_signals, task_group.cancel_scope)
        try:
            resolved_cwd = cwd if cwd is not None else Path.cwd()
            resuming = resume is not None or continue_latest
            if startup_preview is not None and not (startup_trusted and resuming):
                startup_preview.stream.close()
                startup_preview = None

            async def on_session_selected(selected: Path, session_id: str) -> None:
                if startup_preview is not None:
                    await _write_startup_preview(
                        startup_preview, resolved_cwd, selected, session_id
                    )
                await _tune_resume_gc(selected, cleanup)

            if TYPE_CHECKING:
                rpc_host = RpcHost
                runtime_builder = build_session_runtime
            else:
                rpc_host = sys.modules[__name__].RpcHost
                runtime_builder = sys.modules[__name__].build_session_runtime
            host = await rpc_host.create(
                config,
                runtime,
                options=InProcessOptions(
                    all_tools=all_tools,
                    allow_read_tools=allow_read_tools,
                    allowed_tools=allowed_tools,
                    resume=resume,
                    continue_latest=continue_latest,
                    approve_unsafe_tools=approve_unsafe_tools,
                    max_tool_iterations=max_tool_iterations,
                    startup_trusted=startup_trusted,
                    project_context_root=project_context_root,
                    cwd=resolved_cwd,
                    auto_command_read_dir=auto_command_read_dir,
                    negotiated_capabilities=negotiated_capabilities,
                ),
                write_event=event_writer,
                render_events=render_events,
                _on_session_selected=on_session_selected if resuming else None,
                # The CLI and TUI wake the agent: someone started this session to watch it.
                wake_by_default=True,
                config_overrides=config_overrides,
                runtime_builder=runtime_builder,
                outbound_frame_limit=_RPC_TRANSPORT_LIMITS.max_server_frame_bytes,
            )
            # The host's event callbacks form a cycle. Once the task group has
            # drained, release the session index and transcript before final GC.
            cleanup.callback(host.coordinator.reset_session_state)
            send, receive = anyio.create_memory_object_stream[_RpcControlEvent](
                _RPC_CONTROL_STREAM_BUFFER_SIZE
            )
            stop_reader = anyio.Event()
            task_group.start_soon(_read_rpc_stdin, send.clone(), stop_reader, event_writer)
            async with send, receive:
                await host.run_with_streams(receive, send=send, task_group=task_group)
        except Exception as exc:
            # Startup validation must reach the CLI as its original error type,
            # not be wrapped in a task-group ExceptionGroup.
            startup_error = exc
        finally:
            if stop_reader is not None:
                stop_reader.set()
            task_group.cancel_scope.cancel()
    if startup_error is not None:
        raise startup_error


async def _tune_resume_gc(selected: Path, cleanup: AsyncExitStack) -> None:
    """Space full-heap scans in the dedicated CLI backend for a large transcript.

    Args:
        selected (Path): Session pinned by the host before replay.
        cleanup (AsyncExitStack): Restores the process setting when the backend exits.
    """
    if sys.implementation.name != "cpython":
        return
    try:
        info = await anyio.to_thread.run_sync(selected.lstat, abandon_on_cancel=True)
    except OSError:
        # File size is only a hint. The session reader owns validation and errors.
        return
    if info.st_size < _LARGE_SESSION_BYTES or not gc.isenabled():
        return
    if gc.get_threshold() != _DEFAULT_GC_THRESHOLDS:
        return

    def restore() -> None:
        # Respect an explicit change made by the application during this run.
        if gc.get_threshold() == _RESUME_GC_THRESHOLDS:
            gc.set_threshold(*_DEFAULT_GC_THRESHOLDS)

    cleanup.callback(restore)
    gc.set_threshold(*_RESUME_GC_THRESHOLDS)


async def _write_startup_preview(
    preview: StartupPreviewPipe, cwd: Path, selected: Path, session_id: str
) -> None:
    from wisp.cli.rpc_preview import read_startup_preview

    event = await read_startup_preview(preview, selected, session_id, cwd)
    preview.stream.close()
    if event is not None:
        _write_json_event(event)


async def _read_rpc_stdin(
    send: MemoryObjectSendStream[_RpcControlEvent],
    stop_reader: anyio.Event,
    write_event: Callable[[WispEvent], None] = _write_json_event,
) -> None:
    await _rpc_stdin_transport(write_event=write_event).read(send, stop_reader)


def _rpc_stdin_transport(
    *, write_event: Callable[[WispEvent], None] = _write_json_event
) -> _rpc_transport.RpcStdinTransport[_RpcControlEvent]:
    from wisp.rpc.coordinator import _RpcInputClosed, _RpcInputCommand

    return _rpc_transport.RpcStdinTransport(
        stdin=_rpc_binary_stdin(),
        write_event=write_event,
        input_command_factory=_RpcInputCommand,
        input_closed_factory=_RpcInputClosed,
        queue_factory=lambda maxsize: Queue(maxsize=maxsize),
        thread_factory=Thread,
        wait_readable=anyio.wait_readable,
        read_fd=os.read,
        max_frame_bytes=_RPC_TRANSPORT_LIMITS.max_client_frame_bytes,
    )


def _rpc_binary_stdin() -> _rpc_transport.RpcTextInput:
    return cast(_rpc_transport.RpcTextInput, getattr(sys.stdin, "buffer", sys.stdin))


def _write_rpc_handshake(response: RpcHandshakeResponse) -> None:
    frame = encode_rpc_frame(response, max_frame_bytes=MAX_HANDSHAKE_FRAME_BYTES)
    _write_rpc_frame(frame)


def _write_rpc_frame(frame: bytes) -> None:
    binary_stdout = getattr(sys.stdout, "buffer", None)
    if binary_stdout is None:
        sys.stdout.write(frame.decode("utf-8"))
        sys.stdout.flush()
        return
    binary_stdout.write(frame)
    binary_stdout.flush()
