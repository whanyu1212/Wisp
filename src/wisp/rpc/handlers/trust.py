"""Upfront project-trust inspection and mutation for the RPC frontend."""

from __future__ import annotations

import logging
from collections.abc import Awaitable, Callable
from pathlib import Path
from typing import Protocol

from wisp.coding import CodingSession
from wisp.events import (
    ProjectConfigApplied,
    RpcTrustReported,
    SkillCatalogUpdated,
    TrustState,
)
from wisp.rpc.commands import ForgetTrustCommand, GetTrustCommand, SetTrustCommand
from wisp.rpc.coordinator import _RpcRunningCommand
from wisp.rpc.handlers.inspection import rpc_skill_catalog_snapshot
from wisp.rpc.handlers.mcp import RpcMcpServers
from wisp.rpc.handlers.plugins import refresh_project_plugin_state
from wisp.rpc.lifecycle import RpcCommandLifecycle, RpcEventWriter

_logger = logging.getLogger(__name__)


class RpcProjectTrustGate(Protocol):
    """Project-scoped trust state and store boundary owned by the RPC host."""

    @property
    def project_path(self) -> Path: ...

    @property
    def decision(self) -> bool | None: ...

    def reset(self, project_path: Path, *, decision: bool | None) -> None: ...

    def env_override(self) -> bool | None: ...

    async def is_broad_project(self) -> bool: ...

    async def persist_decision(self, trusted: bool) -> None: ...

    async def forget_decision(self) -> None: ...

    async def snapshot(self, *, effective_trusted: bool) -> TrustState: ...


class ApplyProjectTrust(Protocol):
    """Apply a trusted/untrusted project layer and rebuild runtime configuration."""

    async def __call__(
        self,
        trusted: bool,
        *,
        record: Callable[[], Awaitable[object]] | None = None,
    ) -> ProjectConfigApplied | None: ...


async def _emit_trust_report(
    *,
    lifecycle: RpcCommandLifecycle,
    agent: CodingSession,
    trust_gate: RpcProjectTrustGate,
    write_event: RpcEventWriter,
) -> None:
    trust = await trust_gate.snapshot(effective_trusted=agent.trusted)
    write_event(RpcTrustReported(command_id=lifecycle.command_id, trust=trust))
    lifecycle.finish()


async def handle_rpc_get_trust_command(
    command: GetTrustCommand,
    *,
    agent: CodingSession,
    trust_gate: RpcProjectTrustGate | None,
    write_event: RpcEventWriter,
) -> None:
    """Handle ``get_trust`` immediately without blocking on active runs."""

    lifecycle = RpcCommandLifecycle.for_command(command, write_event=write_event)
    if trust_gate is None:
        lifecycle.fail("RPC get_trust command requires an active trust gate")
        return
    try:
        await _emit_trust_report(
            lifecycle=lifecycle,
            agent=agent,
            trust_gate=trust_gate,
            write_event=write_event,
        )
    except OSError as exc:
        lifecycle.fail(f"Could not read project trust state: {exc}")


