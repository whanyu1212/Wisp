"""Asynchronous plugin inspection and lifecycle mutation handlers for RPC."""

from __future__ import annotations

import logging
from collections.abc import Callable
from dataclasses import replace
from functools import partial
from pathlib import Path
from typing import assert_never

import anyio
from anyio.abc import TaskGroup
from anyio.streams.memory import MemoryObjectSendStream
from typing_extensions import TypeAliasType

from wisp.coding.session import CodingSession
from wisp.events import (
    RpcCommandFinished,
    RpcInstalledPluginSummary,
    RpcMarketplacePluginEntry,
    RpcMcpHeaderFrom,
    RpcMcpServerLaunch,
    RpcPluginDiagnostic,
    RpcPluginMarketplaceSummary,
    RpcPluginMcpServerSummary,
    RpcPluginsReported,
    RpcPluginsSnapshot,
    SkillCatalogUpdated,
)
from wisp.mcp.config import McpServerConfig
from wisp.plugins.manager import PluginManager
from wisp.plugins.manifests import redact_url_credentials
from wisp.plugins.mcp import (
    inspect_installed_plugin_mcp_servers,
    is_plugin_mcp_server_approved,
    load_approved_plugin_mcp_servers,
)
from wisp.plugins.models import (
    InstalledPluginRecord,
    InstalledPluginsRegistry,
    MarketplacesRegistry,
    PluginDiagnostic,
    PluginError,
    PluginMcpHeaderFrom,
    PluginMcpLaunchFingerprint,
)
from wisp.rpc.commands import (
    AddPluginMarketplaceCommand,
    GetPluginsCommand,
    InstallPluginCommand,
    RemovePluginMarketplaceCommand,
    SetPluginEnabledCommand,
    SetPluginMcpServerApprovedCommand,
    UninstallPluginCommand,
    UpdatePluginCommand,
    UpdatePluginMarketplaceCommand,
)
from wisp.rpc.coordinator import (
    _RpcCommandCompleted,
    _RpcControlEvent,
    _RpcRunningCommand,
    _RpcSessionState,
)
from wisp.rpc.handlers.inspection import rpc_skill_catalog_snapshot
from wisp.rpc.handlers.mcp import RpcMcpServers
from wisp.rpc.lifecycle import RpcCommandLifecycle, RpcEventWriter, write_rpc_command_error
from wisp.skills.lifecycle import discover_skill_catalog

_logger = logging.getLogger(__name__)

PluginMutationCommand = TypeAliasType(
    "PluginMutationCommand",
    AddPluginMarketplaceCommand
    | RemovePluginMarketplaceCommand
    | UpdatePluginMarketplaceCommand
    | InstallPluginCommand
    | UninstallPluginCommand
    | SetPluginEnabledCommand
    | UpdatePluginCommand
    | SetPluginMcpServerApprovedCommand,
)
_PLUGIN_SKILL_MUTATION_TYPES = (
    InstallPluginCommand,
    UninstallPluginCommand,
    SetPluginEnabledCommand,
    UpdatePluginCommand,
)
RunningCommandFactory = TypeAliasType("RunningCommandFactory", Callable[..., _RpcRunningCommand])
CommandCompletedFactory = TypeAliasType(
    "CommandCompletedFactory", Callable[..., _RpcCommandCompleted]
)


def plugin_launch_to_rpc(launch: PluginMcpLaunchFingerprint) -> RpcMcpServerLaunch:
    """Convert a plugin MCP launch fingerprint to the public RPC launch model."""

    return RpcMcpServerLaunch(
        command=launch.command,
        args=launch.args,
        url=launch.url,
        env_names=launch.env_names,
        env_from=launch.env_from,
        header_names=launch.header_names,
        headers_from=tuple(
            RpcMcpHeaderFrom(
                header=item.header,
                variable=item.variable,
                scheme=item.scheme,
            )
            for item in launch.headers_from
        ),
    )


def rpc_launch_to_plugin(launch: RpcMcpServerLaunch) -> PluginMcpLaunchFingerprint:
    """Convert an RPC confirmed launch model into a plugin MCP launch fingerprint."""

    return PluginMcpLaunchFingerprint(
        command=launch.command,
        args=launch.args,
        url=launch.url,
        env_names=launch.env_names,
        env_from=launch.env_from,
        header_names=launch.header_names,
        headers_from=tuple(
            PluginMcpHeaderFrom(
                header=item.header,
                variable=item.variable,
                scheme=item.scheme,
            )
            for item in launch.headers_from
        ),
    )


