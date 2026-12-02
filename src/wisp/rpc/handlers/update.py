"""Update check and installation handlers for the RPC frontend."""

from __future__ import annotations

import logging
from collections.abc import Awaitable, Callable

import anyio
from anyio.abc import TaskGroup
from anyio.streams.memory import MemoryObjectSendStream
from packaging.version import InvalidVersion, Version
from typing_extensions import TypeAliasType

from wisp.events import (
    ErrorEvent,
    RpcCommandFinished,
    RpcUpdateInstalled,
    RpcUpdateStatusReported,
    UpdateStatusSnapshot,
)
from wisp.rpc.commands import CheckUpdateCommand, InstallUpdateCommand
from wisp.rpc.coordinator import (
    _RpcCommandCompleted,
    _RpcControlEvent,
    _RpcRunningCommand,
    _RpcSessionState,
)
from wisp.rpc.lifecycle import RpcCommandLifecycle, RpcEventWriter
from wisp.update_check import (
    UpdateAvailable,
    UpdateCheckError,
    UpdateInstallError,
    UpdateStatus,
    can_install_update,
    get_update_status,
    install_update,
)

_logger = logging.getLogger(__name__)

RunningCommandFactory = TypeAliasType("RunningCommandFactory", Callable[..., _RpcRunningCommand])
CommandCompletedFactory = TypeAliasType(
    "CommandCompletedFactory", Callable[..., _RpcCommandCompleted]
)
UpdateStatusFetcher = TypeAliasType("UpdateStatusFetcher", Callable[[], Awaitable[UpdateStatus]])
InstallCapabilityChecker = TypeAliasType("InstallCapabilityChecker", Callable[[], Awaitable[bool]])
UpdateInstaller = TypeAliasType("UpdateInstaller", Callable[[UpdateAvailable], Awaitable[None]])


def start_rpc_check_update_command(
    command: CheckUpdateCommand,
    *,
    session_state: _RpcSessionState,
    task_group: TaskGroup,
    send: MemoryObjectSendStream[_RpcControlEvent],
    write_event: RpcEventWriter,
    running_command_factory: RunningCommandFactory = _RpcRunningCommand,
    command_completed_factory: CommandCompletedFactory = _RpcCommandCompleted,
    fetch_update_status: UpdateStatusFetcher = get_update_status,
    check_can_install: InstallCapabilityChecker = can_install_update,
) -> _RpcRunningCommand:
    """Start an asynchronous non-blocking release check for the RPC frontend."""

    lifecycle = RpcCommandLifecycle.for_command(command, write_event=write_event)
    cancel_scope = anyio.CancelScope()
    task_group.start_soon(
        _run_check_update_command,
        lifecycle.command_id,
        session_state.entry_count,
        cancel_scope,
        send.clone(),
        write_event,
        command_completed_factory,
        fetch_update_status,
        check_can_install,
    )
    return running_command_factory(
        command_id=lifecycle.command_id,
        command_type="check_update",
        cancel_scope=cancel_scope,
    )


async def _run_check_update_command(
    command_id: str,
    entry_count: int,
    cancel_scope: anyio.CancelScope,
    send: MemoryObjectSendStream[_RpcControlEvent],
    write_event: RpcEventWriter,
    command_completed_factory: CommandCompletedFactory,
    fetch_update_status: UpdateStatusFetcher,
    check_can_install: InstallCapabilityChecker,
) -> None:
    error: str | None = None
    outer_cancelled = False
    try:
        with cancel_scope:
            try:
                status = await fetch_update_status()
                available = status.available
                can_install = await check_can_install()
                snapshot = UpdateStatusSnapshot(
                    current_version=status.current_version,
                    latest_version=status.latest_version,
                    update_available=available is not None,
                    can_install=can_install,
                    update_command=available.update_command if available is not None else None,
                )
                write_event(RpcUpdateStatusReported(command_id=command_id, update=snapshot))
            except UpdateCheckError as exc:
                error = str(exc)
            except Exception:  # noqa: BLE001 - command failures must not stop RPC
                _logger.exception("RPC check_update failed for %s", command_id)
                error = "Could not check PyPI for Wisp updates."
        if cancel_scope.cancelled_caught:
            error = f"RPC command cancelled: {command_id}"
    except anyio.get_cancelled_exc_class():
        outer_cancelled = True
        raise
    finally:
        if outer_cancelled:
            send.close()
        else:
            await _finish_update_command(
                command_id=command_id,
                command_type="check_update",
                error=error,
                entry_count=entry_count,
                send=send,
                write_event=write_event,
                command_completed_factory=command_completed_factory,
            )


