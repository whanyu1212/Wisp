from __future__ import annotations

import asyncio
from collections.abc import AsyncIterator
from dataclasses import dataclass, field, replace
from functools import partial
from pathlib import Path
from typing import Self, cast

import anyio
from anyio.abc import TaskGroup
from anyio.streams.memory import MemoryObjectReceiveStream, MemoryObjectSendStream
from pytest import MonkeyPatch

from wisp.coding import CodingSession
from wisp.coding.prompt import resolve_project_context_root
from wisp.config.runtime import WispConfig
from wisp.events import KnownWispEvent, WispEvent
from wisp.rpc.commands import ParsedRpcCommand, RpcCommand
from wisp.rpc.configuration import _ConfigOverrides, _RpcConfigureOverrides
from wisp.rpc.coordinator import (
    RpcCoordinator,
    _RpcControlEvent,
    _RpcDispatchResult,
    _RpcInputClosed,
    _RpcInputCommand,
    _RpcRunningCommand,
    _RpcSessionState,
)
from wisp.rpc.execution import RpcCommandExecutor
from wisp.rpc.host import InProcessOptions, RpcHost, build_session_runtime
from wisp.runtime.api import WispRuntime
from wisp.runtime.extensions import build_runtime
from wisp.sessions.jsonl import JsonlSessionStore
from wisp.trust.records import trusted_noninteractive


class RecordingEventWriter:
    def __init__(self) -> None:
        self.events: list[WispEvent] = []

    def __call__(self, event: WispEvent) -> None:
        self.events.append(event)

    async def render_events(self, stream: AsyncIterator[WispEvent]) -> None:
        async for event in stream:
            self.events.append(event)


