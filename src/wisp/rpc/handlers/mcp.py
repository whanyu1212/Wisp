"""RPC handlers that connect, change, and restart MCP servers without restarting Wisp.

Each command first changes the user settings file (``reconnect_mcp`` changes
nothing), then reloads every configured server from it, restarts the runtime's MCP
connections, and gives the session a tool registry selected the same way as at
startup. The reply is the resulting ``rpc.mcp`` status. The commands run as
sequential RPC commands, so they wait for an active prompt to finish instead of
changing its tools mid-run. Once started they cannot be cancelled: stopping after
the settings changed would leave the running servers out of step with the file, and
MCP startup is already bounded by its own timeout.

A host whose runtime was built without connecting its servers connects them here
too, in the background, so it can serve the session's transcript first. That
connect is not an RPC command: agent runs wait for it (see
:meth:`RpcMcpServers.wait_for_startup`), and it takes the same lock as a restart,
so the two never start servers at once.
"""

from __future__ import annotations

import logging
import webbrowser
from collections.abc import Callable, Mapping
from contextlib import suppress
from dataclasses import dataclass
from functools import partial
from importlib import import_module
from pathlib import Path
from typing import TYPE_CHECKING, Literal

import anyio
from anyio.abc import TaskGroup
from anyio.streams.memory import MemoryObjectSendStream
from typing_extensions import TypeAliasType

from wisp.coding.session import CodingSession
from wisp.config.mcp_servers import (
    McpServerExistsError,
    McpSettingsError,
    add_user_mcp_servers,
    load_user_mcp_servers,
    mark_user_mcp_tools_read_only,
    parse_mcp_snippet,
    remove_user_mcp_server,
    set_user_mcp_server_enabled,
    validated_mcp_server,
)
from wisp.events import (
    ErrorEvent,
    McpStatusUpdated,
    RpcCommandFinished,
    RpcMcpHeaderFrom,
    RpcMcpLoginStarted,
    RpcMcpServerLaunch,
    RpcMcpServerPreview,
    RpcMcpServerSnapshot,
    RpcMcpSnippetPreviewed,
    RpcMcpStatusReported,
    RpcMcpStatusSnapshot,
)
from wisp.mcp.config import McpServerConfig, header_template_variable
from wisp.mcp.credentials import McpTokenStore, uses_header_authorization
from wisp.messages import Message
from wisp.plugins.manager import PluginManager
from wisp.plugins.mcp import load_effective_mcp_servers
from wisp.plugins.models import PluginError
from wisp.plugins.project import canonical_project_key
from wisp.plugins.store import PluginStore
from wisp.rpc.commands import (
    AddMcpServerCommand,
    LoginMcpServerCommand,
    LogoutMcpServerCommand,
    MarkMcpToolsReadOnlyCommand,
    PreviewMcpSnippetCommand,
    ReconnectMcpCommand,
    RemoveMcpServerCommand,
    SetMcpServerEnabledCommand,
)
from wisp.rpc.coordinator import (
    _RpcCommandCompleted,
    _RpcControlEvent,
    _RpcRunningCommand,
    _RpcSessionState,
)
from wisp.rpc.lifecycle import RpcCommandLifecycle, RpcEventWriter
from wisp.runtime.api import WispRuntime
from wisp.runtime.extensions import restart_mcp_servers
from wisp.runtime.registry import ToolRegistry
from wisp.tools.mcp_servers import (
    PROPOSE_MCP_SERVER,
    PROPOSE_MCP_SERVER_CHANGE,
    control_characters,
    proposed_change,
    proposed_server,
    secret_like_argument,
)
from wisp.tools.selection import select_tools

if TYPE_CHECKING:
    from wisp.mcp.runtime import McpRuntime, McpStartupDiagnostic

