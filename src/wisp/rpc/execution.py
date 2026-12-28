"""Transport-independent command execution for the RPC frontend."""

from __future__ import annotations

import logging
from collections.abc import AsyncIterator, Awaitable, Callable
from pathlib import Path
from typing import assert_never

from anyio.abc import TaskGroup
from anyio.streams.memory import MemoryObjectSendStream
from typing_extensions import TypeAliasType

from wisp.coding import CodingSession
from wisp.coding.session import DirectoryChangeError
from wisp.config.settings import SettingsDocumentError
from wisp.events import RpcPermissionsReported, WispEvent
from wisp.rpc.commands import (
    AddMcpServerCommand,
    AddPluginMarketplaceCommand,
    ApprovalCommand,
    BackgroundToolCallCommand,
    BeginDeviceCodeCommand,
    CancelCommand,
    CancelProcessCommand,
    ChangeDirectoryCommand,
    CheckUpdateCommand,
    ClearQueueCommand,
    CloneSessionCommand,
    CompactCommand,
    ConfigureCommand,
    DeleteSessionCommand,
    DisconnectProviderCommand,
    FollowUpCommand,
    ForgetTrustCommand,
    ForkSessionCommand,
    GetCodemodeCommand,
    GetCommandsCommand,
    GetConnectionCatalogCommand,
    GetGitDiffCommand,
    GetMcpStatusCommand,
    GetMessagesCommand,
    GetModelCatalogCommand,
    GetPermissionsCommand,
    GetPluginsCommand,
    GetProcessesCommand,
    GetProcessOutputCommand,
    GetProjectFilesCommand,
    GetQueueStateCommand,
    GetSessionsCommand,
    GetSessionStatsCommand,
    GetSessionTreeCommand,
    GetSettingsCommand,
    GetSkillsCommand,
    GetStateCommand,
    GetSubagentsCommand,
    GetTrustCommand,
    InitCommand,
    InstallPluginCommand,
    InstallUpdateCommand,
    LoginMcpServerCommand,
    LogoutMcpServerCommand,
    MarkMcpToolsReadOnlyCommand,
    NavigateSessionTreeCommand,
    NewSessionCommand,
    ParsedRpcCommand,
    PopQueueCommand,
    PreviewMcpSnippetCommand,
    ProcessWakeCommand,
    PromptCommand,
    ReconnectMcpCommand,
    ReloadCommand,
    RemoveMcpServerCommand,
    RemovePluginMarketplaceCommand,
    RevokeCommandRuleCommand,
    RunShellCommand,
    SelectSessionCommand,
    SetCodemodeCommand,
    SetMcpServerEnabledCommand,
    SetPermissionsCommand,
    SetPluginEnabledCommand,
    SetPluginMcpServerApprovedCommand,
    SetQueueModeCommand,
    SetSessionNameCommand,
    SetSubagentModelCommand,
    SetSubagentsCommand,
    SetTrustCommand,
    ShutdownCommand,
    SteerCommand,
    StoreApiKeyCommand,
    TrustCommand,
    UninstallPluginCommand,
    UnrevertSessionTreeCommand,
    UpdatePluginCommand,
    UpdatePluginMarketplaceCommand,
    UpdateSettingsCommand,
)
from wisp.rpc.handlers.inspection import rpc_workspace_report
from wisp.rpc.handlers.mcp import (
    McpServerCommand,
    RpcMcpServers,
    handle_rpc_mcp_snippet_preview_command,
)
from wisp.rpc.handlers.plugins import (
    refresh_project_plugin_state,
    start_rpc_get_plugins_command,
    start_rpc_plugin_mutation_command,
)
from wisp.rpc.handlers.processes import (
    handle_background_tool_call,
    handle_get_process_output,
    handle_get_processes,
    start_cancel_process_command,
)
from wisp.rpc.handlers.project_files import ProjectFilesPublisher, RpcProjectFiles
from wisp.rpc.handlers.reload import RpcSettingsReloader
from wisp.rpc.handlers.shell import start_rpc_shell_command
from wisp.rpc.session.process_exits import background_processes
from wisp.rpc.working_directory import DirectoryMove, directory_move_events
from wisp.runtime.api import WispRuntime
from wisp.sessions.jsonl import JsonlSessionStore

from .configuration import RpcProjectConfiguration, _RpcConfigureOverrides
from .coordinator import (
    RpcCoordinator,
    _RpcCommandCompleted,
    _RpcControlEvent,
    _RpcDispatchResult,
    _RpcRunningCommand,
    _RpcSessionState,
)
from .handlers.codemode import handle_rpc_codemode_command
from .handlers.configure import handle_rpc_configure_command
from .handlers.control import (
    RpcApprovalResolver,
    RpcTrustResolver,
    _RpcControlCommand,
    handle_rpc_control_command,
)
from .handlers.inspection import (
    handle_rpc_commands_command,
    handle_rpc_connection_catalog_command,
    handle_rpc_mcp_status_command,
    handle_rpc_model_catalog_command,
    handle_rpc_skills_command,
    handle_rpc_state_command,
)
from .handlers.settings import (
    handle_rpc_get_settings_command,
    handle_rpc_update_settings_command,
)
from .handlers.subagents import handle_rpc_subagents_command
from .handlers.trust import (
    ApplyProjectTrust,
    RpcProjectTrustGate,
    handle_rpc_forget_trust_command,
    handle_rpc_get_trust_command,
    handle_rpc_set_trust_command,
)
from .lifecycle import RpcCommandLifecycle, RpcEventWriter
from .session.mutation import (
    start_rpc_clone_session_command,
    start_rpc_delete_session_command,
    start_rpc_fork_session_command,
    start_rpc_navigate_session_tree_command,
    start_rpc_select_session_command,
    start_rpc_set_session_name_command,
    start_rpc_unrevert_session_tree_command,
)
from .session.queue import _RpcQueueCommand, handle_rpc_queue_command
from .session.read import (
    start_rpc_messages_command,
    start_rpc_session_tree_command,
    start_rpc_sessions_command,
)
from .session.run import (
    handle_rpc_new_session_command,
    rpc_has_durable_completion,
    rpc_session_entry_count,
    rpc_session_run_start,
    run_rpc_compact_command,
    run_rpc_prompt_command,
    run_rpc_session_stats_command,
    start_rpc_compact_command,
    start_rpc_init_command,
    start_rpc_prompt_command,
    start_rpc_session_stats_command,
    updated_rpc_history,
)
from .session.state import rpc_session_state, updated_rpc_session_state