class InProcessRpcHost:
    """Test-only in-process harness driving ``RpcHost`` over AnyIO memory streams."""

    def __init__(
        self,
        *,
        host: RpcHost,
        control_send: MemoryObjectSendStream[_RpcControlEvent],
        host_control_send: MemoryObjectSendStream[_RpcControlEvent],
        control_receive: MemoryObjectReceiveStream[_RpcControlEvent],
        event_send: MemoryObjectSendStream[KnownWispEvent],
        event_receive: MemoryObjectReceiveStream[KnownWispEvent],
    ) -> None:
        self.host = host
        self._control_send = control_send
        self._host_control_send = host_control_send
        self._control_receive = control_receive
        self._event_send = event_send
        self._event_receive = event_receive
        self._owner_task: asyncio.Task[None] | None = None
        self._owner_cancel_scope: anyio.CancelScope | None = None
        self._owner_started = anyio.Event()
        self._finished = anyio.Event()
        self._run_error: BaseException | None = None
        self._closed = False

    @classmethod
    async def start(
        cls,
        config: WispConfig,
        *,
        options: InProcessOptions | None = None,
        config_overrides: _ConfigOverrides | None = None,
        runtime: WispRuntime | None = None,
        wake_by_default: bool = False,
    ) -> Self:
        selected_options = options or InProcessOptions()
        owns_runtime = runtime is None
        resolved_runtime = (
            runtime
            if runtime is not None
            else await build_session_runtime(
                config,
                project_root=selected_options.project_context_root,
                trusted=selected_options.startup_trusted,
            )
        )
        event_send, event_receive = anyio.create_memory_object_stream[KnownWispEvent](1_024)

        def write_event(event: WispEvent) -> None:
            event_send.send_nowait(cast(KnownWispEvent, event))

        async def render_events(stream: AsyncIterator[WispEvent]) -> None:
            async for event in stream:
                await event_send.send(cast(KnownWispEvent, event))

        try:
            host = await RpcHost.create(
                config,
                resolved_runtime,
                options=selected_options,
                write_event=write_event,
                render_events=render_events,
                wake_by_default=wake_by_default,
                config_overrides=config_overrides,
            )
        except BaseException:
            await event_send.aclose()
            await event_receive.aclose()
            if owns_runtime:
                await resolved_runtime.aclose()
            raise

        control_send, control_receive = anyio.create_memory_object_stream[_RpcControlEvent](100)
        harness = cls(
            host=host,
            control_send=control_send,
            host_control_send=control_send.clone(),
            control_receive=control_receive,
            event_send=event_send,
            event_receive=event_receive,
        )
        try:
            harness._owner_task = asyncio.create_task(harness._run_owner())
            await harness._owner_started.wait()
        except BaseException:
            await harness.close()
            raise
        return harness

    @classmethod
    async def from_environment(
        cls,
        *,
        provider: str | None = None,
        model: str | None = None,
        session_dir: Path | None = None,
        auth_path: Path | None = None,
        options: InProcessOptions | None = None,
        wake_by_default: bool = False,
    ) -> Self:
        selected_options = options or InProcessOptions()
        cwd = (
            (selected_options.cwd or selected_options.project_context_root or Path.cwd())
            .expanduser()
            .resolve(strict=False)
        )
        project_root = (
            resolve_project_context_root(cwd)
            if selected_options.project_context_root is None
            else selected_options.project_context_root.expanduser().resolve(strict=False)
        )
        startup_trusted = await anyio.to_thread.run_sync(
            trusted_noninteractive, project_root, abandon_on_cancel=True
        )
        overrides = _ConfigOverrides(
            provider=provider,
            model=model,
            session_dir=session_dir,
            auth_path=auth_path,
        )
        config = await anyio.to_thread.run_sync(
            partial(overrides.build, trusted=startup_trusted, project_dir=project_root),
            abandon_on_cancel=True,
        )
        return await cls.start(
            config,
            options=replace(
                selected_options,
                startup_trusted=startup_trusted,
                project_context_root=project_root,
                cwd=cwd,
            ),
            config_overrides=overrides,
            wake_by_default=wake_by_default,
        )

    async def send(self, command: RpcCommand) -> None:
        await self._control_send.send(
            _RpcInputCommand(command=ParsedRpcCommand.from_known(command))
        )

    def events(self) -> AsyncIterator[KnownWispEvent]:
        return self._iter_events()

    async def _iter_events(self) -> AsyncIterator[KnownWispEvent]:
        async for event in self._event_receive:
            yield event

    async def _run_owner(self) -> None:
        try:
            with anyio.CancelScope() as owner_cancel_scope:
                self._owner_cancel_scope = owner_cancel_scope
                self._owner_started.set()
                try:
                    async with self._control_receive, self._host_control_send:
                        async with anyio.create_task_group() as task_group:
                            await self.host.run_with_streams(
                                self._control_receive,
                                send=self._host_control_send,
                                task_group=task_group,
                            )
                            task_group.cancel_scope.cancel()
                finally:
                    self._owner_cancel_scope = None
        except BaseException as exc:
            if not isinstance(exc, anyio.get_cancelled_exc_class()):
                self._run_error = exc
        finally:
            await self._event_send.aclose()
            self._finished.set()

    async def close(self) -> None:
        with anyio.CancelScope(shield=True):
            if self._closed:
                return
            self._closed = True
            if not self._finished.is_set():
                with anyio.move_on_after(2):
                    try:
                        await self._control_send.send(_RpcInputClosed())
                    except (anyio.BrokenResourceError, anyio.ClosedResourceError):
                        pass
                with anyio.move_on_after(2) as scope:
                    await self._finished.wait()
                if scope.cancel_called:
                    if self._owner_cancel_scope is not None:
                        self._owner_cancel_scope.cancel()
                    with anyio.move_on_after(2):
                        await self._finished.wait()
            await self._control_send.aclose()
            await self._event_receive.aclose()
            await self.host.runtime.aclose()
            await self._event_send.aclose()
            if self._run_error is not None:
                raise self._run_error


class ApprovalResolver:
    def resolve_approval(self, **_kwargs: object) -> bool:
        return False


class TrustResolver:
    async def resolve(self) -> bool:
        return True

    def resolve_request(self, **_kwargs: object) -> bool:
        return False