def _rpc_plugin_diagnostic(diagnostic: PluginDiagnostic) -> RpcPluginDiagnostic:
    return RpcPluginDiagnostic(
        code=diagnostic.code,
        severity=diagnostic.severity,
        message=diagnostic.message,
        path=diagnostic.path,
    )


def _rpc_plugin_mcp_servers(record: InstalledPluginRecord) -> tuple[RpcPluginMcpServerSummary, ...]:
    try:
        specs, invalid, _diagnostics = inspect_installed_plugin_mcp_servers(record)
    except PluginError as exc:
        message = redact_url_credentials(str(exc))
        return tuple(
            RpcPluginMcpServerSummary(name=name, approved=False, launch=None, error=message)
            for name in sorted(record.inventory.mcp_server_names)
            if name
        )

    summaries: dict[str, RpcPluginMcpServerSummary] = {}
    for spec in specs:
        summaries[spec.server_name] = RpcPluginMcpServerSummary(
            name=spec.server_name,
            approved=is_plugin_mcp_server_approved(record, spec),
            launch=plugin_launch_to_rpc(spec.launch),
            error=None,
        )
    for name in sorted({*record.inventory.mcp_server_names, *invalid}):
        if not name or name in summaries:
            continue
        summaries[name] = RpcPluginMcpServerSummary(
            name=name,
            approved=False,
            launch=None,
            error=invalid.get(name, "MCP server configuration could not be validated."),
        )
    return tuple(summaries[name] for name in sorted(summaries))


def rpc_plugins_snapshot(manager: PluginManager) -> RpcPluginsSnapshot:
    """Project registered marketplaces and installed plugins into their RPC snapshot."""

    marketplaces: list[RpcPluginMarketplaceSummary] = []
    for record in manager.list_marketplaces():
        plugin_count = 0
        marketplace_plugins: tuple[RpcMarketplacePluginEntry, ...] = ()
        diagnostics: tuple[RpcPluginDiagnostic, ...] = ()
        try:
            manifest = manager.get_marketplace_manifest(record.name)
        except PluginError as exc:
            _logger.warning("Could not load manifest for marketplace %s: %s", record.name, exc)
        else:
            plugin_count = len(manifest.plugins)
            marketplace_plugins = tuple(
                RpcMarketplacePluginEntry(
                    name=entry.name,
                    description=entry.description,
                    version=entry.version,
                )
                for entry in manifest.plugins
            )
            diagnostics = tuple(_rpc_plugin_diagnostic(d) for d in manifest.diagnostics)
        marketplaces.append(
            RpcPluginMarketplaceSummary(
                name=record.name,
                source_kind=record.source.kind,
                source=redact_url_credentials(record.source.raw),
                ref=record.source.ref,
                commit_sha=record.commit_sha,
                plugin_count=plugin_count,
                plugins=marketplace_plugins,
                updated_at=record.updated_at,
                diagnostics=diagnostics,
            )
        )

    plugins = tuple(
        RpcInstalledPluginSummary(
            plugin_id=record.plugin_id,
            name=record.name,
            marketplace=record.marketplace,
            version=record.version,
            description=record.description,
            enabled=record.enabled,
            commit_sha=record.commit_sha,
            skill_names=record.inventory.skills,
            command_names=record.inventory.commands,
            mcp_server_names=record.inventory.mcp_server_names,
            mcp_servers=_rpc_plugin_mcp_servers(record),
            unsupported_hooks=record.inventory.unsupported_hooks,
            unsupported_agents=record.inventory.unsupported_agents,
            unsupported_lsp=record.inventory.unsupported_lsp,
            diagnostics=tuple(_rpc_plugin_diagnostic(d) for d in record.inventory.diagnostics),
        )
        for record in manager.list_installed_plugins()
    )
    return RpcPluginsSnapshot(marketplaces=tuple(marketplaces), plugins=plugins)


def start_rpc_get_plugins_command(
    command: GetPluginsCommand,
    *,
    session_state: _RpcSessionState,
    task_group: TaskGroup,
    send: MemoryObjectSendStream[_RpcControlEvent],
    write_event: RpcEventWriter,
    home_dir: Path | None = None,
    plugins_root: Path | None = None,
    running_command_factory: RunningCommandFactory = _RpcRunningCommand,
    command_completed_factory: CommandCompletedFactory = _RpcCommandCompleted,
) -> _RpcRunningCommand:
    """Start an asynchronous non-blocking plugin inspection read for RPC."""

    lifecycle = RpcCommandLifecycle.for_command(command, write_event=write_event)
    cancel_scope = anyio.CancelScope()
    task_group.start_soon(
        _run_get_plugins_command,
        lifecycle.command_id,
        session_state.entry_count,
        cancel_scope,
        send.clone(),
        write_event,
        home_dir,
        plugins_root,
        command_completed_factory,
    )
    return running_command_factory(
        command_id=lifecycle.command_id,
        command_type="get_plugins",
        cancel_scope=cancel_scope,
    )


