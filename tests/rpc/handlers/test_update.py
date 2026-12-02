"""Tests for ``check_update`` and ``install_update`` RPC commands."""

from __future__ import annotations

from pathlib import Path
from typing import cast

import anyio

from tests.support.rpc import (
    RecordingEventWriter,
    build_rpc_executor_fixture,
    preserve_running_command,
    reject_unexpected_command,
)
from wisp.events import (
    ErrorEvent,
    RpcCommandFinished,
    RpcCommandStarted,
    RpcUpdateInstalled,
    RpcUpdateStatusReported,
)
from wisp.rpc.commands import (
    CancelCommand,
    CheckUpdateCommand,
    InstallUpdateCommand,
    ParsedRpcCommand,
    ShutdownCommand,
)
from wisp.rpc.coordinator import (
    _RpcControlEvent,
    _RpcInputClosed,
    _RpcInputCommand,
    _RpcRunningCommand,
)
from wisp.rpc.handlers.update import (
    start_rpc_check_update_command,
    start_rpc_install_update_command,
)
from wisp.update_check import (
    UpdateAvailable,
    UpdateCheckError,
    UpdateInstallError,
    UpdateStatus,
)


def test_check_update_reports_up_to_date_and_available(tmp_path: Path) -> None:
    async def scenario(
        status: UpdateStatus,
        *,
        can_install: bool,
    ) -> list[object]:
        fixture = await build_rpc_executor_fixture(tmp_path)
        send, receive = anyio.create_memory_object_stream[_RpcControlEvent](16)
        try:
            async with send, receive:
                async with anyio.create_task_group() as task_group:

                    async def fetch() -> UpdateStatus:
                        return status

                    async def check_install() -> bool:
                        return can_install

                    start_rpc_check_update_command(
                        CheckUpdateCommand(id="upd-1"),
                        session_state=fixture.session_state,
                        task_group=task_group,
                        send=send,
                        write_event=fixture.writer,
                        fetch_update_status=fetch,
                        check_can_install=check_install,
                    )
                    completed = await receive.receive()
                    assert getattr(completed, "command_type", None) == "check_update"
                    assert getattr(completed, "ok", None) is True
            return list(fixture.events)
        finally:
            await fixture.runtime.aclose()

    up_to_date = anyio.run(
        lambda: scenario(UpdateStatus("0.1.0", "0.1.0"), can_install=False),
    )
    reported = next(e for e in up_to_date if isinstance(e, RpcUpdateStatusReported))
    assert reported.update.current_version == "0.1.0"
    assert reported.update.latest_version == "0.1.0"
    assert reported.update.update_available is False
    assert reported.update.can_install is False
    assert reported.update.update_command is None
    assert any(
        isinstance(e, RpcCommandFinished) and e.command_id == "upd-1" and e.ok for e in up_to_date
    )

    available = anyio.run(
        lambda: scenario(UpdateStatus("0.1.0", "0.2.0"), can_install=True),
    )
    reported_avail = next(e for e in available if isinstance(e, RpcUpdateStatusReported))
    assert reported_avail.update.update_available is True
    assert reported_avail.update.can_install is True
    assert reported_avail.update.update_command == "wisp update"


