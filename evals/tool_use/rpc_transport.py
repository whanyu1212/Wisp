"""Minimal subprocess JSONL RPC transport for evals and tests."""

from __future__ import annotations

import subprocess
import sys
from collections.abc import AsyncIterator, Callable, Mapping, Sequence
from pathlib import Path
from typing import Protocol

import anyio
from anyio.abc import Process
from pydantic import ValidationError

from wisp import __version__
from wisp.events import KnownWispEvent, wisp_event_from_json
from wisp.rpc.commands import RpcCommand
from wisp.rpc.framing import (
    RpcFrameError,
    decode_rpc_object,
    encode_rpc_frame,
    pop_rpc_frame,
    require_complete_rpc_stream,
)
from wisp.rpc.protocol import (
    MAX_HANDSHAKE_FRAME_BYTES,
    MAX_LIVE_RPC_FRAME_BYTES,
    RpcHandshakeAccepted,
    RpcHandshakeRejected,
    RpcHandshakeRequest,
    RpcHandshakeResponseAdapter,
    RpcTransportLimits,
    validate_rpc_handshake_response,
)

_SUBPROCESS_CLOSE_TIMEOUT_SECONDS = 2
# Matches the Rust TUI: the backend answers before building its runtime, but a first
# launch after install compiles bytecode and can take several seconds.
_SUBPROCESS_HANDSHAKE_TIMEOUT_SECONDS = 30


class RpcTransport(Protocol):
    """Transport used to send RPC commands and receive typed events."""

    async def send(self, command: RpcCommand) -> None:
        """Send one typed RPC command."""

    def events(self) -> AsyncIterator[KnownWispEvent]:
        """Yield typed Wisp events from the RPC event stream."""

    async def close(self) -> None:
        """Close the underlying transport."""


class RpcHandshakeError(RuntimeError):
    """The external backend rejected or violated RPC negotiation.

    ``code`` is the backend's rejection code, ``"backend_version_mismatch"`` when
    the backend is a different Wisp release, or None for other contract violations.
    """

    def __init__(self, message: str, *, code: str | None = None) -> None:
        super().__init__(message)
        self.code = code


class RpcProtocolError(RuntimeError):
    """The negotiated external RPC stream violated its framing or type contract."""