async def _run_get_plugins_command(
    command_id: str,
    entry_count: int,
    cancel_scope: anyio.CancelScope,
    send: MemoryObjectSendStream[_RpcControlEvent],
    write_event: RpcEventWriter,
    home_dir: Path | None,
    plugins_root: Path | None,
    command_completed_factory: CommandCompletedFactory,
) -> None:
    error: str | None = None
    outer_cancelled = False
    try:
        with cancel_scope:
            try:
                manager = PluginManager(home_dir=home_dir, plugins_root=plugins_root)
                snapshot = await anyio.to_thread.run_sync(
                    rpc_plugins_snapshot, manager, abandon_on_cancel=True
                )
                write_event(RpcPluginsReported(command_id=command_id, snapshot=snapshot))
            except PluginError as exc:
                error = redact_url_credentials(str(exc))
            except Exception:  # noqa: BLE001 - command failures must not stop RPC
                _logger.exception("RPC get_plugins failed for %s", command_id)
                error = "Could not read plugin state."
        if cancel_scope.cancelled_caught:
            error = f"RPC command cancelled: {command_id}"
    except anyio.get_cancelled_exc_class():
        outer_cancelled = True
        raise
    finally:
        if outer_cancelled:
            send.close()
        else:
            await _finish_plugin_command(
                command_id=command_id,
                command_type="get_plugins",
                error=error,
                entry_count=entry_count,
                send=send,
                write_event=write_event,
                command_completed_factory=command_completed_factory,
            )


def start_rpc_plugin_mutation_command(
    command: PluginMutationCommand,
    *,
    running_command: _RpcRunningCommand | None,
    agent: CodingSession,
    session_state: _RpcSessionState,
    task_group: TaskGroup,
    send: MemoryObjectSendStream[_RpcControlEvent],
    write_event: RpcEventWriter,
    mcp_servers: RpcMcpServers | None = None,
    home_dir: Path | None = None,
    plugins_root: Path | None = None,
    running_command_factory: RunningCommandFactory = _RpcRunningCommand,
    command_completed_factory: CommandCompletedFactory = _RpcCommandCompleted,
) -> _RpcRunningCommand | None:
    """Start a sequential plugin marketplace or plugin mutation for RPC."""

    lifecycle = RpcCommandLifecycle.for_command(command, write_event=write_event)
    if running_command is not None or agent.busy:
        lifecycle.fail("Manage plugins after the current operation finishes")
        return running_command
    cancel_scope = anyio.CancelScope()
    task_group.start_soon(
        _run_plugin_mutation_command,
        command,
        lifecycle.command_id,
        session_state.entry_count,
        agent,
        cancel_scope,
        send.clone(),
        write_event,
        mcp_servers,
        home_dir,
        plugins_root,
        command_completed_factory,
    )
    return running_command_factory(
        command_id=lifecycle.command_id,
        command_type=command.type,
        cancel_scope=cancel_scope,
    )