McpServerCommand = TypeAliasType(
    "McpServerCommand",
    AddMcpServerCommand
    | RemoveMcpServerCommand
    | SetMcpServerEnabledCommand
    | MarkMcpToolsReadOnlyCommand
    | ReconnectMcpCommand
    | LoginMcpServerCommand
    | LogoutMcpServerCommand,
)
RunningCommandFactory = TypeAliasType("RunningCommandFactory", Callable[..., _RpcRunningCommand])
CommandCompletedFactory = TypeAliasType(
    "CommandCompletedFactory", Callable[..., _RpcCommandCompleted]
)

# MCP tool names all start with this; see `wisp.mcp.tool`.
_MCP_TOOL_PREFIX = "mcp__"
_logger = logging.getLogger(__name__)


@dataclass(frozen=True)
class RpcToolSelection:
    """The startup tool-exposure options, re-applied after MCP servers restart."""

    all_tools: bool
    allow_read_tools: bool
    allowed_tools: tuple[str, ...]

    def select(self, runtime: WispRuntime) -> ToolRegistry:
        """Select tools from the runtime's current registry.

        An explicitly allowed MCP tool that no longer exists is skipped rather than
        rejected: its server was removed, disabled, or failed after startup, and
        built-in names were already checked when Wisp started.

        Args:
            runtime (WispRuntime): Runtime whose registered tools are selected.

        Returns:
            ToolRegistry: The tools a session may expose.
        """

        return select_tools(
            runtime.tools,
            all_tools=self.all_tools,
            allow_read_tools=self.allow_read_tools,
            allowed_tools=self.allowed_tools,
            ignored_unknown_prefixes=(_MCP_TOOL_PREFIX,),
        )