class JsonlSubprocessRpcTransport:
    """Subprocess transport for `wisp --mode rpc` JSONL stdin/stdout."""

    def __init__(
        self,
        process: Process,
        request: RpcHandshakeRequest,
        *,
        expected_backend_version: str | None = __version__,
    ) -> None:
        self._process = process
        self._request = request
        self._expected_backend_version = expected_backend_version
        self._limits = RpcTransportLimits(
            max_client_frame_bytes=MAX_LIVE_RPC_FRAME_BYTES,
            max_server_frame_bytes=MAX_LIVE_RPC_FRAME_BYTES,
        )
        self._stdout_buffer = bytearray()
        self._close_lock = anyio.Lock()
        self._closed = False
        self._close_error: RuntimeError | None = None

    @classmethod
    async def start(
        cls,
        command: Sequence[str] | None = None,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        stderr: int | None = subprocess.DEVNULL,
        handshake_request: RpcHandshakeRequest | None = None,
        expected_backend_version: str | None = __version__,
    ) -> JsonlSubprocessRpcTransport:
        """Start a subprocess running Wisp RPC mode.

        Stderr defaults to ``DEVNULL`` so an undrained stderr pipe cannot block
        the RPC event stream. Pass ``stderr=subprocess.PIPE`` only if another
        task will drain it.

        The live protocol takes additive changes in place within a protocol
        version, so only the same Wisp release is guaranteed to agree on every
        event. The backend must therefore report ``expected_backend_version``,
        which defaults to this package's own version; pass None to accept any
        release that negotiates the protocol.

        Raises:
            RpcHandshakeError: The backend rejected negotiation, violated the
                offered contract, or reported a different package version
                (``code`` is ``"backend_version_mismatch"``).
        """

        selected_command = tuple(command) if command is not None else _default_rpc_command()
        process = await anyio.open_process(
            selected_command,
            cwd=str(cwd) if cwd is not None else None,
            env=dict(env) if env is not None else None,
            stderr=stderr,
        )
        request = handshake_request or RpcHandshakeRequest(
            frontend_name="wisp-python",
            frontend_version=__version__,
            supported_capabilities=(),
            required_capabilities=(),
        )
        transport = cls(process, request, expected_backend_version=expected_backend_version)
        try:
            await transport._perform_handshake()
        except BaseException:
            with anyio.CancelScope(shield=True):
                await transport.close()
            raise
        return transport

    async def send(self, command: RpcCommand) -> None:
        """Send one command as a JSONL line to subprocess stdin."""

        if self._process.stdin is None:
            raise RuntimeError("RPC subprocess stdin is closed")
        frame = command.to_json_line().encode("utf-8")
        payload = frame[:-1] if frame.endswith(b"\n") else frame
        if len(payload) > self._limits.max_client_frame_bytes:
            raise RpcProtocolError(
                f"RPC command exceeds the {self._limits.max_client_frame_bytes}-byte limit"
            )
        await self._process.stdin.send(frame)

    async def close(self) -> None:
        """Close the subprocess through bounded graceful, terminate, and kill stages."""

        with anyio.CancelScope(shield=True):
            async with self._close_lock:
                if self._closed:
                    if self._close_error is not None:
                        raise self._close_error
                    return
                if self._process.stdin is not None:
                    await self._process.stdin.aclose()
                if await self._wait_for_exit():
                    self._closed = True
                    return
                self._signal_process(self._process.terminate)
                if await self._wait_for_exit():
                    self._closed = True
                    return
                self._signal_process(self._process.kill)
                if await self._wait_for_exit():
                    self._closed = True
                    return
                error = RuntimeError("RPC subprocess did not exit after kill")
                self._closed = True
                self._close_error = error
                raise error

    async def _wait_for_exit(self) -> bool:
        if self._process.returncode is not None:
            return True
        with anyio.move_on_after(_SUBPROCESS_CLOSE_TIMEOUT_SECONDS) as scope:
            await self._process.wait()
        return not scope.cancel_called

    def _signal_process(self, signal: Callable[[], None]) -> None:
        if self._process.returncode is not None:
            return
        try:
            signal()
        except ProcessLookupError:
            pass

    def events(self) -> AsyncIterator[KnownWispEvent]:
        """Yield typed events parsed from subprocess stdout."""

        return self._events()

    async def _events(self) -> AsyncIterator[KnownWispEvent]:
        if self._process.stdout is None:
            return
        buffer = self._stdout_buffer
        self._stdout_buffer = bytearray()
        while True:
            while True:
                try:
                    frame = pop_rpc_frame(
                        buffer,
                        max_frame_bytes=self._limits.max_server_frame_bytes,
                    )
                except RpcFrameError as exc:
                    raise RpcProtocolError(str(exc)) from exc
                if frame is None:
                    break
                if not frame:
                    raise RpcProtocolError("Backend emitted an empty RPC event frame")
                try:
                    decode_rpc_object(
                        frame,
                        max_frame_bytes=self._limits.max_server_frame_bytes,
                    )
                    yield wisp_event_from_json(frame.decode("utf-8"))
                except RpcProtocolError:
                    raise
                except (RpcFrameError, ValidationError, ValueError) as exc:
                    raise RpcProtocolError("Backend emitted an invalid RPC event") from exc
            try:
                chunk = await self._process.stdout.receive()
            except anyio.EndOfStream:
                break
            if not chunk:
                break
            buffer.extend(chunk)
        try:
            require_complete_rpc_stream(buffer)
        except RpcFrameError as exc:
            raise RpcProtocolError(str(exc)) from exc

    async def _perform_handshake(self) -> None:
        if self._process.stdin is None or self._process.stdout is None:
            raise RpcHandshakeError("RPC subprocess has no handshake streams")
        try:
            with anyio.fail_after(_SUBPROCESS_HANDSHAKE_TIMEOUT_SECONDS):
                await self._process.stdin.send(
                    encode_rpc_frame(self._request, max_frame_bytes=MAX_HANDSHAKE_FRAME_BYTES)
                )
                while True:
                    try:
                        frame = pop_rpc_frame(
                            self._stdout_buffer,
                            max_frame_bytes=MAX_HANDSHAKE_FRAME_BYTES,
                        )
                    except RpcFrameError as exc:
                        raise RpcHandshakeError(str(exc)) from exc
                    if frame is not None:
                        break
                    try:
                        chunk = await self._process.stdout.receive()
                    except anyio.EndOfStream as exc:
                        raise RpcHandshakeError("RPC backend closed before handshake") from exc
                    if not chunk:
                        raise RpcHandshakeError("RPC backend closed before handshake")
                    self._stdout_buffer.extend(chunk)
        except TimeoutError as exc:
            raise RpcHandshakeError("RPC backend did not complete handshake in time") from exc
        try:
            decode_rpc_object(frame, max_frame_bytes=MAX_HANDSHAKE_FRAME_BYTES)
            response = RpcHandshakeResponseAdapter.validate_json(frame)
        except (RpcFrameError, ValidationError, ValueError) as exc:
            raise RpcHandshakeError("RPC backend returned an invalid handshake response") from exc
        if isinstance(response, RpcHandshakeRejected):
            raise RpcHandshakeError(response.message, code=response.code)
        assert isinstance(response, RpcHandshakeAccepted)
        if (
            self._expected_backend_version is not None
            and response.backend_package_version != self._expected_backend_version
        ):
            # Fail at connect time, not on the first event the other release
            # decodes differently. Mirrors the Rust TUI's backend version check.
            raise RpcHandshakeError(
                f"RPC backend package version {response.backend_package_version!r} does not "
                f"match the required version {self._expected_backend_version!r}; use the "
                "same Wisp release for the backend and this client",
                code="backend_version_mismatch",
            )
        try:
            validate_rpc_handshake_response(self._request, response)
        except ValueError as exc:
            raise RpcHandshakeError(str(exc)) from exc
        self._limits = response.limits


def _default_rpc_command() -> tuple[str, ...]:
    return (sys.executable, "-m", "wisp", "--mode", "rpc")