async def preserve_running_command(
    _command: ParsedRpcCommand,
    running: _RpcRunningCommand | None,
) -> _RpcDispatchResult:
    return _RpcDispatchResult(running)


async def reject_unexpected_command(_command: ParsedRpcCommand, message: str) -> None:
    raise AssertionError(message)


def rpc_command_type(command: dict[str, object]) -> str:
    return str(command.get("type"))


@dataclass
class RpcExecutorFixture:
    runtime: WispRuntime
    sessions: JsonlSessionStore
    agent: CodingSession
    session_state: _RpcSessionState
    coordinator: RpcCoordinator
    writer: RecordingEventWriter = field(default_factory=RecordingEventWriter)
    approval_policy: ApprovalResolver = field(default_factory=ApprovalResolver)
    trust_gate: TrustResolver = field(default_factory=TrustResolver)
    configure_overrides: _RpcConfigureOverrides = field(default_factory=_RpcConfigureOverrides)

    @property
    def events(self) -> list[WispEvent]:
        return self.writer.events

    def executor(
        self,
        *,
        task_group: TaskGroup,
        send: MemoryObjectSendStream[_RpcControlEvent],
    ) -> RpcCommandExecutor:
        return RpcCommandExecutor(
            agent=self.agent,
            runtime=self.runtime,
            sessions=self.sessions,
            session_state=self.session_state,
            task_group=task_group,
            send=send,
            approval_policy=self.approval_policy,
            trust_gate=self.trust_gate,
            configure_overrides=self.configure_overrides,
            coordinator=self.coordinator,
            write_event=self.writer,
            render_events=self.writer.render_events,
        )


async def build_rpc_executor_fixture(tmp_path: Path) -> RpcExecutorFixture:
    config = WispConfig(provider="fake", session_dir=tmp_path)
    runtime = await build_runtime(
        auth_path=config.auth_path,
        retry_policy=config.retry_policy,
    )
    sessions = JsonlSessionStore(tmp_path)
    agent = CodingSession(provider=runtime.providers.get("fake"), sessions=sessions)
    state = _RpcSessionState(None, (), 0)
    writer = RecordingEventWriter()
    return RpcExecutorFixture(
        runtime=runtime,
        sessions=sessions,
        agent=agent,
        session_state=state,
        coordinator=RpcCoordinator(state, completion_event_writer=writer),
        writer=writer,
    )


def guard_rpc_command_serialization(monkeypatch: MonkeyPatch) -> None:
    """Allow ingress accounting, but forbid flattening commands inside the executor."""
    from contextvars import ContextVar

    from wisp.rpc.commands import RpcCommandModel

    executing = ContextVar("rpc_execution", default=False)
    dispatch = RpcCommandExecutor.dispatch_parsed
    reject = RpcCommandExecutor.reject_parsed

    async def guarded_dispatch(
        self: RpcCommandExecutor,
        command: ParsedRpcCommand,
        running: _RpcRunningCommand | None,
    ) -> _RpcDispatchResult:
        token = executing.set(True)
        try:
            return await dispatch(self, command, running)
        finally:
            executing.reset(token)

    def guarded_reject(self: RpcCommandExecutor, command: ParsedRpcCommand, message: str) -> None:
        token = executing.set(True)
        try:
            return reject(self, command, message)
        finally:
            executing.reset(token)

    def guard_serializer(serialize):
        def guarded(self, *args, **kwargs):
            assert not executing.get(), "RPC execution/rejection must not serialize command models"
            return serialize(self, *args, **kwargs)

        return guarded

    for name in ("model_dump", "model_dump_json"):
        monkeypatch.setattr(RpcCommandModel, name, guard_serializer(getattr(RpcCommandModel, name)))
    monkeypatch.setattr(RpcCommandExecutor, "dispatch_parsed", guarded_dispatch)
    monkeypatch.setattr(RpcCommandExecutor, "reject_parsed", guarded_reject)