def test_check_update_error_and_cancellation_report_failure(tmp_path: Path) -> None:
    async def error_scenario() -> list[object]:
        fixture = await build_rpc_executor_fixture(tmp_path)
        send, receive = anyio.create_memory_object_stream[_RpcControlEvent](16)
        try:
            async with send, receive:
                async with anyio.create_task_group() as task_group:

                    async def fail_fetch() -> UpdateStatus:
                        raise UpdateCheckError("local source install")

                    start_rpc_check_update_command(
                        CheckUpdateCommand(id="upd-err"),
                        session_state=fixture.session_state,
                        task_group=task_group,
                        send=send,
                        write_event=fixture.writer,
                        fetch_update_status=fail_fetch,
                    )
                    completed = await receive.receive()
                    assert getattr(completed, "ok", None) is False
            return list(fixture.events)
        finally:
            await fixture.runtime.aclose()

    error_events = anyio.run(error_scenario)
    assert any(
        isinstance(e, ErrorEvent) and "local source install" in e.message for e in error_events
    )
    finished = next(e for e in error_events if isinstance(e, RpcCommandFinished))
    assert finished.ok is False
    assert finished.error == "local source install"

    async def cancel_scenario() -> list[object]:
        fixture = await build_rpc_executor_fixture(tmp_path)
        send, receive = anyio.create_memory_object_stream[_RpcControlEvent](16)
        started = anyio.Event()
        try:
            async with send, receive:
                async with anyio.create_task_group() as task_group:

                    async def hanging_fetch() -> UpdateStatus:
                        started.set()
                        await anyio.sleep_forever()
                        raise AssertionError("unreachable")

                    running = start_rpc_check_update_command(
                        CheckUpdateCommand(id="upd-cancel"),
                        session_state=fixture.session_state,
                        task_group=task_group,
                        send=send,
                        write_event=fixture.writer,
                        fetch_update_status=hanging_fetch,
                    )
                    await started.wait()
                    running.cancel_scope.cancel()
                    completed = await receive.receive()
                    assert getattr(completed, "ok", None) is False
            return list(fixture.events)
        finally:
            await fixture.runtime.aclose()

    cancel_events = anyio.run(cancel_scenario)
    cancel_finished = next(e for e in cancel_events if isinstance(e, RpcCommandFinished))
    assert cancel_finished.ok is False
    assert cancel_finished.error == "RPC command cancelled: upd-cancel"


def test_check_update_runs_alongside_active_prompt_and_cancels_on_shutdown(
    tmp_path: Path,
) -> None:
    async def scenario() -> None:
        fixture = await build_rpc_executor_fixture(tmp_path)
        coordinator = fixture.coordinator
        coordinator.running_command = _RpcRunningCommand(
            command_id="prompt-1",
            command_type="prompt",
            cancel_scope=anyio.CancelScope(),
        )
        send, receive = anyio.create_memory_object_stream[_RpcControlEvent](16)
        started = anyio.Event()
        rejected: list[tuple[str, str]] = []

        async def dispatch(command: ParsedRpcCommand, running: _RpcRunningCommand | None):
            assert isinstance(command.known, CheckUpdateCommand)
            assert running is coordinator.running_command

            async def slow_fetch() -> UpdateStatus:
                started.set()
                await anyio.sleep_forever()
                raise AssertionError("unreachable")

            return await preserve_running_command(command, running)

        async def reject(command: ParsedRpcCommand, message: str) -> None:
            rejected.append((command.command_type, message))

        try:
            async with send, receive:
                async with anyio.create_task_group() as task_group:

                    async def dispatch_check(
                        command: ParsedRpcCommand, running: _RpcRunningCommand | None
                    ):
                        assert isinstance(command.known, CheckUpdateCommand)
                        assert running is coordinator.running_command

                        async def slow_fetch() -> UpdateStatus:
                            started.set()
                            await anyio.sleep_forever()
                            raise AssertionError("unreachable")

                        aux = start_rpc_check_update_command(
                            command.known,
                            session_state=fixture.session_state,
                            task_group=task_group,
                            send=send,
                            write_event=fixture.writer,
                            fetch_update_status=slow_fetch,
                        )
                        from wisp.rpc.coordinator import _RpcDispatchResult

                        return _RpcDispatchResult(running_command=aux)

                    await coordinator.handle_event(
                        _RpcInputCommand(
                            command=ParsedRpcCommand.from_known(CheckUpdateCommand(id="chk-1"))
                        ),
                        dispatch=dispatch_check,
                        reject=reject_unexpected_command,
                    )
                    assert coordinator.running_command is not None
                    assert coordinator.running_command.command_id == "prompt-1"
                    assert "chk-1" in coordinator.auxiliary_commands
                    assert not coordinator._ordered_auxiliary_pending()
                    await started.wait()

                    # Closing input cancels active check_update and rejects new ones.
                    await coordinator.handle_event(
                        _RpcInputClosed(),
                        dispatch=dispatch,
                        reject=reject,
                    )
                    completed = await receive.receive()
                    await coordinator.handle_event(
                        completed,
                        dispatch=dispatch,
                        reject=reject,
                    )
                    assert "chk-1" not in coordinator.auxiliary_commands

                    await coordinator.handle_event(
                        _RpcInputCommand(
                            command=ParsedRpcCommand.from_known(CheckUpdateCommand(id="chk-2"))
                        ),
                        dispatch=dispatch,
                        reject=reject,
                    )
                    assert rejected == [
                        ("check_update", "Update checks are unavailable during shutdown")
                    ]

            await coordinator.handle_event(
                _RpcInputCommand(command=ParsedRpcCommand.from_known(ShutdownCommand(id="sd-1"))),
                dispatch=preserve_running_command,
                reject=reject,
            )
            _ = CancelCommand(id="can-1", target_id="chk-1")
        finally:
            await fixture.runtime.aclose()

    anyio.run(scenario)