class RpcMcpServers:
    """Change and restart one host's MCP servers between agent runs."""

    def __init__(
        self,
        *,
        runtime: WispRuntime,
        agent: CodingSession,
        tool_selection: RpcToolSelection,
        revoke_session_tool_grants: Callable[[str], None],
        client_opens_urls: bool = False,
        home_dir: Path | None = None,
        plugins_root: Path | None = None,
    ) -> None:
        self._runtime = runtime
        self._agent = agent
        self._tool_selection = tool_selection
        self._revoke_session_tool_grants = revoke_session_tool_grants
        self._client_opens_urls = client_opens_urls
        self._home_dir = home_dir
        self._plugins_root = plugins_root
        # A confirmed proposal saved settings during a run; servers restart once
        # the run ends, because a run's tools cannot change while it uses them.
        self._restart_after_run = False
        # The startup connect runs outside the command queue, so without this lock
        # an MCP command sent meanwhile would start a second set of servers.
        self._restart_lock = anyio.Lock()
        self._startup_settled = anyio.Event()
        if not runtime.mcp_connecting:
            self._startup_settled.set()

    async def prepare_startup_project_move(self) -> None:
        """Re-resolve deferred startup MCP configs when resume restores another project."""

        if not self._runtime.mcp_connecting:
            return
        try:
            servers = await anyio.to_thread.run_sync(self._load_active_servers)
        except McpSettingsError:
            servers = ()
        self._runtime.prepare_deferred_mcp_servers(servers)
        if not self._runtime.mcp_connecting:
            self._startup_settled.set()

    async def connect_at_startup(self) -> tuple[str, ...]:
        """Connect the servers a runtime built with ``connect_mcp=False`` left unstarted.

        Runs once, beside the command queue. Agent runs wait for it through
        :meth:`wait_for_startup` and are released however it ends, including by
        cancellation, so a failed connect leaves a session without MCP tools
        instead of one that never answers.

        Returns:
            tuple[str, ...]: A sanitized message for each server that did not start,
                or for the MCP runtime as a whole. Empty when every server
                connected, or when an MCP command restarted them first.
        """

        try:
            # Importing the MCP SDK takes a few hundred milliseconds, and seconds
            # before its bytecode is cached. On the event loop that would stall the
            # commands this connect runs beside, so a worker thread imports it. A
            # failure is left to the restart below, which imports it again and
            # records the servers as failed.
            with suppress(Exception):
                await anyio.to_thread.run_sync(
                    import_module, "wisp.mcp.runtime", abandon_on_cancel=True
                )
            async with self._restart_lock:
                if not self._runtime.mcp_connecting:
                    return ()
                error = await self._restart_locked(
                    self._runtime.mcp_server_configs, beside_command_queue=True
                )
            if error is not None:
                return ("MCP servers could not be started; their tools are unavailable",)
            mcp_runtime = self._runtime.mcp_runtime
            if mcp_runtime is None:
                return ()
            return tuple(diagnostic.message for diagnostic in mcp_runtime.diagnostics)
        finally:
            self._startup_settled.set()

    async def wait_for_startup(self) -> None:
        """Wait until the startup connect has ended and the session has its tools.

        Returns at once when the runtime's servers were connected before the host
        started. An agent run awaits this before it begins: a run's tools cannot
        change while it uses them, so the MCP tools must be registered first.
        """

        await self._startup_settled.wait()

    def confirm_proposal(self, tool_name: str, arguments: Mapping[str, object]) -> str | None:
        """Apply a proposal the user confirmed, from the arguments they were shown.

        The settings change is saved now; servers restart when the current run
        ends (see :meth:`restart_after_run`).

        Args:
            tool_name (str): `propose_mcp_server` or `propose_mcp_server_change`.
            arguments (Mapping[str, object]): The confirmed tool call's arguments.

        Returns:
            str | None: Why the proposal could not be applied, or None once saved.
        """

        try:
            if tool_name == PROPOSE_MCP_SERVER:
                server = proposed_server(arguments)
                # Checked again here: the confirmation must never save a secret or
                # a command whose display could have been disguised.
                if control_characters(server):
                    return "The proposal contains control characters; it was not saved."
                if secret_like_argument(server) is not None:
                    return "The proposal seems to contain a secret value; it was not saved."
                add_user_mcp_servers((server,), replace=arguments.get("replace") is True)
            elif tool_name == PROPOSE_MCP_SERVER_CHANGE:
                name, action = proposed_change(arguments)
                if action == "remove":
                    remove_user_mcp_server(name)
                else:
                    set_user_mcp_server_enabled(name, False)
            else:
                return f"Unknown MCP proposal tool {tool_name}"
        except McpServerExistsError as exc:
            return f"{exc}. Propose it again with replace set to true to overwrite it."
        except McpSettingsError as exc:
            return str(exc)
        self._restart_after_run = True
        return None

    def desired_active_servers(
        self,
        *,
        home_dir: Path | None = None,
        plugins_root: Path | None = None,
    ) -> tuple[McpServerConfig, ...]:
        """Return effective user + approved plugin MCP server definitions."""

        return self._load_active_servers(home_dir=home_dir, plugins_root=plugins_root)

    @property
    def runtime_server_configs(self) -> tuple[McpServerConfig, ...]:
        """Return the MCP server configurations currently active in the runtime."""

        return self._runtime.mcp_server_configs

    def _load_active_servers(
        self,
        *,
        home_dir: Path | None = None,
        plugins_root: Path | None = None,
    ) -> tuple[McpServerConfig, ...]:
        resolved_home = home_dir if home_dir is not None else self._home_dir
        resolved_root = plugins_root if plugins_root is not None else self._plugins_root
        user_servers = load_user_mcp_servers(home_dir=resolved_home)
        try:
            return load_effective_mcp_servers(
                home_dir=resolved_home,
                plugins_root=resolved_root,
                user_servers=user_servers,
                project_root=self._agent.project_context_root,
                trusted=self._agent.trusted,
            )
        except PluginError as exc:
            _logger.warning("Could not load approved plugin MCP servers: %s", exc)
            return user_servers

    async def reconcile_for_project_transition(
        self,
        *,
        home_dir: Path | None = None,
        plugins_root: Path | None = None,
        write_event: RpcEventWriter | None = None,
    ) -> str | None:
        """Restart MCP servers only if the active set changed after a project/trust transition."""

        if self._agent.busy:
            return None
        try:
            desired = await anyio.to_thread.run_sync(
                partial(self._load_active_servers, home_dir=home_dir, plugins_root=plugins_root)
            )
        except McpSettingsError as exc:
            if self.runtime_server_configs:
                await self._restart(())
                if write_event is not None:
                    write_event(McpStatusUpdated(status=rpc_mcp_status_snapshot(self._runtime)))
                return f"MCP servers were stopped because user settings could not be read: {exc}"
            return f"MCP servers were not restarted: {exc}"
        if desired == self.runtime_server_configs:
            return None
        error = await self._restart(desired)
        if write_event is not None:
            write_event(McpStatusUpdated(status=rpc_mcp_status_snapshot(self._runtime)))
        return error

    async def reload_active_servers(
        self,
        *,
        home_dir: Path | None = None,
        plugins_root: Path | None = None,
        write_event: RpcEventWriter | None = None,
    ) -> str | None:
        """Reload user + approved plugin MCP servers and restart connections."""

        try:
            servers = await anyio.to_thread.run_sync(
                partial(self._load_active_servers, home_dir=home_dir, plugins_root=plugins_root)
            )
        except McpSettingsError as exc:
            return f"MCP servers were not restarted: {exc}"
        error = await self._restart(servers)
        if write_event is not None:
            write_event(McpStatusUpdated(status=rpc_mcp_status_snapshot(self._runtime)))
        return error

    async def restart_after_run(self) -> str | None:
        """Restart servers if a confirmed proposal changed them during the run.

        Call only once the run has ended and before the next one starts.

        Returns:
            str | None: A sanitized error if the servers could not be restarted.
        """

        if not self._restart_after_run:
            return None
        if self._agent.busy:
            # The run did not release the session; keep the change pending so the
            # session never ends up with tools from closed connections.
            return "MCP servers restart after the next reply, once the session is idle."
        self._restart_after_run = False
        try:
            servers = await anyio.to_thread.run_sync(self._load_active_servers)
        except McpSettingsError as exc:
            return f"MCP servers were not restarted: {exc}"
        error = await self._restart(servers)
        if error is not None:
            return error
        # No status request is waiting for this restart, so a server that failed
        # to start would otherwise go unnoticed after the user confirmed it.
        failures = [
            server.error
            for server in rpc_mcp_status_snapshot(self._runtime, recovery=False).servers
            if server.status == "unavailable" and server.error is not None
        ]
        return "; ".join(failures) or None

    def start(
        self,
        command: McpServerCommand,
        *,
        running_command: _RpcRunningCommand | None,
        session_state: _RpcSessionState,
        task_group: TaskGroup,
        send: MemoryObjectSendStream[_RpcControlEvent],
        write_event: RpcEventWriter,
        running_command_factory: RunningCommandFactory = _RpcRunningCommand,
        command_completed_factory: CommandCompletedFactory = _RpcCommandCompleted,
    ) -> _RpcRunningCommand | None:
        """Start one MCP command as the host's running command.

        Returns:
            _RpcRunningCommand | None: The new running command, or the existing one
                unchanged when the command is rejected because another is active.
        """

        lifecycle = RpcCommandLifecycle.for_command(command, write_event=write_event)
        if running_command is not None:
            lifecycle.fail("Change MCP servers after the current operation finishes")
            return running_command
        cancel_scope = anyio.CancelScope()
        task_group.start_soon(
            self._run,
            command,
            lifecycle.command_id,
            session_state.history,
            session_state.entry_count,
            cancel_scope,
            send.clone(),
            write_event,
            command_completed_factory,
        )
        return running_command_factory(
            command_id=lifecycle.command_id,
            command_type=command.type,
            cancel_scope=cancel_scope,
        )

    async def _run(
        self,
        command: McpServerCommand,
        command_id: str,
        history: tuple[Message, ...],
        entry_count: int,
        cancel_scope: anyio.CancelScope,
        send: MemoryObjectSendStream[_RpcControlEvent],
        write_event: RpcEventWriter,
        command_completed_factory: CommandCompletedFactory,
    ) -> None:
        error: str | None = None
        try:
            if isinstance(command, LoginMcpServerCommand):
                # Signing in waits for the user, so unlike the other changes it
                # can be cancelled; nothing is saved until it succeeds.
                with cancel_scope:
                    error = await self._sign_in(command, command_id, write_event)
                if cancel_scope.cancelled_caught:
                    error = "Signing in was cancelled"
                if error is None:
                    with anyio.CancelScope(shield=True):
                        error = await self._apply(command, command_id, write_event)
            else:
                # `cancel_scope` belongs to the running-command contract; shielding
                # inside it makes a cancel request a no-op (see the module docstring).
                with cancel_scope, anyio.CancelScope(shield=True):
                    error = await self._apply(command, command_id, write_event)
        except Exception as exc:  # noqa: BLE001 - command failures must not stop RPC
            error = f"MCP servers could not be changed: {type(exc).__name__}"
        finally:
            async with send:
                if error is not None:
                    write_event(ErrorEvent(message=error))
                write_event(
                    RpcCommandFinished(
                        command_id=command_id,
                        command_type=command.type,
                        ok=error is None,
                        error=error,
                    )
                )
                await send.send(
                    command_completed_factory(
                        command_id=command_id,
                        command_type=command.type,
                        ok=error is None,
                        history=history,
                        entry_count=entry_count,
                    )
                )

    async def _apply(
        self, command: McpServerCommand, command_id: str, write_event: RpcEventWriter
    ) -> str | None:
        """Change the settings for ``command``, restart MCP servers, and report status.

        Returns:
            str | None: Why the change or restart failed, or None.
        """

        try:
            if isinstance(command, LogoutMcpServerCommand):
                await anyio.to_thread.run_sync(self._sign_out, command.name)
            elif isinstance(command, MarkMcpToolsReadOnlyCommand):
                await anyio.to_thread.run_sync(self._ensure_user_owned_server, command.name)
                remote_names, started = self._accepted_hints(command)
                await anyio.to_thread.run_sync(
                    lambda: mark_user_mcp_tools_read_only(
                        command.name,
                        remote_names,
                        started=started,
                        home_dir=self._home_dir,
                    )
                )
            elif not isinstance(command, LoginMcpServerCommand):
                await anyio.to_thread.run_sync(self._apply_settings_change, command)
            servers = await anyio.to_thread.run_sync(self._load_active_servers)
        except McpSettingsError as exc:
            return str(exc)
        error = await self._restart(servers)
        write_event(
            RpcMcpStatusReported(
                command_id=command_id, status=rpc_mcp_status_snapshot(self._runtime)
            )
        )
        return error

    async def _sign_in(
        self, command: LoginMcpServerCommand, command_id: str, write_event: RpcEventWriter
    ) -> str | None:
        """Sign in to one saved HTTP server in the user's browser.

        Returns:
            str | None: Why signing in failed, or None once the tokens are saved.
        """

        # Imported here: the MCP SDK is loaded only when it is needed.
        from wisp.mcp.oauth import McpLoginError, login_mcp_server

        try:
            servers = await anyio.to_thread.run_sync(self._load_active_servers)
        except McpSettingsError as exc:
            return str(exc)
        server = next((server for server in servers if server.name == command.name), None)
        if server is None:
            return f"no MCP server named {command.name!r} is configured"

        async def show(url: str) -> None:
            write_event(
                RpcMcpLoginStarted(command_id=command_id, name=server.name, authorization_url=url)
            )
            if not self._client_opens_urls:
                # The host runs on the user's machine; without a browser or when
                # the client delegates URL opening, it still receives the URL.
                await anyio.to_thread.run_sync(webbrowser.open, url)

        try:
            await login_mcp_server(server, store=self._token_store(), open_url=show)
        except McpLoginError as exc:
            return str(exc)
        return None

    def _accepted_hints(
        self, command: MarkMcpToolsReadOnlyCommand
    ) -> tuple[tuple[str, ...], McpServerConfig]:
        """Resolve the confirmed tools to remote names from the running server's hints.

        Returns:
            tuple[tuple[str, ...], McpServerConfig]: The tools' remote names, and the
                settings the server was started with.

        Raises:
            McpSettingsError: If a tool is not one the running server currently says
                is read-only and `tool_safety` leaves unset. A server that is not
                running hints nothing.
        """

        mcp_runtime = self._runtime.mcp_runtime
        hints = mcp_runtime.read_only_hints_for(command.name) if mcp_runtime is not None else {}
        if unknown := [name for name in command.tool_names if name not in hints]:
            raise McpSettingsError(
                f"MCP server {command.name!r} does not say these tools are read-only: "
                f"{', '.join(unknown)}; refresh and try again"
            )
        # A server with hints was started from one of these settings.
        (started,) = (
            server for server in self._runtime.mcp_server_configs if server.name == command.name
        )
        return tuple(hints[name] for name in command.tool_names), started

    def _plugin_server_owners(self, name: str) -> tuple[str, ...]:
        try:
            installed = PluginManager(
                home_dir=self._home_dir,
                plugins_root=self._plugins_root,
            ).list_installed_plugins()
        except (PluginError, OSError):
            return ()
        enabled_owners = tuple(
            sorted(
                record.plugin_id
                for record in installed
                if record.enabled and name in record.approved_mcp_servers
            )
        )
        if enabled_owners:
            return enabled_owners
        return tuple(
            sorted(record.plugin_id for record in installed if name in record.approved_mcp_servers)
        )

    def _project_plugin_server_owners(self, name: str) -> tuple[str, ...]:
        project_root = self._agent.project_context_root
        if not self._agent.trusted or project_root is None:
            return ()
        try:
            approvals = PluginStore(
                home_dir=self._home_dir,
                root=self._plugins_root,
            ).load_project_approvals()
        except (PluginError, OSError):
            return ()
        proj_entries = approvals.projects.get(canonical_project_key(project_root), {})
        return tuple(
            sorted(
                plugin_id for plugin_id, server_map in proj_entries.items() if name in server_map
            )
        )

    def _is_user_configured_server(self, name: str) -> bool:
        return any(server.name == name for server in load_user_mcp_servers(home_dir=self._home_dir))

    def _ensure_user_owned_server(self, name: str) -> None:
        if self._is_user_configured_server(name):
            return
        owners = (*self._project_plugin_server_owners(name), *self._plugin_server_owners(name))
        if owners:
            raise McpSettingsError(
                f"MCP server {name!r} is provided by plugin {owners[0]!r}; "
                "per-tool read-only overrides apply only to user-configured MCP servers"
            )

    def _apply_settings_change(self, command: McpServerCommand) -> None:
        if isinstance(command, (RemoveMcpServerCommand, SetMcpServerEnabledCommand)):
            if not self._is_user_configured_server(command.name):
                user_owners = self._plugin_server_owners(command.name)
                project_owners = self._project_plugin_server_owners(command.name)
                if user_owners or project_owners:
                    owner = project_owners[0] if project_owners else user_owners[0]
                    if isinstance(command, SetMcpServerEnabledCommand):
                        if not command.enabled:
                            manager = PluginManager(
                                home_dir=self._home_dir,
                                plugins_root=self._plugins_root,
                            )
                            project_root = self._agent.project_context_root
                            try:
                                for plugin_id in user_owners:
                                    manager.revoke_plugin_mcp_server(plugin_id, command.name)
                                if project_root is not None:
                                    for plugin_id in project_owners:
                                        manager.revoke_project_plugin_mcp_server(
                                            project_root, plugin_id, command.name
                                        )
                            except (PluginError, OSError) as exc:
                                raise McpSettingsError(str(exc)) from exc
                            return
                        raise McpSettingsError(
                            f"MCP server {command.name!r} is provided by plugin {owner!r}; "
                            f"approve it with /plugin mcp approve {owner} {command.name}"
                        )
                    raise McpSettingsError(
                        f"MCP server {command.name!r} is provided by plugin {owner!r}; "
                        "disable it to revoke approval or uninstall the plugin with "
                        f"/plugin uninstall {owner}"
                    )
        _change_settings(command, home_dir=self._home_dir)

    def _sign_out(self, name: str) -> None:
        if not self._token_store().delete(name):
            raise McpSettingsError(f"MCP server {name!r} is not signed in")

    def _token_store(self) -> McpTokenStore:
        return self._runtime.mcp_token_store or McpTokenStore()

    async def _restart(self, servers: tuple[McpServerConfig, ...]) -> str | None:
        """Restart MCP servers and hand the session the resulting tools.

        Per-tool session grants for MCP tools are revoked first: a server may now
        run a different command under the same name, so "allow this tool for the
        session" answers given to the old one must not carry over. Grants that are
        not tied to a tool, such as the permission mode, are kept.

        Returns:
            str | None: A sanitized error when the MCP runtime failed as a whole;
                per-server problems are reported in the status instead.
        """

        async with self._restart_lock:
            return await self._restart_locked(servers)

    async def _restart_locked(
        self, servers: tuple[McpServerConfig, ...], *, beside_command_queue: bool = False
    ) -> str | None:
        self._revoke_session_tool_grants(_MCP_TOOL_PREFIX)
        error: str | None = None
        try:
            await restart_mcp_servers(self._runtime, servers)
        except RuntimeError:
            error = "MCP servers could not be restarted; their tools are unavailable"
        finally:
            # The old registry refers to closed connections, so the session must
            # switch even when starting failed.
            if beside_command_queue:
                # A folder change may hold the session for the moment it takes to
                # save the move. Runs are still waiting for this connect, so nothing
                # holds it longer. A restart run as a command never waits: a busy
                # session there is an error, which replacing the registry raises.
                while self._agent.busy:
                    await anyio.sleep(0.01)
            self._agent.replace_tool_registry(self._tool_selection.select(self._runtime))
        return error