async def _run_plugin_mutation_command(
    command: PluginMutationCommand,
    command_id: str,
    entry_count: int,
    agent: CodingSession,
    cancel_scope: anyio.CancelScope,
    send: MemoryObjectSendStream[_RpcControlEvent],
    write_event: RpcEventWriter,
    mcp_servers: RpcMcpServers | None,
    home_dir: Path | None,
    plugins_root: Path | None,
    command_completed_factory: CommandCompletedFactory,
) -> None:
    error: str | None = None
    state_changed = False
    refresh_skills = False
    outer_cancelled = False
    before_state: tuple[MarketplacesRegistry, InstalledPluginsRegistry] | None = None
    before_mcp: tuple[McpServerConfig, ...] | None = None
    mutation_attempted = False
    session_cwd = agent.tool_context.cwd
    manager = PluginManager(home_dir=home_dir, plugins_root=plugins_root)

    def _persisted_state() -> tuple[MarketplacesRegistry, InstalledPluginsRegistry]:
        return manager.store.load_marketplaces(), manager.store.load_installed_plugins()

    def _approved_mcp_snapshot() -> tuple[McpServerConfig, ...] | None:
        try:
            return load_approved_plugin_mcp_servers(home_dir=home_dir, plugins_root=plugins_root)
        except (PluginError, OSError):
            return None

    def _run_mutation(fn: Callable[[], object], *, affects_skills: bool = False) -> None:
        nonlocal before_state, mutation_attempted, state_changed, refresh_skills
        if not mutation_attempted:
            try:
                before_state = _persisted_state()
            except Exception:  # noqa: BLE001 - best-effort baseline before mutation
                before_state = None
            mutation_attempted = True
        fn()
        state_changed = True
        if affects_skills:
            refresh_skills = True

    try:
        if mcp_servers is not None:
            try:
                before_mcp = await anyio.to_thread.run_sync(_approved_mcp_snapshot)
            except Exception:  # noqa: BLE001 - best-effort baseline before mutation
                _logger.exception(
                    "Failed to read baseline plugin MCP servers before %s", command.type
                )
                before_mcp = None
        # Keep dispatch and multi-item loops cancellable; each individual
        # ``anyio.to_thread.run_sync`` call uses ``abandon_on_cancel=False`` so an
        # already-started atomic store transaction finishes cleanly before exit.
        with cancel_scope:
            try:
                if isinstance(command, AddPluginMarketplaceCommand):
                    await anyio.to_thread.run_sync(
                        partial(
                            _run_mutation,
                            partial(
                                manager.add_marketplace,
                                command.source,
                                name=command.name,
                                ref=command.ref,
                                base_dir=session_cwd,
                            ),
                        )
                    )
                elif isinstance(command, RemovePluginMarketplaceCommand):
                    await anyio.to_thread.run_sync(
                        partial(
                            _run_mutation,
                            partial(manager.remove_marketplace, command.name, force=command.force),
                        )
                    )
                elif isinstance(command, UpdatePluginMarketplaceCommand):
                    if command.name is not None:
                        await anyio.to_thread.run_sync(
                            partial(
                                _run_mutation, partial(manager.update_marketplace, command.name)
                            )
                        )
                    else:
                        marketplaces = await anyio.to_thread.run_sync(manager.list_marketplaces)
                        for marketplace in marketplaces:
                            await anyio.to_thread.run_sync(
                                partial(
                                    _run_mutation,
                                    partial(manager.update_marketplace, marketplace.name),
                                )
                            )
                elif isinstance(command, InstallPluginCommand):
                    await anyio.to_thread.run_sync(
                        partial(
                            _run_mutation,
                            partial(manager.install_plugin, command.spec),
                            affects_skills=True,
                        )
                    )
                elif isinstance(command, UninstallPluginCommand):
                    await anyio.to_thread.run_sync(
                        partial(
                            _run_mutation,
                            partial(
                                manager.uninstall_plugin,
                                command.spec,
                                purge_data=command.purge_data,
                            ),
                            affects_skills=True,
                        )
                    )
                elif isinstance(command, SetPluginEnabledCommand):
                    await anyio.to_thread.run_sync(
                        partial(
                            _run_mutation,
                            partial(manager.set_plugin_enabled, command.spec, command.enabled),
                            affects_skills=True,
                        )
                    )
                elif isinstance(command, UpdatePluginCommand):
                    if command.spec is not None:
                        await anyio.to_thread.run_sync(
                            partial(
                                _run_mutation,
                                partial(manager.update_plugin, command.spec),
                                affects_skills=True,
                            )
                        )
                    else:
                        installed = await anyio.to_thread.run_sync(manager.list_installed_plugins)
                        for installed_plugin in installed:
                            await anyio.to_thread.run_sync(
                                partial(
                                    _run_mutation,
                                    partial(manager.update_plugin, installed_plugin.plugin_id),
                                    affects_skills=True,
                                )
                            )
                elif isinstance(command, SetPluginMcpServerApprovedCommand):
                    if command.approved:
                        assert command.expected is not None
                        expected = rpc_launch_to_plugin(command.expected)
                        await anyio.to_thread.run_sync(
                            partial(
                                _run_mutation,
                                partial(
                                    manager.approve_plugin_mcp_server,
                                    command.spec,
                                    command.server_name,
                                    expected=expected,
                                    home_dir=home_dir,
                                ),
                            )
                        )
                    else:
                        await anyio.to_thread.run_sync(
                            partial(
                                _run_mutation,
                                partial(
                                    manager.revoke_plugin_mcp_server,
                                    command.spec,
                                    command.server_name,
                                ),
                            )
                        )
                else:
                    assert_never(command)
            except PluginError as exc:
                error = redact_url_credentials(str(exc))
            except Exception:  # noqa: BLE001 - command failures must not stop RPC
                _logger.exception("RPC %s failed for %s", command.type, command_id)
                error = "Plugin operation failed."
        await anyio.lowlevel.checkpoint_if_cancelled()
        if cancel_scope.cancelled_caught:
            error = f"RPC command cancelled: {command_id}"

        command_affects_skills = isinstance(command, _PLUGIN_SKILL_MUTATION_TYPES)
        if mutation_attempted and (
            not state_changed or (command_affects_skills and not refresh_skills)
        ):
            try:
                after_marketplaces, after_installed = await anyio.to_thread.run_sync(
                    _persisted_state
                )
            except Exception:  # noqa: BLE001 - reconcile conservatively if store read fails
                state_changed = True
                if command_affects_skills:
                    refresh_skills = True
            else:
                if before_state is None:
                    state_changed = True
                    if command_affects_skills:
                        refresh_skills = True
                else:
                    before_marketplaces, before_installed = before_state
                    if after_marketplaces != before_marketplaces:
                        state_changed = True
                    if after_installed != before_installed:
                        state_changed = True
                        refresh_skills = True

        if refresh_skills and not agent.busy:
            try:
                new_catalog = await discover_skill_catalog(
                    project_root=agent.project_context_root,
                    trusted=agent.trusted,
                    protected_paths=agent.tool_context.protected_paths,
                    home_dir=home_dir,
                    plugins_root=plugins_root,
                )
                agent.reconfigure(replace(agent.configuration, skill_catalog=new_catalog))
                write_event(SkillCatalogUpdated(catalog=rpc_skill_catalog_snapshot(agent)))
            except Exception:  # noqa: BLE001 - do not crash RPC if refresh fails
                _logger.exception("Failed to refresh skill catalog after %s", command.type)
                if error is None:
                    error = "Plugin updated, but reloading the skill catalog failed."

        if mcp_servers is not None and not agent.busy:
            try:
                after_mcp = await anyio.to_thread.run_sync(_approved_mcp_snapshot)
                explicit_approve_or_revoke = (
                    isinstance(command, SetPluginMcpServerApprovedCommand) and error is None
                )
                mcp_set_changed = state_changed and (before_mcp is None or after_mcp != before_mcp)
                runtime_drift = False
                if refresh_skills:
                    try:
                        desired_active = await anyio.to_thread.run_sync(
                            partial(
                                mcp_servers.desired_active_servers,
                                home_dir=home_dir,
                                plugins_root=plugins_root,
                            )
                        )
                        runtime_drift = desired_active != mcp_servers.runtime_server_configs
                    except Exception:  # noqa: BLE001 - fail safe to reconcile active MCP servers
                        runtime_drift = True
                if mcp_set_changed or explicit_approve_or_revoke or runtime_drift:
                    mcp_error = await mcp_servers.reload_active_servers(
                        home_dir=home_dir,
                        plugins_root=plugins_root,
                        write_event=write_event,
                    )
                    if error is None and mcp_error is not None:
                        error = mcp_error
            except Exception:  # noqa: BLE001 - do not crash RPC if MCP reload fails
                _logger.exception("Failed to reload MCP servers after %s", command.type)
                if error is None:
                    error = "Plugin updated, but reloading MCP servers failed."

        if error is None or state_changed:
            try:
                snapshot = await anyio.to_thread.run_sync(rpc_plugins_snapshot, manager)
                write_event(RpcPluginsReported(command_id=command_id, snapshot=snapshot))
            except PluginError as exc:
                if error is None:
                    error = redact_url_credentials(str(exc))
            except Exception:  # noqa: BLE001 - do not crash RPC if reporting fails
                _logger.exception("Failed to build plugin snapshot after %s", command.type)
                if error is None:
                    error = "Plugin updated, but reading plugin state failed."
    except anyio.get_cancelled_exc_class():
        outer_cancelled = True
        raise
    finally:
        if outer_cancelled:
            send.close()
        else:
            await _finish_plugin_command(
                command_id=command_id,
                command_type=command.type,
                error=error,
                entry_count=entry_count,
                send=send,
                write_event=write_event,
                command_completed_factory=command_completed_factory,
            )


async def _finish_plugin_command(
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
            write_rpc_command_error(
                command_id=command_id,
                command_type=command_type,
                message=error,
                write_event=write_event,
            )
        else:
            write_event(
                RpcCommandFinished(
                    command_id=command_id,
                    command_type=command_type,
                    ok=True,
                    error=None,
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
    "PluginMutationCommand",
    "rpc_plugins_snapshot",
    "start_rpc_get_plugins_command",
    "start_rpc_plugin_mutation_command",
]