def test_install_update_succeeds_and_validates_target_version(tmp_path: Path) -> None:
    installed_updates: list[UpdateAvailable] = []

    async def scenario(
        command: InstallUpdateCommand,
        *,
        status: UpdateStatus,
        install_error: str | None = None,
        busy: bool = False,
    ) -> list[object]:
        fixture = await build_rpc_executor_fixture(tmp_path)
        send, receive = anyio.create_memory_object_stream[_RpcControlEvent](16)
        running = _RpcRunningCommand("other", "prompt", anyio.CancelScope()) if busy else None
        try:
            async with send, receive:
                async with anyio.create_task_group() as task_group:

                    async def fetch() -> UpdateStatus:
                        return status

                    async def apply_update(update: UpdateAvailable) -> None:
                        if install_error is not None:
                            raise UpdateInstallError(install_error)
                        installed_updates.append(update)

                    returned = start_rpc_install_update_command(
                        command,
                        running_command=running,
                        session_state=fixture.session_state,
                        task_group=task_group,
                        send=send,
                        write_event=fixture.writer,
                        fetch_update_status=fetch,
                        apply_update=apply_update,
                    )
                    if busy:
                        assert returned is running
                    else:
                        assert returned is not None
                        completed = await receive.receive()
                        assert getattr(completed, "command_type", None) == "install_update"
            return list(fixture.events)
        finally:
            await fixture.runtime.aclose()

    ok_events = anyio.run(
        lambda: scenario(
            InstallUpdateCommand(id="inst-1", target_version="0.2.0"),
            status=UpdateStatus("0.1.0", "0.2.0"),
        ),
    )
    assert len(installed_updates) == 1
    assert installed_updates[0].latest_version == "0.2.0"
    installed_event = next(e for e in ok_events if isinstance(e, RpcUpdateInstalled))
    assert installed_event.previous_version == "0.1.0"
    assert installed_event.installed_version == "0.2.0"
    assert installed_event.restart_required is True
    assert any(isinstance(e, RpcCommandFinished) and e.ok for e in ok_events)

    for cmd, status, expected_msg in [
        (
            InstallUpdateCommand(id="inst-uptodate"),
            UpdateStatus("0.2.0", "0.2.0"),
            "already up to date",
        ),
        (
            InstallUpdateCommand(id="inst-badver", target_version="not-a-version"),
            UpdateStatus("0.1.0", "0.2.0"),
            "version is invalid",
        ),
        (
            InstallUpdateCommand(id="inst-mismatch", target_version="0.3.0"),
            UpdateStatus("0.1.0", "0.2.0"),
            "does not match",
        ),
    ]:
        events = anyio.run(lambda c=cmd, s=status: scenario(c, status=s))
        finished = next(e for e in events if isinstance(e, RpcCommandFinished))
        assert finished.ok is False
        assert finished.error is not None and expected_msg in finished.error

    uv_fail = anyio.run(
        lambda: scenario(
            InstallUpdateCommand(id="inst-uvfail"),
            status=UpdateStatus("0.1.0", "0.2.0"),
            install_error="uv is not installed",
        ),
    )
    uv_finished = next(e for e in uv_fail if isinstance(e, RpcCommandFinished))
    assert uv_finished.ok is False
    assert uv_finished.error == "uv is not installed"

    busy_events = anyio.run(
        lambda: scenario(
            InstallUpdateCommand(id="inst-busy"),
            status=UpdateStatus("0.1.0", "0.2.0"),
            busy=True,
        ),
    )
    busy_finished = next(e for e in busy_events if isinstance(e, RpcCommandFinished))
    assert busy_finished.ok is False
    assert busy_finished.error == "Cannot install an update while another RPC operation is active"