def handle_rpc_mcp_snippet_preview_command(
    command: PreviewMcpSnippetCommand,
    *,
    write_event: RpcEventWriter,
) -> None:
    """Report the servers a pasted snippet describes, without saving them.

    Errors name the problem without echoing snippet values, and the reply names
    environment variables only.
    """

    lifecycle = RpcCommandLifecycle.for_command(command, write_event=write_event)
    try:
        servers = parse_mcp_snippet(command.snippet)
    except McpSettingsError as exc:
        lifecycle.fail(str(exc))
        return
    except Exception:  # noqa: BLE001 - a malformed snippet must not stop the host
        lifecycle.fail("the snippet could not be parsed")
        return
    write_event(
        RpcMcpSnippetPreviewed(
            command_id=lifecycle.command_id,
            servers=tuple(
                RpcMcpServerPreview(name=server.name, launch=rpc_mcp_server_launch(server))
                for server in servers
            ),
        )
    )
    lifecycle.finish()


def _change_settings(command: McpServerCommand, *, home_dir: Path | None = None) -> None:
    """Apply one command's change to the user settings file.

    Raises:
        McpSettingsError: If the change is invalid or the file cannot be updated.
    """

    if isinstance(command, AddMcpServerCommand):
        entry: dict[str, object] = {
            "command": command.command,
            "args": command.args,
            "url": command.url,
            "env": command.env,
            "env_from": command.env_from,
            "headers": command.headers,
            "headers_from": command.headers_from,
        }
        server = validated_mcp_server(
            command.name, {key: value for key, value in entry.items() if value}
        )
        add_user_mcp_servers((server,), replace=command.replace, home_dir=home_dir)
    elif isinstance(command, RemoveMcpServerCommand):
        remove_user_mcp_server(command.name, home_dir=home_dir)
    elif isinstance(command, SetMcpServerEnabledCommand):
        expected = command.expected
        set_user_mcp_server_enabled(
            command.name,
            command.enabled,
            confirmed=(
                None if expected is None else lambda saved: rpc_mcp_server_launch(saved) == expected
            ),
            home_dir=home_dir,
        )