def start_rpc_install_update_command(
    command: InstallUpdateCommand,
    *,
    running_command: _RpcRunningCommand | None,
    session_state: _RpcSessionState,
    task_group: TaskGroup,
    send: MemoryObjectSendStream[_RpcControlEvent],
    write_event: RpcEventWriter,
    mcp_connecting: bool = False,
    running_command_factory: RunningCommandFactory = _RpcRunningCommand,
    command_completed_factory: CommandCompletedFactory = _RpcCommandCompleted,
    fetch_update_status: UpdateStatusFetcher = get_update_status,
    apply_update: UpdateInstaller = install_update,
) -> _RpcRunningCommand | None:
    """Start a sequential release installation command for the RPC frontend."""

    lifecycle = RpcCommandLifecycle.for_command(command, write_event=write_event)
    if running_command is not None:
        lifecycle.fail("Cannot install an update while another RPC operation is active")
        return running_command
    if mcp_connecting:
        lifecycle.fail("Cannot install an update while MCP servers are connecting")
        return running_command
    cancel_scope = anyio.CancelScope()
    task_group.start_soon(
        _run_install_update_command,
        command,
        lifecycle.command_id,
        session_state.entry_count,
        cancel_scope,
        send.clone(),
        write_event,
        command_completed_factory,
        fetch_update_status,
        apply_update,
    )
    return running_command_factory(
        command_id=lifecycle.command_id,
        command_type="install_update",
        cancel_scope=cancel_scope,
    )


async def _run_install_update_command(
    command: InstallUpdateCommand,
    command_id: str,
    entry_count: int,
    cancel_scope: anyio.CancelScope,
    send: MemoryObjectSendStream[_RpcControlEvent],
    write_event: RpcEventWriter,
    command_completed_factory: CommandCompletedFactory,
    fetch_update_status: UpdateStatusFetcher,
    apply_update: UpdateInstaller,
) -> None:
    error: str | None = None
    outer_cancelled = False
    try:
        with cancel_scope:
            try:
                status = await fetch_update_status()
                available = status.available
                if available is None:
                    raise UpdateInstallError(
                        f"Wisp {status.current_version} is already up to date."
                    )
                if command.target_version is not None:
                    try:
                        requested = Version(command.target_version)
                    except InvalidVersion as exc:
                        raise UpdateInstallError(
                            "The requested Wisp update version is invalid."
                        ) from exc
                    if requested != Version(available.latest_version):
                        raise UpdateInstallError(
                            f"Requested Wisp version {requested} does not match "
                            f"latest compatible release {available.latest_version}."
                        )
                await apply_update(available)
                write_event(
                    RpcUpdateInstalled(
                        command_id=command_id,
                        previous_version=available.current_version,
                        installed_version=available.latest_version,
                        restart_required=True,
                    )
                )
            except (UpdateCheckError, UpdateInstallError) as exc:
                error = str(exc)
            except Exception:  # noqa: BLE001 - command failures must not stop RPC
                _logger.exception("RPC install_update failed for %s", command_id)
                error = "Could not install Wisp update."
        if cancel_scope.cancelled_caught:
            error = f"RPC command cancelled: {command_id}"
    except anyio.get_cancelled_exc_class():
        outer_cancelled = True
        raise
    finally:
        if outer_cancelled:
            send.close()
        else:
            await _finish_update_command(
                command_id=command_id,
                command_type="install_update",
                error=error,
                entry_count=entry_count,
                send=send,
                write_event=write_event,
                command_completed_factory=command_completed_factory,
            )


async def _finish_update_command(
    *,
    command_id: str,
    command_type: str,
    error: str | None,
    entry_count: int,
    send: MemoryObjectSendStream[_RpcControlEvent],
    write_event: RpcEventWriter,
    command_completed_factory: CommandCompletedFactory,
) -> None:
    async with send:
        if error is not None:
            write_event(ErrorEvent(message=error))
        write_event(
            RpcCommandFinished(
                command_id=command_id,
                command_type=command_type,
                ok=error is None,
                error=error,
            )
        )
        await send.send(
            command_completed_factory(
                command_id=command_id,
                command_type=command_type,
                ok=error is None,
                history=None,
                entry_count=entry_count,
            )
        )


__all__ = [
    "start_rpc_check_update_command",
    "start_rpc_install_update_command",
]