def test_install_update_queues_behind_active_work_and_cancels_before_install(
    tmp_path: Path,
) -> None:
    async def scenario() -> None:
        fixture = await build_rpc_executor_fixture(tmp_path)
        coordinator = fixture.coordinator
        coordinator.running_command = _RpcRunningCommand(
            command_id="prompt-1",
            command_type="prompt",
            cancel_scope=anyio.CancelScope(),
        )
        try:
            await coordinator.handle_event(
                _RpcInputCommand(
                    command=ParsedRpcCommand.from_known(InstallUpdateCommand(id="inst-q"))
                ),
                dispatch=preserve_running_command,
                reject=reject_unexpected_command,
            )
            assert [cmd.command_id for cmd in coordinator.queued_commands] == ["inst-q"]
            cancelled = coordinator.cancel("inst-q")
            assert cancelled.outcome == "queued"
            assert not coordinator.queued_commands
        finally:
            await fixture.runtime.aclose()

    anyio.run(scenario)
    _ = (RecordingEventWriter, RpcCommandStarted, cast)


def test_check_and_install_update_propagate_outer_cancel_and_reject_mcp_connecting(
    tmp_path: Path,
) -> None:
    async def scenario() -> None:
        fixture = await build_rpc_executor_fixture(tmp_path)
        send_busy, _ = anyio.create_memory_object_stream[_RpcControlEvent](4)
        try:
            async with send_busy:
                async with anyio.create_task_group() as tg:
                    returned = start_rpc_install_update_command(
                        InstallUpdateCommand(id="inst-mcp"),
                        running_command=None,
                        session_state=fixture.session_state,
                        task_group=tg,
                        send=send_busy,
                        write_event=fixture.writer,
                        mcp_connecting=True,
                    )
                    assert returned is None
            mcp_fin = next(
                e
                for e in fixture.events
                if isinstance(e, RpcCommandFinished) and e.command_id == "inst-mcp"
            )
            assert mcp_fin.ok is False
            assert mcp_fin.error == "Cannot install an update while MCP servers are connecting"

            fixture.events.clear()
            for is_install in (False, True):
                started = anyio.Event()
                send, receive = anyio.create_memory_object_stream[_RpcControlEvent](4)

                async def slow_fetch(event: anyio.Event = started) -> UpdateStatus:
                    event.set()
                    await anyio.sleep(10)
                    return UpdateStatus("0.1.0", "0.2.0")

                async with send, receive:
                    async with anyio.create_task_group() as tg:
                        if is_install:
                            start_rpc_install_update_command(
                                InstallUpdateCommand(id="inst-outer"),
                                running_command=None,
                                session_state=fixture.session_state,
                                task_group=tg,
                                send=send,
                                write_event=fixture.writer,
                                fetch_update_status=slow_fetch,
                            )
                        else:
                            start_rpc_check_update_command(
                                CheckUpdateCommand(id="chk-outer"),
                                session_state=fixture.session_state,
                                task_group=tg,
                                send=send,
                                write_event=fixture.writer,
                                fetch_update_status=slow_fetch,
                            )
                        await started.wait()
                        tg.cancel_scope.cancel()
            assert not any(
                isinstance(e, (ErrorEvent, RpcCommandFinished))
                and getattr(e, "command_id", None) in {"chk-outer", "inst-outer"}
                for e in fixture.events
            )
            assert not any(isinstance(e, ErrorEvent) for e in fixture.events)
        finally:
            await fixture.runtime.aclose()

    anyio.run(scenario)