def rpc_mcp_server_launch(server: McpServerConfig) -> RpcMcpServerLaunch:
    """Return what ``server`` runs or connects to, naming environment variables only.

    Literal header values are reduced to their header names; a forwarded header
    names the variable whose value it sends.

    Args:
        server (McpServerConfig): Configured server.

    Returns:
        RpcMcpServerLaunch: The settings a user must see to confirm the server.
    """

    return RpcMcpServerLaunch(
        command=server.command,
        args=server.args,
        url=server.url,
        env_names=tuple(name for name, _value in server.env),
        env_from=server.env_from,
        header_names=tuple(name for name, _value in server.headers),
        headers_from=tuple(
            RpcMcpHeaderFrom(header=header, variable=variable, scheme=scheme)
            for header, (scheme, variable) in (
                (header, header_template_variable(template))
                for header, template in server.headers_from
            )
        ),
    )


def rpc_mcp_status_snapshot(runtime: WispRuntime, *, recovery: bool = True) -> RpcMcpStatusSnapshot:
    """Return sanitized status for every configured MCP server, sorted by name.

    Args:
        runtime (WispRuntime): Runtime whose MCP connections are reported.
        recovery (bool): Include troubleshooting steps outside compact restart notices.

    Returns:
        RpcMcpStatusSnapshot: Status and launch settings, without environment values.
    """

    configs = {server.name: server for server in runtime.mcp_server_configs}
    mcp_runtime = runtime.mcp_runtime
    running = mcp_runtime.server_names if mcp_runtime is not None else ()
    diagnostics = (
        {item.server_name: item for item in mcp_runtime.diagnostics}
        if mcp_runtime is not None
        else {}
    )
    names = sorted({*configs, *running, *runtime.disabled_mcp_servers, *runtime.failed_mcp_servers})
    snapshots: list[RpcMcpServerSnapshot] = []
    for name in names:
        config = configs.get(name)
        launch = rpc_mcp_server_launch(config) if config is not None else None
        diagnostic = diagnostics.get(name)
        if name in runtime.disabled_mcp_servers:
            snapshot = RpcMcpServerSnapshot(name=name, status="disabled", launch=launch)
        elif name in runtime.failed_mcp_servers:
            snapshot = RpcMcpServerSnapshot(
                name=name,
                status="unavailable",
                error=f"MCP server {name} is unavailable: the MCP runtime could not start",
                launch=launch,
            )
        elif runtime.mcp_connecting:
            snapshot = RpcMcpServerSnapshot(name=name, status="connecting", launch=launch)
        elif mcp_runtime is None or name not in running:
            continue
        elif diagnostic is not None:
            snapshot = RpcMcpServerSnapshot(
                name=name,
                status="unavailable",
                error=diagnostic.status_message(config) if recovery else diagnostic.message,
                launch=launch,
            )
        else:
            snapshot = RpcMcpServerSnapshot(
                name=name,
                status="connected" if mcp_runtime.is_connected(name) else "disconnected",
                tool_names=mcp_runtime.tool_names_for(name),
                read_only_tool_names=mcp_runtime.read_only_tool_names_for(name),
                read_only_hint_tool_names=tuple(mcp_runtime.read_only_hints_for(name)),
                launch=launch,
            )
        sign_in = _sign_in_state(config, mcp_runtime, diagnostic)
        if sign_in is not None:
            snapshot = snapshot.model_copy(update={"sign_in": sign_in})
        snapshots.append(snapshot)
    return RpcMcpStatusSnapshot(servers=tuple(snapshots))


def _sign_in_state(
    config: McpServerConfig | None,
    mcp_runtime: McpRuntime | None,
    diagnostic: McpStartupDiagnostic | None,
) -> Literal["required", "signed_in", "available"] | None:
    """Return a server's OAuth sign-in state, or None when it cannot sign in."""

    if config is None or config.url is None or uses_header_authorization(config):
        return None
    if diagnostic is not None and diagnostic.code == "login-required":
        return "required"
    if mcp_runtime is not None and mcp_runtime.needs_sign_in(config.name):
        return "required"
    if mcp_runtime is not None and mcp_runtime.is_signed_in(config.name):
        return "signed_in"
    return "available"