async def handle_rpc_set_trust_command(
    command: SetTrustCommand,
    *,
    running_command: _RpcRunningCommand | None,
    agent: CodingSession,
    trust_gate: RpcProjectTrustGate | None,
    apply_project_trust: ApplyProjectTrust | None,
    record_trust_decision: Callable[[Path, bool], None] | None,
    write_event: RpcEventWriter,
    mcp_servers: RpcMcpServers | None = None,
    plugins_home_dir: Path | None = None,
    plugins_root: Path | None = None,
) -> None:
    """Handle upfront ``set_trust`` between active runs while keeping broad roots transient."""

    lifecycle = RpcCommandLifecycle.for_command(command, write_event=write_event)
    if running_command is not None:
        lifecycle.fail("Change project trust after the current operation finishes")
        return
    if trust_gate is None or apply_project_trust is None:
        lifecycle.fail("This host cannot manage upfront project trust")
        return
    if trust_gate.env_override() is not None:
        lifecycle.fail("Project trust is controlled by WISP_TRUST in the environment")
        return

    project_path = trust_gate.project_path
    try:
        broad_root = await trust_gate.is_broad_project()
        persist = command.transient is not True and not broad_root

        async def persist_trust() -> None:
            await trust_gate.persist_decision(command.trusted)

        if command.trusted != agent.trusted:
            applied = await apply_project_trust(
                command.trusted,
                record=persist_trust if persist else None,
            )
            if applied is not None:
                write_event(applied)
            write_event(SkillCatalogUpdated(catalog=rpc_skill_catalog_snapshot(agent)))
            await refresh_project_plugin_state(
                agent=agent,
                mcp_servers=mcp_servers,
                home_dir=plugins_home_dir,
                plugins_root=plugins_root,
                write_event=write_event,
            )
        elif persist:
            await persist_trust()

        trust_gate.reset(project_path, decision=command.trusted)
        if record_trust_decision is not None:
            record_trust_decision(project_path, command.trusted)
        await _emit_trust_report(
            lifecycle=lifecycle,
            agent=agent,
            trust_gate=trust_gate,
            write_event=write_event,
        )
    except (OSError, ValueError) as exc:
        lifecycle.fail(f"Could not update project trust: {exc}")
    except Exception as exc:  # noqa: BLE001 - inline coordinator command must not crash host
        _logger.exception("set_trust failed for %s", project_path)
        lifecycle.fail(f"Could not apply project trust: {exc}")


async def handle_rpc_forget_trust_command(
    command: ForgetTrustCommand,
    *,
    running_command: _RpcRunningCommand | None,
    agent: CodingSession,
    trust_gate: RpcProjectTrustGate | None,
    apply_project_trust: ApplyProjectTrust | None,
    clear_trust_decision: Callable[[Path], None] | None,
    write_event: RpcEventWriter,
    mcp_servers: RpcMcpServers | None = None,
    plugins_home_dir: Path | None = None,
    plugins_root: Path | None = None,
) -> None:
    """Handle ``forget_trust`` between active runs, clearing saved and cached decisions."""

    lifecycle = RpcCommandLifecycle.for_command(command, write_event=write_event)
    if running_command is not None:
        lifecycle.fail("Change project trust after the current operation finishes")
        return
    if trust_gate is None or apply_project_trust is None:
        lifecycle.fail("This host cannot manage upfront project trust")
        return

    project_path = trust_gate.project_path
    try:
        env_override = trust_gate.env_override()
        next_trusted = env_override if env_override is not None else False
        next_decision = env_override
        if next_trusted != agent.trusted:
            applied = await apply_project_trust(
                next_trusted,
                record=trust_gate.forget_decision,
            )
            if applied is not None:
                write_event(applied)
            write_event(SkillCatalogUpdated(catalog=rpc_skill_catalog_snapshot(agent)))
            await refresh_project_plugin_state(
                agent=agent,
                mcp_servers=mcp_servers,
                home_dir=plugins_home_dir,
                plugins_root=plugins_root,
                write_event=write_event,
            )
        else:
            await trust_gate.forget_decision()
        if clear_trust_decision is not None:
            clear_trust_decision(project_path)
        trust_gate.reset(project_path, decision=next_decision)
        await _emit_trust_report(
            lifecycle=lifecycle,
            agent=agent,
            trust_gate=trust_gate,
            write_event=write_event,
        )
    except OSError as exc:
        lifecycle.fail(f"Could not forget project trust: {exc}")
    except Exception as exc:  # noqa: BLE001 - inline coordinator command must not crash host
        _logger.exception("forget_trust failed for %s", project_path)
        lifecycle.fail(f"Could not forget project trust: {exc}")


__all__ = [
    "ApplyProjectTrust",
    "RpcProjectTrustGate",
    "handle_rpc_forget_trust_command",
    "handle_rpc_get_trust_command",
    "handle_rpc_set_trust_command",
]