_logger = logging.getLogger(__name__)

RpcEventRenderer = TypeAliasType(
    "RpcEventRenderer", Callable[[AsyncIterator[WispEvent]], Awaitable[None]]
)
RunningCommandFactory = TypeAliasType("RunningCommandFactory", Callable[..., _RpcRunningCommand])
CommandCompletedFactory = TypeAliasType(
    "CommandCompletedFactory", Callable[..., _RpcCommandCompleted]
)


DirectoryChanger = TypeAliasType("DirectoryChanger", Callable[[str], Awaitable[DirectoryMove]])
"""Moves the agent's working directory, and project, and refreshes what depends on it."""


class RpcCommandExecutor:
    """Validate, launch, and report RPC commands independently from stdin."""

    def __init__(
        self,
        *,
        agent: CodingSession,
        runtime: WispRuntime,
        sessions: JsonlSessionStore,
        session_state: _RpcSessionState,
        task_group: TaskGroup,
        send: MemoryObjectSendStream[_RpcControlEvent],
        approval_policy: RpcApprovalResolver,
        trust_gate: RpcTrustResolver,
        configure_overrides: _RpcConfigureOverrides,
        coordinator: RpcCoordinator,
        write_event: RpcEventWriter,
        render_events: RpcEventRenderer,
        running_command_factory: RunningCommandFactory = _RpcRunningCommand,
        command_completed_factory: CommandCompletedFactory = _RpcCommandCompleted,
        defer_until_after_flush: Callable[[Callable[[], None]], None] | None = None,
        project_files: RpcProjectFiles | None = None,
        publish_project_files: ProjectFilesPublisher | None = None,
        mcp_servers: RpcMcpServers | None = None,
        outbound_frame_limit: int | None = None,
        change_directory: DirectoryChanger | None = None,
        project_configuration: RpcProjectConfiguration | None = None,
        settings_reloader: RpcSettingsReloader | None = None,
        project_trust_gate: RpcProjectTrustGate | None = None,
        apply_project_trust: ApplyProjectTrust | None = None,
        record_trust_decision: Callable[[Path, bool], None] | None = None,
        clear_trust_decision: Callable[[Path], None] | None = None,
        plugins_home_dir: Path | None = None,
        plugins_root: Path | None = None,
    ) -> None:
        self.plugins_home_dir = plugins_home_dir
        self.plugins_root = plugins_root
        self.project_configuration = project_configuration
        self.settings_reloader = settings_reloader
        self.project_trust_gate = project_trust_gate
        self.apply_project_trust = apply_project_trust
        self.record_trust_decision = record_trust_decision
        self.clear_trust_decision = clear_trust_decision
        self.change_directory = change_directory
        self.project_files = project_files
        self.mcp_servers = mcp_servers
        self.publish_project_files = publish_project_files
        self.outbound_frame_limit = outbound_frame_limit
        self.agent = agent
        self.runtime = runtime
        self.sessions = sessions
        self.session_state = session_state
        self.task_group = task_group
        self.send = send
        self.approval_policy = approval_policy
        self.trust_gate = trust_gate
        self.configure_overrides = configure_overrides
        self.coordinator = coordinator
        self.write_event = write_event
        self.render_events = render_events
        self.running_command_factory = running_command_factory
        self.command_completed_factory = command_completed_factory
        self.defer_until_after_flush = defer_until_after_flush

    async def dispatch_parsed(
        self,
        command: ParsedRpcCommand,
        running_command: _RpcRunningCommand | None,
    ) -> _RpcDispatchResult:
        known = command.known
        if isinstance(known, ReloadCommand):
            self.coordinator.running_command = running_command
            return await self._dispatch_reload(known, running_command)
        if isinstance(known, ConfigureCommand):
            self.coordinator.running_command = running_command
            return self._dispatch_configure(
                known,
                provided_fields=command.provided_fields,
                running_command=running_command,
            )
        if isinstance(known, GetMessagesCommand):
            self.coordinator.running_command = running_command
            return self._dispatch_messages(
                known,
                provided_fields=command.provided_fields,
            )
        if isinstance(known, GetSessionsCommand):
            self.coordinator.running_command = running_command
            return self._dispatch_sessions(known)
        if isinstance(known, GetSessionTreeCommand):
            self.coordinator.running_command = running_command
            return self._dispatch_session_tree(known)
        if isinstance(known, SelectSessionCommand):
            self.coordinator.running_command = running_command
            return self._dispatch_select_session(known)
        if isinstance(known, CloneSessionCommand):
            self.coordinator.running_command = running_command
            return self._dispatch_clone_session(known)
        if isinstance(known, ForkSessionCommand):
            self.coordinator.running_command = running_command
            return self._dispatch_fork_session(known)
        if isinstance(known, NavigateSessionTreeCommand):
            self.coordinator.running_command = running_command
            return self._dispatch_navigate_session_tree(known)
        if isinstance(known, UnrevertSessionTreeCommand):
            self.coordinator.running_command = running_command
            return self._dispatch_unrevert_session_tree(known)
        if isinstance(known, SetSessionNameCommand):
            self.coordinator.running_command = running_command
            return self._dispatch_set_session_name(known)
        if isinstance(known, DeleteSessionCommand):
            self.coordinator.running_command = running_command
            return self._dispatch_delete_session(known, running_command)
        if isinstance(known, NewSessionCommand):
            self.coordinator.running_command = running_command
            return self._dispatch_new_session(known, running_command)
        if isinstance(known, GetStateCommand):
            self.coordinator.running_command = running_command
            return self._dispatch_state(known, running_command)
        if isinstance(
            known, (GetPermissionsCommand, SetPermissionsCommand, RevokeCommandRuleCommand)
        ):
            return self._dispatch_permissions(known, running_command)
        if isinstance(known, (GetCodemodeCommand, SetCodemodeCommand)):
            return self._dispatch_codemode(known, running_command)
        if isinstance(known, (GetSubagentsCommand, SetSubagentsCommand, SetSubagentModelCommand)):
            return self._dispatch_subagents(known, running_command)
        if isinstance(known, GetCommandsCommand):
            self.coordinator.running_command = running_command
            return self._dispatch_commands(known, running_command)
        if isinstance(known, GetModelCatalogCommand):
            self.coordinator.running_command = running_command
            return self._dispatch_model_catalog(known, running_command)
        if isinstance(known, GetConnectionCatalogCommand):
            self.coordinator.running_command = running_command
            return self._dispatch_connection_catalog(known, running_command)
        if isinstance(known, (GetProjectFilesCommand, GetGitDiffCommand)):
            if self.project_files is None or self.publish_project_files is None:
                RpcCommandLifecycle.for_command(known, write_event=self.write_event).fail(
                    "Project file discovery unavailable"
                )
                return _RpcDispatchResult(running_command=None)
            return _RpcDispatchResult(
                running_command=self.project_files.start(
                    known,
                    task_group=self.task_group,
                    send=self.send,
                    write_event=self.write_event,
                    publish=self.publish_project_files,
                    session=self.session_state.session,
                )
            )
        if isinstance(known, GetSkillsCommand):
            self.coordinator.running_command = running_command
            return self._dispatch_skills(known, running_command)
        if isinstance(known, GetPluginsCommand):
            return _RpcDispatchResult(
                running_command=start_rpc_get_plugins_command(
                    known,
                    session_state=self.session_state,
                    task_group=self.task_group,
                    send=self.send,
                    write_event=self.write_event,
                    home_dir=self.plugins_home_dir,
                    plugins_root=self.plugins_root,
                    project_root=self.agent.project_context_root,
                    trusted=self.agent.trusted,
                    running_command_factory=self.running_command_factory,
                    command_completed_factory=self.command_completed_factory,
                )
            )
        if isinstance(
            known,
            (
                AddPluginMarketplaceCommand,
                RemovePluginMarketplaceCommand,
                UpdatePluginMarketplaceCommand,
                InstallPluginCommand,
                UninstallPluginCommand,
                SetPluginEnabledCommand,
                UpdatePluginCommand,
                SetPluginMcpServerApprovedCommand,
            ),
        ):
            self.coordinator.running_command = running_command
            return _RpcDispatchResult(
                running_command=start_rpc_plugin_mutation_command(
                    known,
                    running_command=running_command,
                    agent=self.agent,
                    session_state=self.session_state,
                    task_group=self.task_group,
                    send=self.send,
                    write_event=self.write_event,
                    mcp_servers=self.mcp_servers,
                    home_dir=self.plugins_home_dir,
                    plugins_root=self.plugins_root,
                    running_command_factory=self.running_command_factory,
                    command_completed_factory=self.command_completed_factory,
                )
                or running_command
            )
        if isinstance(known, PreviewMcpSnippetCommand):
            self.coordinator.running_command = running_command
            handle_rpc_mcp_snippet_preview_command(known, write_event=self.write_event)
            return _RpcDispatchResult(running_command=running_command)
        if isinstance(known, GetMcpStatusCommand):
            self.coordinator.running_command = running_command
            return self._dispatch_mcp_status(known, running_command)
        if isinstance(
            known,
            (
                AddMcpServerCommand,
                RemoveMcpServerCommand,
                SetMcpServerEnabledCommand,
                MarkMcpToolsReadOnlyCommand,
                ReconnectMcpCommand,
                LoginMcpServerCommand,
                LogoutMcpServerCommand,
            ),
        ):
            self.coordinator.running_command = running_command
            return self._dispatch_mcp_servers(known, running_command)
        if isinstance(known, StoreApiKeyCommand):
            self.coordinator.running_command = running_command
            return self._dispatch_store_api_key(known, running_command)
        if isinstance(known, DisconnectProviderCommand):
            self.coordinator.running_command = running_command
            return self._dispatch_disconnect_provider(known, running_command)
        if isinstance(known, BeginDeviceCodeCommand):
            self.coordinator.running_command = running_command
            return self._dispatch_begin_device_code(known, running_command)
        if isinstance(
            known,
            (
                SteerCommand,
                FollowUpCommand,
                GetQueueStateCommand,
                SetQueueModeCommand,
                PopQueueCommand,
                ClearQueueCommand,
            ),
        ):
            self.coordinator.running_command = running_command
            return await self._dispatch_queue(known, running_command)
        if isinstance(known, BackgroundToolCallCommand):
            self.coordinator.running_command = running_command
            handle_background_tool_call(known, agent=self.agent, write_event=self.write_event)
            return _RpcDispatchResult(running_command=running_command)
        if isinstance(known, CancelProcessCommand):
            self.coordinator.running_command = running_command
            start_cancel_process_command(
                known,
                supervisor=self.runtime.process_supervisor,
                task_group=self.task_group,
                write_event=self.write_event,
            )
            return _RpcDispatchResult(running_command=running_command)
        if isinstance(known, GetProcessesCommand):
            self.coordinator.running_command = running_command
            handle_get_processes(
                known, supervisor=self.runtime.process_supervisor, write_event=self.write_event
            )
            return _RpcDispatchResult(running_command=running_command)
        if isinstance(known, GetProcessOutputCommand):
            self.coordinator.running_command = running_command
            handle_get_process_output(
                known, supervisor=self.runtime.process_supervisor, write_event=self.write_event
            )
            return _RpcDispatchResult(running_command=running_command)
        if isinstance(known, (CancelCommand, ApprovalCommand, TrustCommand, ShutdownCommand)):
            self.coordinator.running_command = running_command
            return self._dispatch_control(known, running_command)
        if isinstance(known, (GetTrustCommand, SetTrustCommand, ForgetTrustCommand)):
            self.coordinator.running_command = running_command
            return await self._dispatch_project_trust(known, running_command)
        if isinstance(known, (PromptCommand, ProcessWakeCommand)):
            self.coordinator.running_command = running_command
            return self._dispatch_prompt(known)
        if isinstance(known, InitCommand):
            self.coordinator.running_command = running_command
            return self._dispatch_init(known)
        if isinstance(known, CompactCommand):
            self.coordinator.running_command = running_command
            return self._dispatch_compact(known)
        if isinstance(known, GetSessionStatsCommand):
            self.coordinator.running_command = running_command
            return self._dispatch_session_stats(known)
        if isinstance(known, ChangeDirectoryCommand):
            self.coordinator.running_command = running_command
            return await self._dispatch_change_directory(known, running_command)
        if isinstance(known, RunShellCommand):
            self.coordinator.running_command = running_command
            return self._dispatch_run_shell(known, running_command)
        if isinstance(known, CheckUpdateCommand):
            from .handlers.update import start_rpc_check_update_command

            return _RpcDispatchResult(
                running_command=start_rpc_check_update_command(
                    known,
                    session_state=self.session_state,
                    task_group=self.task_group,
                    send=self.send,
                    write_event=self.write_event,
                    running_command_factory=self.running_command_factory,
                    command_completed_factory=self.command_completed_factory,
                )
            )
        if isinstance(known, InstallUpdateCommand):
            from .handlers.update import start_rpc_install_update_command

            self.coordinator.running_command = running_command
            return _RpcDispatchResult(
                running_command=start_rpc_install_update_command(
                    known,
                    running_command=running_command,
                    session_state=self.session_state,
                    task_group=self.task_group,
                    send=self.send,
                    write_event=self.write_event,
                    mcp_connecting=self.runtime.mcp_connecting,
                    running_command_factory=self.running_command_factory,
                    command_completed_factory=self.command_completed_factory,
                )
                or running_command
            )
        if isinstance(known, GetSettingsCommand):
            self.coordinator.running_command = running_command
            await handle_rpc_get_settings_command(
                known,
                agent=self.agent,
                runtime=self.runtime,
                sessions=self.sessions,
                configure_overrides=self.configure_overrides,
                write_event=self.write_event,
                project_configuration=self.project_configuration,
                settings_reloader=self.settings_reloader,
            )
            return _RpcDispatchResult(running_command=running_command)
        if isinstance(known, UpdateSettingsCommand):
            self.coordinator.running_command = running_command
            await handle_rpc_update_settings_command(
                known,
                running_command=running_command,
                agent=self.agent,
                runtime=self.runtime,
                sessions=self.sessions,
                configure_overrides=self.configure_overrides,
                write_event=self.write_event,
                project_configuration=self.project_configuration,
                settings_reloader=self.settings_reloader,
            )
            return _RpcDispatchResult(running_command=running_command)
        if known is not None:
            assert_never(known)
        self.coordinator.running_command = running_command
        self.reject_parsed(command, f"Unknown RPC command: {command.command_type}")
        return _RpcDispatchResult(running_command=running_command)

    def reject_parsed(self, command: ParsedRpcCommand, message: str) -> None:
        id_error = command.command_id_error
        lifecycle = RpcCommandLifecycle.start(
            command_id=command.command_id if id_error is None else None,
            command_type=command.command_type,
            write_event=self.write_event,
        )
        lifecycle.fail(id_error or message)

    def _dispatch_prompt(self, command: PromptCommand | ProcessWakeCommand) -> _RpcDispatchResult:
        new_running_command, new_session = start_rpc_prompt_command(
            command,
            auto_session_title=(
                self.project_configuration is not None
                and self.project_configuration.active_config.auto_session_title
            ),
            agent=self.agent,
            sessions=self.sessions,
            session_state=self.session_state,
            task_group=self.task_group,
            send=self.send,
            trust_gate=self.trust_gate,
            write_event=self.write_event,
            render_events=self.render_events,
            running_command_factory=self.running_command_factory,
            command_completed_factory=self.command_completed_factory,
            after_run=self._after_run(),
            tools_ready=self._tools_ready(),
        )
        return _RpcDispatchResult(
            running_command=new_running_command,
            selected_session=new_session,
        )

    def _dispatch_init(self, command: InitCommand) -> _RpcDispatchResult:
        new_running_command, new_session = start_rpc_init_command(
            command,
            agent=self.agent,
            sessions=self.sessions,
            session_state=self.session_state,
            task_group=self.task_group,
            send=self.send,
            trust_gate=self.trust_gate,
            write_event=self.write_event,
            render_events=self.render_events,
            running_command_factory=self.running_command_factory,
            command_completed_factory=self.command_completed_factory,
            tools_ready=self._tools_ready(),
        )
        return _RpcDispatchResult(
            running_command=new_running_command,
            selected_session=new_session,
        )

    def _after_run(self) -> Callable[[], Awaitable[str | None]] | None:
        """Work for the end of a run that may have confirmed MCP proposals."""

        return self.mcp_servers.restart_after_run if self.mcp_servers is not None else None

    def _tools_ready(self) -> Callable[[], Awaitable[None]] | None:
        """The wait an agent run makes for MCP servers still connecting after startup."""

        return self.mcp_servers.wait_for_startup if self.mcp_servers is not None else None

    def _dispatch_compact(self, command: CompactCommand) -> _RpcDispatchResult:
        return _RpcDispatchResult(
            running_command=start_rpc_compact_command(
                command,
                agent=self.agent,
                session_state=self.session_state,
                task_group=self.task_group,
                send=self.send,
                trust_gate=self.trust_gate,
                write_event=self.write_event,
                render_events=self.render_events,
                running_command_factory=self.running_command_factory,
                command_completed_factory=self.command_completed_factory,
                tools_ready=self._tools_ready(),
            )
        )

    def _dispatch_session_stats(self, command: GetSessionStatsCommand) -> _RpcDispatchResult:
        return _RpcDispatchResult(
            running_command=start_rpc_session_stats_command(
                command,
                agent=self.agent,
                session_state=self.session_state,
                task_group=self.task_group,
                send=self.send,
                write_event=self.write_event,
                running_command_factory=self.running_command_factory,
                command_completed_factory=self.command_completed_factory,
            )
        )

    def _dispatch_messages(
        self,
        command: GetMessagesCommand,
        *,
        provided_fields: frozenset[str],
    ) -> _RpcDispatchResult:
        return _RpcDispatchResult(
            running_command=start_rpc_messages_command(
                command,
                provided_fields=provided_fields,
                sessions=self.sessions,
                session_state=self.session_state,
                task_group=self.task_group,
                send=self.send,
                write_event=self.write_event,
                running_command_factory=self.running_command_factory,
                command_completed_factory=self.command_completed_factory,
                render_events=self.render_events,
                max_frame_bytes=self.outbound_frame_limit,
            )
        )

    def _dispatch_sessions(self, command: GetSessionsCommand) -> _RpcDispatchResult:
        return _RpcDispatchResult(
            running_command=start_rpc_sessions_command(
                command,
                sessions=self.sessions,
                session_state=self.session_state,
                task_group=self.task_group,
                send=self.send,
                write_event=self.write_event,
                running_command_factory=self.running_command_factory,
                command_completed_factory=self.command_completed_factory,
            )
        )

    def _dispatch_new_session(
        self,
        command: NewSessionCommand,
        running_command: _RpcRunningCommand | None,
    ) -> _RpcDispatchResult:
        reset_session = handle_rpc_new_session_command(
            command,
            running_command=running_command,
            write_event=self.write_event,
        )
        if reset_session:
            self.agent.reset_session_state()
        return _RpcDispatchResult(
            running_command=running_command,
            reset_session=reset_session,
        )

    def _dispatch_select_session(self, command: SelectSessionCommand) -> _RpcDispatchResult:
        return _RpcDispatchResult(
            running_command=start_rpc_select_session_command(
                command,
                sessions=self.sessions,
                session_state=self.session_state,
                task_group=self.task_group,
                send=self.send,
                write_event=self.write_event,
                running_command_factory=self.running_command_factory,
                command_completed_factory=self.command_completed_factory,
            )
        )

    def _dispatch_clone_session(self, command: CloneSessionCommand) -> _RpcDispatchResult:
        return _RpcDispatchResult(
            running_command=start_rpc_clone_session_command(
                command,
                sessions=self.sessions,
                session_state=self.session_state,
                task_group=self.task_group,
                send=self.send,
                write_event=self.write_event,
                running_command_factory=self.running_command_factory,
                command_completed_factory=self.command_completed_factory,
            )
        )

    def _dispatch_fork_session(self, command: ForkSessionCommand) -> _RpcDispatchResult:
        return _RpcDispatchResult(
            running_command=start_rpc_fork_session_command(
                command,
                sessions=self.sessions,
                session_state=self.session_state,
                task_group=self.task_group,
                send=self.send,
                write_event=self.write_event,
                running_command_factory=self.running_command_factory,
                command_completed_factory=self.command_completed_factory,
            )
        )

    def _dispatch_session_tree(
        self,
        command: GetSessionTreeCommand,
    ) -> _RpcDispatchResult:
        return _RpcDispatchResult(
            running_command=start_rpc_session_tree_command(
                command,
                session_state=self.session_state,
                task_group=self.task_group,
                send=self.send,
                write_event=self.write_event,
                running_command_factory=self.running_command_factory,
                command_completed_factory=self.command_completed_factory,
            )
        )

    def _dispatch_navigate_session_tree(
        self,
        command: NavigateSessionTreeCommand,
    ) -> _RpcDispatchResult:
        return _RpcDispatchResult(
            running_command=start_rpc_navigate_session_tree_command(
                command,
                session_state=self.session_state,
                task_group=self.task_group,
                send=self.send,
                write_event=self.write_event,
                running_command_factory=self.running_command_factory,
                command_completed_factory=self.command_completed_factory,
            )
        )

    def _dispatch_unrevert_session_tree(
        self,
        command: UnrevertSessionTreeCommand,
    ) -> _RpcDispatchResult:
        return _RpcDispatchResult(
            running_command=start_rpc_unrevert_session_tree_command(
                command,
                session_state=self.session_state,
                task_group=self.task_group,
                send=self.send,
                write_event=self.write_event,
                running_command_factory=self.running_command_factory,
                command_completed_factory=self.command_completed_factory,
            )
        )

    def _dispatch_set_session_name(
        self,
        command: SetSessionNameCommand,
    ) -> _RpcDispatchResult:
        return _RpcDispatchResult(
            running_command=start_rpc_set_session_name_command(
                command,
                sessions=self.sessions,
                session_state=self.session_state,
                task_group=self.task_group,
                send=self.send,
                write_event=self.write_event,
                running_command_factory=self.running_command_factory,
                command_completed_factory=self.command_completed_factory,
            )
        )

    def _dispatch_delete_session(
        self,
        command: DeleteSessionCommand,
        running_command: _RpcRunningCommand | None,
    ) -> _RpcDispatchResult:
        return _RpcDispatchResult(
            running_command=start_rpc_delete_session_command(
                command,
                running_command=running_command,
                sessions=self.sessions,
                session_state=self.session_state,
                task_group=self.task_group,
                send=self.send,
                write_event=self.write_event,
                running_command_factory=self.running_command_factory,
                command_completed_factory=self.command_completed_factory,
            )
        )

    async def _dispatch_queue(
        self,
        command: _RpcQueueCommand,
        running_command: _RpcRunningCommand | None,
    ) -> _RpcDispatchResult:
        await handle_rpc_queue_command(
            command,
            agent=self.agent,
            session=self.session_state.session,
            write_event=self.write_event,
            max_frame_bytes=self.outbound_frame_limit,
        )
        return _RpcDispatchResult(running_command=running_command)

    def _dispatch_state(
        self,
        command: GetStateCommand,
        running_command: _RpcRunningCommand | None,
    ) -> _RpcDispatchResult:
        handle_rpc_state_command(
            command,
            agent=self.agent,
            session=self.session_state.session,
            session_name=self.session_state.name,
            running_command=running_command,
            pending_prompt_queue_commands=tuple(self.coordinator.pending_prompt_queue_commands),
            background_processes=background_processes(self.runtime.process_supervisor),
            write_event=self.write_event,
        )
        return _RpcDispatchResult(running_command=running_command)

    async def _dispatch_change_directory(
        self,
        command: ChangeDirectoryCommand,
        running_command: _RpcRunningCommand | None,
    ) -> _RpcDispatchResult:
        lifecycle = RpcCommandLifecycle.for_command(command, write_event=self.write_event)
        # The coordinator queues this command behind running work; this keeps a
        # move out of an operation that slipped past it.
        if running_command is not None:
            lifecycle.fail("Change directory after the current operation finishes")
            return _RpcDispatchResult(running_command=running_command)
        if self.change_directory is None:
            lifecycle.fail("This host cannot change the working directory")
            return _RpcDispatchResult(running_command=running_command)
        try:
            moved = await self.change_directory(command.path)
        except DirectoryChangeError as exc:
            lifecycle.fail(str(exc))
            return _RpcDispatchResult(running_command=running_command)
        except Exception as exc:
            # The command runs inline in the coordinator, so any failure (a save, a
            # project's configuration, its providers) must become this command's
            # error rather than stop the host. A failed move leaves the session
            # where it was.
            _logger.exception("change_directory to %r failed", command.path)
            lifecycle.fail(f"Could not change the working directory; it is unchanged: {exc}")
            return _RpcDispatchResult(running_command=running_command)
        if moved.change is not None:
            self.write_event(moved.change)
        for event in directory_move_events(
            self.agent, self.approval_policy, moved, command_id=lifecycle.command_id
        ):
            self.write_event(event)
        if moved.project_root is not None:
            await refresh_project_plugin_state(
                agent=self.agent,
                mcp_servers=self.mcp_servers,
                home_dir=self.plugins_home_dir,
                plugins_root=self.plugins_root,
                write_event=self.write_event,
            )
        self.write_event(await rpc_workspace_report(self.agent.tool_context.cwd))
        lifecycle.finish()
        return _RpcDispatchResult(running_command=running_command)

    def _dispatch_permissions(
        self,
        command: GetPermissionsCommand | SetPermissionsCommand | RevokeCommandRuleCommand,
        running_command: _RpcRunningCommand | None,
    ) -> _RpcDispatchResult:
        lifecycle = RpcCommandLifecycle.for_command(command, write_event=self.write_event)
        if isinstance(command, SetPermissionsCommand):
            if running_command is not None:
                lifecycle.fail("Change permissions after the current operation finishes")
                return _RpcDispatchResult(running_command=running_command)
            try:
                self.approval_policy.set_permissions(command.mode)
            except OSError:
                lifecycle.fail("Could not save project permissions; the current mode is unchanged")
                return _RpcDispatchResult(running_command=running_command)
        elif isinstance(command, RevokeCommandRuleCommand):
            if running_command is not None:
                lifecycle.fail("Change permissions after the current operation finishes")
                return _RpcDispatchResult(running_command=running_command)
            try:
                self.approval_policy.revoke_command_allow_rule(command.prefix)
            except OSError:
                lifecycle.fail("Could not update project permissions; saved rules are unchanged")
                return _RpcDispatchResult(running_command=running_command)
        self.write_event(
            RpcPermissionsReported(
                command_id=lifecycle.command_id,
                permissions=self.approval_policy.permissions_snapshot(),
            )
        )
        lifecycle.finish()
        return _RpcDispatchResult(running_command=running_command)

    def _dispatch_codemode(
        self,
        command: GetCodemodeCommand | SetCodemodeCommand,
        running_command: _RpcRunningCommand | None,
    ) -> _RpcDispatchResult:
        if isinstance(command, SetCodemodeCommand) and running_command is not None:
            # Inspection answers during a run; a change waits behind it, like configure.
            RpcCommandLifecycle.for_command(command, write_event=self.write_event).fail(
                "Change codemode after the current operation finishes"
            )
            return _RpcDispatchResult(running_command=running_command)
        handle_rpc_codemode_command(
            command,
            agent=self.agent,
            write_event=self.write_event,
            configure_overrides=self.configure_overrides,
        )
        return _RpcDispatchResult(running_command=running_command)

    def _dispatch_subagents(
        self,
        command: GetSubagentsCommand | SetSubagentsCommand | SetSubagentModelCommand,
        running_command: _RpcRunningCommand | None,
    ) -> _RpcDispatchResult:
        if not isinstance(command, GetSubagentsCommand) and running_command is not None:
            # Inspection answers during a run; a change waits behind it, like configure.
            RpcCommandLifecycle.for_command(command, write_event=self.write_event).fail(
                "Change subagents after the current operation finishes"
            )
            return _RpcDispatchResult(running_command=running_command)
        handle_rpc_subagents_command(
            command,
            agent=self.agent,
            write_event=self.write_event,
            configure_overrides=self.configure_overrides,
        )
        return _RpcDispatchResult(running_command=running_command)

    def _dispatch_commands(
        self,
        command: GetCommandsCommand,
        running_command: _RpcRunningCommand | None,
    ) -> _RpcDispatchResult:
        handle_rpc_commands_command(
            command,
            runtime=self.runtime,
            write_event=self.write_event,
        )
        return _RpcDispatchResult(running_command=running_command)

    def _dispatch_model_catalog(
        self,
        command: GetModelCatalogCommand,
        running_command: _RpcRunningCommand | None,
    ) -> _RpcDispatchResult:
        handle_rpc_model_catalog_command(
            command,
            agent=self.agent,
            runtime=self.runtime,
            write_event=self.write_event,
        )
        return _RpcDispatchResult(running_command=running_command)

    def _dispatch_connection_catalog(
        self,
        command: GetConnectionCatalogCommand,
        running_command: _RpcRunningCommand | None,
    ) -> _RpcDispatchResult:
        handle_rpc_connection_catalog_command(
            command,
            runtime=self.runtime,
            write_event=self.write_event,
        )
        return _RpcDispatchResult(running_command=running_command)

    def _dispatch_store_api_key(
        self,
        command: StoreApiKeyCommand,
        running_command: _RpcRunningCommand | None,
    ) -> _RpcDispatchResult:
        from .handlers.connections import handle_rpc_store_api_key_command

        handle_rpc_store_api_key_command(
            command,
            running_command=running_command,
            runtime=self.runtime,
            write_event=self.write_event,
        )
        return _RpcDispatchResult(running_command=running_command)

    def _dispatch_disconnect_provider(
        self,
        command: DisconnectProviderCommand,
        running_command: _RpcRunningCommand | None,
    ) -> _RpcDispatchResult:
        from .handlers.connections import handle_rpc_disconnect_provider_command

        handle_rpc_disconnect_provider_command(
            command,
            running_command=running_command,
            runtime=self.runtime,
            write_event=self.write_event,
        )
        return _RpcDispatchResult(running_command=running_command)

    def _dispatch_mcp_servers(
        self,
        command: McpServerCommand,
        running_command: _RpcRunningCommand | None,
    ) -> _RpcDispatchResult:
        if self.mcp_servers is None:
            RpcCommandLifecycle.for_command(command, write_event=self.write_event).fail(
                "MCP server changes are unavailable"
            )
            return _RpcDispatchResult(running_command=running_command)
        return _RpcDispatchResult(
            running_command=self.mcp_servers.start(
                command,
                running_command=running_command,
                session_state=self.session_state,
                task_group=self.task_group,
                send=self.send,
                write_event=self.write_event,
                running_command_factory=self.running_command_factory,
                command_completed_factory=self.command_completed_factory,
            )
        )

    def _dispatch_begin_device_code(
        self,
        command: BeginDeviceCodeCommand,
        running_command: _RpcRunningCommand | None,
    ) -> _RpcDispatchResult:
        from .handlers.connections import start_rpc_device_code_command

        return _RpcDispatchResult(
            running_command=start_rpc_device_code_command(
                command,
                running_command=running_command,
                runtime=self.runtime,
                session_state=self.session_state,
                task_group=self.task_group,
                send=self.send,
                write_event=self.write_event,
                running_command_factory=self.running_command_factory,
                command_completed_factory=self.command_completed_factory,
            )
            or running_command
        )

    def _dispatch_skills(
        self,
        command: GetSkillsCommand,
        running_command: _RpcRunningCommand | None,
    ) -> _RpcDispatchResult:
        handle_rpc_skills_command(
            command,
            agent=self.agent,
            write_event=self.write_event,
        )
        return _RpcDispatchResult(running_command=running_command)

    def _dispatch_mcp_status(
        self,
        command: GetMcpStatusCommand,
        running_command: _RpcRunningCommand | None,
    ) -> _RpcDispatchResult:
        handle_rpc_mcp_status_command(
            command,
            runtime=self.runtime,
            write_event=self.write_event,
        )
        return _RpcDispatchResult(running_command=running_command)

    async def _dispatch_reload(
        self,
        command: ReloadCommand,
        running_command: _RpcRunningCommand | None,
    ) -> _RpcDispatchResult:
        lifecycle = RpcCommandLifecycle.for_command(command, write_event=self.write_event)
        if running_command is not None or self.agent.busy or self.runtime.mcp_connecting:
            lifecycle.fail("Settings reload is idle-only; wait for active work to finish")
        elif self.settings_reloader is None:
            lifecycle.fail("File-based settings reload is unavailable for this host")
        else:
            try:
                report = await self.settings_reloader.reload(
                    agent=self.agent,
                    runtime=self.runtime,
                    command_id=lifecycle.command_id,
                )
            except SettingsDocumentError as exc:
                lifecycle.fail(str(exc))
            except Exception:
                # Config values can hold secrets: never stringify arbitrary validator
                # or provider errors. All preparation failed before the commit.
                lifecycle.fail(
                    "Settings reload failed; check settings. Current configuration kept."
                )
            else:
                self.write_event(report)
                lifecycle.finish()
        return _RpcDispatchResult(running_command=running_command)

    def _dispatch_configure(
        self,
        command: ConfigureCommand,
        *,
        provided_fields: frozenset[str],
        running_command: _RpcRunningCommand | None,
    ) -> _RpcDispatchResult:
        lifecycle = RpcCommandLifecycle.for_command(command, write_event=self.write_event)
        if running_command is not None:
            lifecycle.fail("Cannot configure while another RPC operation is active")
            return _RpcDispatchResult(running_command=running_command)
        handle_rpc_configure_command(
            command,
            command_id=lifecycle.command_id,
            provided_fields=provided_fields,
            agent=self.agent,
            runtime=self.runtime,
            configure_overrides=self.configure_overrides,
            write_event=self.write_event,
        )
        return _RpcDispatchResult(running_command=running_command)

    def _dispatch_run_shell(
        self,
        command: RunShellCommand,
        running_command: _RpcRunningCommand | None,
    ) -> _RpcDispatchResult:
        if running_command is not None:
            RpcCommandLifecycle.for_command(command, write_event=self.write_event).fail(
                "Cannot run a shell command while another RPC operation is active"
            )
            return _RpcDispatchResult(running_command=running_command)
        return _RpcDispatchResult(
            running_command=start_rpc_shell_command(
                command,
                agent=self.agent,
                runtime=self.runtime,
                session_state=self.session_state,
                task_group=self.task_group,
                send=self.send,
                write_event=self.write_event,
                running_command_factory=self.running_command_factory,
                command_completed_factory=self.command_completed_factory,
            )
        )

    def _dispatch_control(
        self,
        command: _RpcControlCommand,
        running_command: _RpcRunningCommand | None,
    ) -> _RpcDispatchResult:
        should_shutdown = handle_rpc_control_command(
            command,
            running_command=running_command,
            approval_policy=self.approval_policy,
            trust_gate=self.trust_gate,
            coordinator=self.coordinator,
            write_event=self.write_event,
            defer_until_after_flush=self.defer_until_after_flush,
        )
        return _RpcDispatchResult(
            running_command=running_command,
            should_shutdown=should_shutdown,
        )

    async def _dispatch_project_trust(
        self,
        command: GetTrustCommand | SetTrustCommand | ForgetTrustCommand,
        running_command: _RpcRunningCommand | None,
    ) -> _RpcDispatchResult:
        if isinstance(command, GetTrustCommand):
            await handle_rpc_get_trust_command(
                command,
                agent=self.agent,
                trust_gate=self.project_trust_gate,
                write_event=self.write_event,
            )
        elif isinstance(command, SetTrustCommand):
            await handle_rpc_set_trust_command(
                command,
                running_command=running_command,
                agent=self.agent,
                trust_gate=self.project_trust_gate,
                apply_project_trust=self.apply_project_trust,
                record_trust_decision=self.record_trust_decision,
                write_event=self.write_event,
                mcp_servers=self.mcp_servers,
                plugins_home_dir=self.plugins_home_dir,
                plugins_root=self.plugins_root,
            )
        elif isinstance(command, ForgetTrustCommand):
            await handle_rpc_forget_trust_command(
                command,
                running_command=running_command,
                agent=self.agent,
                trust_gate=self.project_trust_gate,
                apply_project_trust=self.apply_project_trust,
                clear_trust_decision=self.clear_trust_decision,
                write_event=self.write_event,
                mcp_servers=self.mcp_servers,
                plugins_home_dir=self.plugins_home_dir,
                plugins_root=self.plugins_root,
            )
        else:
            assert_never(command)
        return _RpcDispatchResult(running_command=running_command)


__all__ = [
    "RpcCommandExecutor",
    "handle_rpc_new_session_command",
    "rpc_has_durable_completion",
    "rpc_session_entry_count",
    "rpc_session_run_start",
    "rpc_session_state",
    "run_rpc_compact_command",
    "run_rpc_prompt_command",
    "run_rpc_session_stats_command",
    "start_rpc_compact_command",
    "start_rpc_init_command",
    "start_rpc_prompt_command",
    "start_rpc_session_stats_command",
    "updated_rpc_history",
    "updated_rpc_session_state",
]
