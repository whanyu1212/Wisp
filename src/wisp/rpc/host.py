"""Transport-independent host for Wisp's long-lived command contract.

Both JSONL-RPC and in-process embeddings submit the same typed commands to this
host.  It owns command scheduling, durable-session selection, approvals, trust,
and configuration transitions; transports only adapt input and events.
"""

from __future__ import annotations

import logging
from collections.abc import AsyncGenerator, AsyncIterator, Awaitable, Callable, Mapping
from contextlib import aclosing
from dataclasses import dataclass
from functools import partial
from pathlib import Path
from typing import TYPE_CHECKING, TypeVar, cast
from uuid import uuid4

import anyio
from anyio.abc import TaskGroup
from anyio.streams.memory import MemoryObjectSendStream
from typing_extensions import TypeAliasType

from wisp.coding import (
    CodingSession,
    CodingSessionConfiguration,
    resolve_coding_session_configuration,
)
from wisp.coding.prompt import resolve_project_context_root
from wisp.config.runtime import WispConfig
from wisp.config.settings import resolve_settings
from wisp.events import (
    ErrorEvent,
    McpStatusUpdated,
    PermissionMode,
    PermissionState,
    ProjectConfigApplied,
    RpcGitDiffReported,
    RpcProjectFilesReported,
    SkillCatalogUpdated,
    TrustRequested,
    TrustResolved,
    TrustState,
    WispEvent,
)
from wisp.plugins.mcp import load_effective_mcp_servers
from wisp.plugins.models import PluginError
from wisp.rpc.commands import ApprovalScope, ParsedRpcCommand, ProcessWakeCommand
from wisp.rpc.configuration import RpcProjectConfiguration, _ConfigOverrides, _RpcConfigureOverrides
from wisp.rpc.coordinator import (
    _MAX_QUEUED_RPC_COMMANDS,
    RpcControlReceiver,
    RpcCoordinator,
    _RpcCommandCompleted,
    _RpcControlEvent,
    _RpcDispatchResult,
    _RpcInputClosed,
    _RpcProcessWake,
    _RpcRunningCommand,
    _RpcSessionState,
)
from wisp.rpc.execution import (
    RpcCommandExecutor,
    rpc_session_state,
)
from wisp.rpc.handlers.inspection import rpc_skill_catalog_snapshot, rpc_workspace_report
from wisp.rpc.handlers.mcp import RpcMcpServers, RpcToolSelection, rpc_mcp_status_snapshot
from wisp.rpc.handlers.plugins import refresh_project_plugin_state
from wisp.rpc.handlers.project_files import RpcProjectFiles
from wisp.rpc.handlers.reload import RpcSettingsReloader
from wisp.rpc.protocol import CAPABILITY_CLIENT_OPENS_URLS, CAPABILITY_TUI_SETTINGS
from wisp.rpc.session.process_exits import ProcessExitNotices
from wisp.rpc.working_directory import (
    DirectoryMove,
    RpcWorkingDirectory,
    directory_move_events,
)
from wisp.runtime.api import WispRuntime
from wisp.runtime.extensions import build_runtime
from wisp.sessions.images import IMAGE_DIRECTORY_NAME
from wisp.sessions.jsonl import JsonlSession, JsonlSessionStore
from wisp.skills.lifecycle import discover_skill_catalog
from wisp.tools.approval import ToolApprovalDecision, ToolApprovalPolicy, confirms_every_call
from wisp.tools.base import Tool, ToolSafety
from wisp.tools.mcp_servers import PROPOSE_MCP_SERVER, PROPOSE_MCP_SERVER_CHANGE
from wisp.tools.selection import select_session, select_tools, tool_approval_policy
from wisp.tools.shell.external_reads import resolve_auto_command_read_dir
from wisp.trust.permissions import (
    command_matches_allow_rule,
    ignored_broad_root_yolo,
    load_command_allow_rules,
    load_permission_mode,
    permits_inherited_mode,
    remove_command_allow_rule,
    save_command_allow_rule,
    save_permission_mode,
)
from wisp.trust.records import (
    forget_trust,
    ignored_broad_root_trust,
    is_trusted,
    record_trust,
    trust_override_from_env,
)
from wisp.trust.scope import BROAD_FOLDER_DESCRIPTION, is_broad_root

T = TypeVar("T")

_logger = logging.getLogger(__name__)

if TYPE_CHECKING:
    from wisp.providers.anthropic import AnthropicCacheTtl

RpcEventWriter = TypeAliasType("RpcEventWriter", Callable[[WispEvent], None])
RpcEventRenderer = TypeAliasType(
    "RpcEventRenderer", Callable[[AsyncIterator[WispEvent]], Awaitable[None]]
)
RuntimeBuilder = TypeAliasType("RuntimeBuilder", Callable[[WispConfig], Awaitable[WispRuntime]])


@dataclass(frozen=True, slots=True)
class InProcessOptions:
    """Explicit runtime policy for an in-process Wisp controller.

    Tools are not exposed by default.  ``all_tools`` or ``allowed_tools`` only
    control model visibility; mutating and command tools still require an
    approval response unless ``approve_unsafe_tools`` is explicitly selected.

    ``cwd`` controls built-in tool path resolution and command execution.
    ``project_context_root`` controls trust, project settings, skills, and
    instruction discovery. Once the project is trusted, it is also the boundary of
    the built-in file and search tools when it contains ``cwd`` and is not a broad
    folder such as the home folder; otherwise the boundary is ``cwd``. When only a
    project root is supplied, it also becomes the tool working directory.

    ``auto_command_read_dir`` grants eligible sandboxed commands read access to
    one external directory for the startup project and session.
    """

    all_tools: bool = False
    allow_read_tools: bool = False
    allowed_tools: tuple[str, ...] = ()
    resume: str | None = None
    continue_latest: bool = False
    approve_unsafe_tools: bool = False
    max_tool_iterations: int | None = None
    startup_trusted: bool = False
    project_context_root: Path | None = None
    cwd: Path | None = None
    auto_command_read_dir: Path | None = None
    negotiated_capabilities: tuple[str, ...] = ()

    def __post_init__(self) -> None:
        if self.resume is not None and self.continue_latest:
            raise ValueError("resume and continue_latest cannot both be set")
        if self.max_tool_iterations is not None and self.max_tool_iterations < 0:
            raise ValueError("max_tool_iterations must be non-negative")


@dataclass
class _PendingApproval:
    call_id: str
    tool_name: str
    tool_safety: ToolSafety
    event: anyio.Event
    approved: bool | None = None
    reason: str | None = None
    resolved: bool = False
    # Set for tools that confirm every call: only a one-time confirmation applies,
    # and its arguments are what the confirmation handler acts on.
    confirm_only: bool = False
    arguments: Mapping[str, object] | None = None
    # Saveable command prefix and raw command captured when preparing a bash approval.
    command_prefix: str | None = None
    command: str | None = None


ConfirmationHandler = TypeAliasType(
    "ConfirmationHandler", Callable[[str, Mapping[str, object]], str | None]
)


def _broad_root_notices(project: Path) -> tuple[str, ...]:
    """Explain at startup that YOLO and trust are not kept for ``project``.

    Args:
        project (Path): The session's project folder.

    Returns:
        tuple[str, ...]: Notices to show, empty for an ordinary project folder.
    """

    if not is_broad_root(project):
        return ()
    notices = [
        f"Working in {project}, {BROAD_FOLDER_DESCRIPTION}: YOLO and trust are not saved "
        "for it and last for this session only. Start Wisp in a project folder to keep them."
    ]
    if ignored_broad_root_yolo(project):
        notices.append(
            f"YOLO saved for {project} by an earlier Wisp no longer applies. Choose Ask in "
            "/permissions to remove that setting."
        )
    if ignored_broad_root_trust(project):
        notices.append(
            f"A trust decision saved for {project} by an earlier Wisp no longer applies. "
            f"Run `wisp trust forget {project}` to remove it."
        )
    return tuple(notices)


def _restore_failure(agent: CodingSession, error: Exception) -> str:
    return f"Working in {agent.tool_context.cwd}: could not enter the session's folder: {error}"


class RpcToolApprovalPolicy(ToolApprovalPolicy):
    """Approval policy resolved by typed ``approval`` commands."""

    def __init__(
        self,
        fallback: ToolApprovalPolicy,
        *,
        project_path: Path | None = None,
        trusted_auto_commands: bool = False,
    ) -> None:
        super().__init__(
            approved_tools=fallback.approved_tools,
            approved_safety=fallback.approved_safety,
            mode=fallback.mode,
        )
        self._pending: dict[str, _PendingApproval] = {}
        self._confirmations: dict[str, ConfirmationHandler] = {}
        self._input_closed_reason: str | None = None
        # Startup grants (such as --yes), kept apart from any project's saved mode so
        # a move into another project starts from them again.
        self._fallback = fallback
        self.set_project(project_path, trusted_auto_commands=trusted_auto_commands)

    def _drop_startup_grants(self) -> None:
        # An explicit choice replaces the startup grants for the rest of the run, so
        # a later move into another project does not bring back an earlier --yes.
        self._fallback = ToolApprovalPolicy()

    def set_project(
        self, project_path: Path | None, *, trusted_auto_commands: bool = False
    ) -> None:
        """Use ``project_path``'s saved permission mode from now on.

        Called at startup and when the session moves into another project: the
        startup grants and that project's saved mode become the baseline, and
        temporary grants from the previous project are cleared.

        Args:
            project_path (Path | None): The project whose mode to load, if any.
            trusted_auto_commands (bool): Whether active trust and user settings allow inheritance.
        """

        self.generation += 1
        self.auto_command_read_dir = None
        self._project_path = project_path
        # YOLO is never saved for the home folder or a folder above it, so there it
        # is granted for this session only (see ``wisp.trust.scope``).
        self.session_only_yolo = project_path is not None and is_broad_root(project_path)
        self._saved_mode = load_permission_mode(project_path) if project_path is not None else None
        self.command_allow_rules = (
            load_command_allow_rules(project_path) if project_path is not None else ()
        )
        self.approved_tools = self._fallback.approved_tools
        self.approved_safety = self._fallback.approved_safety
        self.mode = self._saved_mode or self._fallback.mode
        if (
            trusted_auto_commands
            and project_path is not None
            and self._saved_mode is None
            and self.mode == "ask"
            and permits_inherited_mode(project_path)
            and is_trusted(project_path) is True
        ):
            self.mode = "auto_commands"
        if self._saved_mode == "yolo":
            self.approved_safety = self.approved_safety | {"mutating", "command"}
        self._baseline_approved_tools = self.approved_tools
        self._baseline_approved_safety = self.approved_safety
        self._baseline_mode = self.mode

    def revoke_trusted_default(self) -> None:
        """Drop inherited access immediately when the active project loses trust."""

        if self._saved_mode is None and self._baseline_mode == "auto_commands":
            self._baseline_mode = "ask"
            self.reset_session_grants()

    def register_confirmation(self, tool_name: str, handler: ConfirmationHandler) -> None:
        """Apply a confirm-every-call tool's effect when the user confirms it.

        The handler receives the tool name and the exact arguments the user was
        shown, and returns an error to deny the call with, or None. A confirmed
        call of such a tool without a handler is denied, so a tool can never
        report an effect that nothing applied.

        Args:
            tool_name (str): Tool whose confirmation the handler applies.
            handler (ConfirmationHandler): Applies the change; returns an error or None.
        """

        self._confirmations[tool_name] = handler

    def reset_session_grants(self) -> None:
        """Expire temporary grants while retaining the selected project/startup mode."""

        self.auto_command_read_dir = None
        self.approved_tools = self._baseline_approved_tools
        self.approved_safety = self._baseline_approved_safety
        self.mode = self._baseline_mode
        self.generation += 1

    def revoke_session_tool_grants(self, prefix: str) -> None:
        """Expire per-tool session grants for tools whose names start with ``prefix``.

        Startup grants and the permission mode are kept.

        Args:
            prefix (str): Tool-name prefix, such as ``"mcp__"`` for MCP tools.
        """

        self.approved_tools = frozenset(
            name
            for name in self.approved_tools
            if not name.startswith(prefix) or name in self._baseline_approved_tools
        )

    def permissions_snapshot(self) -> PermissionState:
        """Return effective permissions without reading the preference store."""

        return PermissionState(
            mode="yolo" if {"mutating", "command"} <= self.approved_safety else self.mode,
            saved_mode=self._saved_mode,
            project_path=self._project_path,
            session_only_yolo=self.session_only_yolo,
            command_allow_rules=self.command_allow_rules,
        )

    def revoke_command_allow_rule(self, prefix: str) -> None:
        """Remove one saved command-prefix allow rule for the active project."""

        if self._project_path is None:
            raise OSError("No project is available for updating permissions")
        self.command_allow_rules = remove_command_allow_rule(self._project_path, prefix)
        self.generation += 1

    def set_permissions(self, mode: PermissionMode) -> None:
        """Save the new default before applying it and clearing temporary grants.

        In the home folder or a folder above it, Auto and YOLO are not saved:
        they last for this session only, and the saved mode is unchanged.
        Saving Ask there still replaces a YOLO record an earlier release saved.

        Args:
            mode (PermissionMode): Explicit user choice, overriding startup defaults
                (including an earlier --yes) for the remainder of this run.

        Raises:
            OSError: Saving fails; current approvals remain unchanged.
        """

        session_only = mode in ("auto", "auto_commands", "yolo") and self.session_only_yolo
        if not session_only:
            if self._project_path is None:
                raise OSError("No project is available for saving permissions")
            save_permission_mode(self._project_path, mode)
            self._saved_mode = mode
        self.generation += 1
        self._drop_startup_grants()
        # The launch grant can wait for the first switch into Auto commands.
        if self.mode == "auto_commands" and mode != "auto_commands":
            self.auto_command_read_dir = None
        self.mode = mode
        self.approved_tools = frozenset()
        self.approved_safety = (
            frozenset({"read", "mutating", "command"}) if mode == "yolo" else frozenset()
        )
        self._baseline_approved_tools = self.approved_tools
        self._baseline_approved_safety = frozenset() if session_only else self.approved_safety
        self._baseline_mode = self._saved_mode or "ask"

    def prepare_approval(
        self,
        tool: Tool,
        *,
        call_id: str,
        arguments: Mapping[str, object],
    ) -> None:
        if self.approves(tool):
            return
        confirm_only = confirms_every_call(tool)
        raw_command = arguments.get("command") if tool.name == "bash" else None
        pending = _PendingApproval(
            call_id=call_id,
            tool_name=tool.name,
            tool_safety=tool.safety,
            event=anyio.Event(),
            confirm_only=confirm_only,
            arguments=dict(arguments) if confirm_only else None,
            command_prefix=self.suggested_command_prefix(tool, arguments),
            command=raw_command if isinstance(raw_command, str) else None,
        )
        self._pending[call_id] = pending
        if self._input_closed_reason is not None:
            self._resolve_pending(pending, approved=False, reason=self._input_closed_reason)

    async def await_approval(
        self,
        tool: Tool,
        *,
        call_id: str,
        arguments: Mapping[str, object],
    ) -> ToolApprovalDecision:
        del arguments
        pending = self._pending.get(call_id)
        if pending is None:
            approved = self.approves(tool)
            return ToolApprovalDecision(
                approved=approved, reason=None if approved else self.block_reason(tool)
            )
        try:
            await pending.event.wait()
            approved = pending.approved is True
            if approved and pending.confirm_only:
                # Applied here, in the run's task and off the event loop: the
                # handler takes a file lock and writes settings.
                error = await anyio.to_thread.run_sync(self._apply_confirmation, pending)
                if error is not None:
                    return ToolApprovalDecision(approved=False, reason=error)
            reason = None if approved else pending.reason or "Tool execution was denied"
            return ToolApprovalDecision(approved=approved, reason=reason)
        finally:
            self._pending.pop(call_id, None)

    def has_pending_approval(self, *, call_id: str) -> bool:
        pending = self._pending.get(call_id)
        return pending is not None and not pending.resolved

    def cancel_approval(self, *, call_id: str, reason: str) -> bool:
        resolved = self.resolve_approval(call_id=call_id, approved=False, reason=reason)
        # Cancellation may arrive while the request is being published, before
        # await_approval owns cleanup. An active waiter retains its local record.
        self._pending.pop(call_id, None)
        return resolved

    def resolve_approval(
        self,
        *,
        call_id: str,
        approved: bool,
        reason: str | None = None,
        scope: ApprovalScope = "once",
    ) -> bool:
        pending = self._pending.get(call_id)
        if pending is None or pending.resolved:
            return False
        if pending.confirm_only:
            # A grant never covers these tools; any approval is a one-time
            # confirmation, which `await_approval` applies before the call may
            # proceed.
            self._resolve_pending(pending, approved=approved, reason=reason)
            return True
        saved_prefix: str | None = None
        if approved and scope == "all_project":
            try:
                self.set_permissions("yolo")
            except OSError:
                self._resolve_pending(
                    pending,
                    approved=False,
                    reason="Could not save project permissions. Retry or choose Allow once.",
                )
                return True
        elif approved and scope == "command_prefix_project":
            if (
                pending.command_prefix is None
                or self._project_path is None
                or self.session_only_yolo
            ):
                self._resolve_pending(
                    pending,
                    approved=False,
                    reason=(
                        "This command cannot be saved as a project allow rule. Choose Allow once."
                    ),
                )
                return True
            try:
                self.command_allow_rules = save_command_allow_rule(
                    self._project_path, pending.command_prefix
                )
                self.generation += 1
                saved_prefix = pending.command_prefix
            except (OSError, ValueError):
                self._resolve_pending(
                    pending,
                    approved=False,
                    reason="Could not save command allow rule. Retry or choose Allow once.",
                )
                return True
        elif approved and scope == "tool_session":
            self.approved_tools = self.approved_tools | {pending.tool_name}
        elif approved and scope == "all_session":
            self.approved_safety = self.approved_safety | {"mutating", "command"}
        self._resolve_pending(pending, approved=approved, reason=reason)
        if approved and scope != "once":
            # A scoped grant also releases matching calls that are already waiting.
            # Explicit denials remain final, regardless of later mode changes.
            for other in self._pending.values():
                if (
                    not other.resolved
                    and not other.confirm_only
                    and (
                        other.tool_name in self.approved_tools
                        or other.tool_safety in self.approved_safety
                        or (
                            saved_prefix is not None
                            and other.tool_name == "bash"
                            and other.command is not None
                            and command_matches_allow_rule(other.command, saved_prefix)
                        )
                    )
                ):
                    self._resolve_pending(other, approved=True, reason=None)
        return True

    def _apply_confirmation(self, pending: _PendingApproval) -> str | None:
        handler = self._confirmations.get(pending.tool_name)
        if handler is None or pending.arguments is None:
            return f"This client cannot apply {pending.tool_name}"
        try:
            return handler(pending.tool_name, pending.arguments)
        except Exception as exc:  # noqa: BLE001 - deny instead of failing the host
            return f"{pending.tool_name} could not be applied: {type(exc).__name__}"

    def deny_pending_on_input_closed(self) -> None:
        reason = "RPC input closed before approval response"
        self._input_closed_reason = reason
        for pending in tuple(self._pending.values()):
            if not pending.resolved:
                self._resolve_pending(pending, approved=False, reason=reason)

    @staticmethod
    def _resolve_pending(
        pending: _PendingApproval,
        *,
        approved: bool,
        reason: str | None,
    ) -> None:
        pending.resolved = True
        pending.approved = approved
        pending.reason = None if approved else reason
        pending.event.set()


@dataclass
class _PendingTrust:
    request_id: str
    event: anyio.Event
    trusted: bool | None = None
    reason: str | None = None
    transient: bool = False
    resolved: bool = False


class RpcTrustGate:
    """Resolve project trust through typed events and commands."""

    def __init__(
        self,
        project_path: Path,
        *,
        write_event: RpcEventWriter,
        on_first_trusted: Callable[[], Awaitable[None]] | None = None,
        initially_trusted: bool = False,
        on_trust_removed: Callable[[], None] | None = None,
    ) -> None:
        self._project_path = project_path
        self._write_event = write_event
        self._on_first_trusted = on_first_trusted
        self._on_trust_removed = on_trust_removed
        self._pending: _PendingTrust | None = None
        self._decision: bool | None = True if initially_trusted else None
        self._resolved = initially_trusted
        self._input_closed = False

    @property
    def project_path(self) -> Path:
        """The project whose trust this gate decides."""

        return self._project_path

    @property
    def decision(self) -> bool | None:
        """This process's decision for the project, or None while undecided."""

        return self._decision if self._resolved else None

    def reset(self, project_path: Path, *, decision: bool | None) -> None:
        """Decide trust for ``project_path`` from now on, as at startup.

        Called when the session moves into another project. ``decision`` is the one
        known without asking: this process's earlier answer, an environment
        override, or a saved record. With none, the next prompt asks, and
        approving it applies the project's configuration through the
        first-trusted callback.

        Args:
            project_path (Path): The project the session moved into.
            decision (bool | None): Its known trust decision, or None if undecided.
        """

        self._project_path = project_path
        self._pending = None
        self._decision = decision
        self._resolved = decision is not None

    def env_override(self) -> bool | None:
        """Return any explicit ``WISP_TRUST`` environment override."""

        return trust_override_from_env()

    async def is_broad_project(self) -> bool:
        """Return whether the current project root is a broad folder such as HOME."""

        return await anyio.to_thread.run_sync(is_broad_root, self._project_path)

    async def persist_decision(self, trusted: bool) -> None:
        """Persist a trust decision for the current project root."""

        await anyio.to_thread.run_sync(partial(record_trust, self._project_path, trusted))
        if not trusted and self._on_trust_removed is not None:
            self._on_trust_removed()

    async def forget_decision(self) -> None:
        """Remove any saved trust record for the current project root."""

        await anyio.to_thread.run_sync(forget_trust, self._project_path)
        if self._on_trust_removed is not None:
            self._on_trust_removed()

    async def snapshot(self, *, effective_trusted: bool) -> TrustState:
        """Return effective and saved trust state for the current project root."""

        project_path = self._project_path

        def read_flags() -> tuple[bool | None, bool, bool]:
            return (
                is_trusted(project_path),
                ignored_broad_root_trust(project_path),
                is_broad_root(project_path),
            )

        saved, ignored_saved_trust, broad_root = await anyio.to_thread.run_sync(
            read_flags,
            abandon_on_cancel=True,
        )
        env_override = trust_override_from_env()
        gate_decision = self.decision
        effective_decision = (
            env_override
            if env_override is not None
            else gate_decision
            if gate_decision is not None
            else saved
        )
        return TrustState(
            project_path=project_path,
            trusted=effective_trusted,
            decision=effective_decision,
            saved=saved,
            env_override=env_override,
            broad_root=broad_root,
            ignored_saved_trust=ignored_saved_trust,
        )

    async def resolve(self) -> bool:
        """Return the project decision, asking the frontend once when needed."""

        if self._resolved:
            assert self._decision is not None
            return self._decision
        override = trust_override_from_env()
        if override is not None:
            return await self._finish(override)
        input_closed_before_store = self._input_closed
        stored = await anyio.to_thread.run_sync(
            is_trusted,
            self._project_path,
            abandon_on_cancel=True,
        )
        if stored is not None:
            return await self._finish(stored)
        if input_closed_before_store:
            return await self._finish(False)

        # A process-independent random identifier prevents an untrusted project
        # from predicting a pending decision token.
        pending = _PendingTrust(request_id=uuid4().hex, event=anyio.Event())
        self._pending = pending
        self._write_event(
            TrustRequested(request_id=pending.request_id, project_path=self._project_path)
        )
        if self._input_closed:
            self.deny_pending_on_input_closed()
        await pending.event.wait()
        trusted = pending.trusted is True
        if is_broad_root(self._project_path):
            # The home folder or a folder above it keeps no decision; this
            # session's answer is not saved, so the next session asks again.
            pass
        elif trusted:
            await anyio.to_thread.run_sync(
                record_trust,
                self._project_path,
                True,
                abandon_on_cancel=True,
            )
        elif not pending.transient:
            await anyio.to_thread.run_sync(
                record_trust,
                self._project_path,
                False,
                abandon_on_cancel=True,
            )
        self._pending = None
        self._write_event(
            TrustResolved(
                request_id=pending.request_id,
                project_path=self._project_path,
                trusted=trusted,
                reason=pending.reason,
            )
        )
        return await self._finish(trusted)

    def resolve_request(
        self,
        *,
        request_id: str,
        trusted: bool,
        reason: str | None = None,
        transient: bool = False,
        release: bool = True,
    ) -> bool:
        pending = self._pending
        if pending is None or pending.resolved or pending.request_id != request_id:
            return False
        pending.resolved = True
        pending.trusted = trusted
        pending.reason = reason
        pending.transient = transient
        if release:
            pending.event.set()
        return True

    def release_request(self, *, request_id: str) -> None:
        """Release an accepted response after its command lifecycle is published."""

        pending = self._pending
        if pending is not None and pending.resolved and pending.request_id == request_id:
            pending.event.set()

    def deny_pending_on_input_closed(self) -> None:
        self._input_closed = True
        pending = self._pending
        if pending is not None and not pending.resolved:
            pending.resolved = True
            pending.trusted = False
            pending.reason = "RPC input closed before trust response"
            pending.transient = True
            pending.event.set()

    async def _finish(self, trusted: bool) -> bool:
        if trusted and self._on_first_trusted is not None and not self._resolved:
            await self._on_first_trusted()
        self._decision = trusted
        self._resolved = True
        return trusted


class _StartGatedTaskGroup:
    """Delay command workers until their initial lifecycle events are published."""

    def __init__(self, task_group: TaskGroup, start_gate: anyio.Event) -> None:
        self._task_group = task_group
        self._start_gate = start_gate

    def start_soon(
        self,
        func: Callable[..., Awaitable[None]],
        *args: object,
    ) -> None:
        self._task_group.start_soon(self._run_when_released, func, args)

    async def _run_when_released(
        self,
        func: Callable[..., Awaitable[None]],
        args: tuple[object, ...],
    ) -> None:
        await self._start_gate.wait()
        await func(*args)


class RpcHost:
    """Run the shared command contract against one runtime and session store."""

    def __init__(
        self,
        *,
        runtime: WispRuntime,
        sessions: JsonlSessionStore,
        agent: CodingSession,
        approval_policy: RpcToolApprovalPolicy,
        trust_gate: RpcTrustGate,
        configure_overrides: _RpcConfigureOverrides,
        coordinator: RpcCoordinator,
        write_event: RpcEventWriter,
        render_events: RpcEventRenderer,
        outbound_frame_limit: int | None = None,
        tool_selection: RpcToolSelection | None = None,
        working_directory: RpcWorkingDirectory | None = None,
        process_exits: ProcessExitNotices | None = None,
        settings_reloader: RpcSettingsReloader | None = None,
        project_configuration: RpcProjectConfiguration | None = None,
        client_opens_urls: bool = False,
    ) -> None:
        self.settings_reloader = settings_reloader
        self.project_configuration = project_configuration
        self.working_directory = working_directory
        self._process_exits = process_exits
        self.runtime = runtime
        self.sessions = sessions
        self.agent = agent
        self.project_files = RpcProjectFiles(agent.tool_context)
        self.mcp_servers = (
            RpcMcpServers(
                runtime=runtime,
                agent=agent,
                tool_selection=tool_selection,
                revoke_session_tool_grants=approval_policy.revoke_session_tool_grants,
                client_opens_urls=client_opens_urls,
            )
            if tool_selection is not None
            else None
        )
        if self.mcp_servers is not None:
            for tool_name in (PROPOSE_MCP_SERVER, PROPOSE_MCP_SERVER_CHANGE):
                approval_policy.register_confirmation(tool_name, self.mcp_servers.confirm_proposal)
        self.approval_policy = approval_policy
        self.trust_gate = trust_gate
        self.configure_overrides = configure_overrides
        self.coordinator = coordinator
        self._write_event = write_event
        self._render_events = render_events
        self._outbound_frame_limit = outbound_frame_limit
        self._event_render_lock = anyio.Lock()
        self._event_task_group: TaskGroup | None = None
        self._pending_published_events = 0
        self._published_events_drained = anyio.Event()
        self._published_events_drained.set()

    @classmethod
    async def create(
        cls,
        config: WispConfig,
        runtime: WispRuntime,
        *,
        options: InProcessOptions,
        write_event: RpcEventWriter,
        render_events: RpcEventRenderer,
        wake_by_default: bool,
        config_overrides: _ConfigOverrides | None = None,
        runtime_builder: RuntimeBuilder | None = None,
        max_queued_commands: int | None = None,
        outbound_frame_limit: int | None = None,
        _on_session_selected: Callable[[Path, str], Awaitable[None]] | None = None,
    ) -> RpcHost:
        """Build a host without starting a transport or event loop.

        ``wake_by_default`` is the frontend's choice of whether a background process
        exit may start a run while the session is idle, used when
        ``config.wake_on_process_exit`` is unset.
        """

        sessions = JsonlSessionStore(config.session_dir)

        select_startup_session = partial(
            select_session, sessions, resume=options.resume, continue_latest=options.continue_latest
        )

        def load_startup_state(session: JsonlSession | None) -> tuple[_RpcSessionState, Path, Path]:
            session_state = rpc_session_state(session)
            cwd = (
                (options.cwd or options.project_context_root or Path.cwd())
                .expanduser()
                .resolve(strict=False)
            )
            project_context_root = (
                (options.project_context_root or resolve_project_context_root(cwd))
                .expanduser()
                .resolve(strict=False)
            )
            return session_state, project_context_root, cwd

        def select_and_load() -> tuple[_RpcSessionState, Path, Path]:
            return load_startup_state(select_startup_session())

        # Ordinary startup selects and replays in one worker call. A startup
        # observer receives the selected session's path and ID before replay.
        load = select_and_load
        if _on_session_selected is not None:
            session = await anyio.to_thread.run_sync(select_startup_session, abandon_on_cancel=True)
            if session is not None:
                await _on_session_selected(session.path, session.session_id)
            load = partial(load_startup_state, session)
        session_state, project_context_root, cwd = await anyio.to_thread.run_sync(
            load, abandon_on_cancel=True
        )
        approval_policy = RpcToolApprovalPolicy(
            tool_approval_policy(options.approve_unsafe_tools),
            project_path=project_context_root,
            trusted_auto_commands=config.allows_trusted_auto_commands(
                trusted=options.startup_trusted
            ),
        )
        configure_overrides = _RpcConfigureOverrides()
        selected_runtime_builder = runtime_builder or build_session_runtime
        project_configuration = RpcProjectConfiguration(
            startup_config=config,
            startup_trusted=options.startup_trusted,
            config_overrides=config_overrides,
            project_context_root=project_context_root,
            runtime_builder=selected_runtime_builder,
            configure_overrides=configure_overrides,
        )
        skill_catalog = await discover_skill_catalog(
            project_root=project_context_root,
            trusted=options.startup_trusted,
            protected_paths=config.protected_paths,
        )
        initial_configuration = resolve_coding_session_configuration(
            config,
            providers=runtime.providers,
            models=runtime.models,
            trusted=options.startup_trusted,
            cwd=cwd,
            project_root=project_context_root,
            skill_catalog=skill_catalog,
        )
        startup_read_dir: Path | None = None
        if options.auto_command_read_dir is not None:
            startup_read_dir = await anyio.to_thread.run_sync(
                resolve_auto_command_read_dir,
                options.auto_command_read_dir,
                initial_configuration.tool_context,
            )
        host: RpcHost | None = None

        def publish_event(event: WispEvent) -> None:
            if host is None:
                write_event(event)
            else:
                host._publish_event(event)

        # Background processes report their exits to frontends at once, and to the
        # model with its next prompt when it asked to hear of them.
        process_exits = ProcessExitNotices(runtime.process_supervisor, publish_event)
        runtime.process_supervisor.set_exit_listener(process_exits.record)
        agent = CodingSession.from_configuration(
            initial_configuration,
            sessions=sessions,
            events=runtime.events,
            tool_registry=select_tools(
                runtime.tools,
                all_tools=options.all_tools,
                allow_read_tools=options.allow_read_tools,
                allowed_tools=options.allowed_tools,
                ignored_unknown_prefixes=runtime.unavailable_tool_prefixes,
            ),
            tool_approval_policy=approval_policy,
            max_tool_iterations=options.max_tool_iterations,
            project_context_root=project_context_root,
            mcp_tool_exposure=config.mcp_tool_exposure,
            codemode=config.codemode,
            codemode_presentation=config.codemode_presentation,
            subagents=config.subagents,
            subagent_model=config.subagent_model,
            mcp_server_connected=runtime.mcp_server_connected,
            process_notices=process_exits,
        )

        async def rebuild_agent_for_trusted_project() -> None:
            assert host is not None
            event = None
            if host.project_configuration is None or not host.project_configuration.trusted:
                event = await host.apply_project_trust(True)
            if event is not None:
                publish_event(event)
            publish_event(SkillCatalogUpdated(catalog=rpc_skill_catalog_snapshot(agent)))
            await refresh_project_plugin_state(
                agent=agent,
                mcp_servers=host.mcp_servers,
                write_event=publish_event,
            )

        trust_gate = RpcTrustGate(
            project_context_root,
            write_event=publish_event,
            on_first_trusted=rebuild_agent_for_trusted_project,
            initially_trusted=options.startup_trusted,
            on_trust_removed=approval_policy.revoke_trusted_default,
        )
        working_directory = RpcWorkingDirectory(
            agent=agent,
            runtime=runtime,
            project_configuration=project_configuration,
            permissions=approval_policy,
            trust=trust_gate,
            project_notices=_broad_root_notices,
        )
        # A resumed session works from the folder it last recorded, in its project.
        # This runs before the host indexes project files, so nothing needs
        # refreshing yet.
        startup_move_events: tuple[WispEvent, ...] = ()
        startup_moved_project = False
        if session_state.session is not None:
            try:
                restored = await working_directory.restore(session_state.session)
                startup_move_events = directory_move_events(agent, approval_policy, restored)
                startup_moved_project = restored.project_root is not None
            except Exception as exc:
                # A session whose project cannot be entered still resumes, here.
                _logger.exception("Could not restore the resumed session's folder")
                startup_move_events = (ErrorEvent(message=_restore_failure(agent, exc)),)
                startup_read_dir = None
        # The launch option belongs to the launch project, even when a session
        # was resumed. Attach it only after the host knows the active project.
        if agent.project_context_root == project_context_root:
            approval_policy.auto_command_read_dir = startup_read_dir

        async def render_completion_events(events: tuple[WispEvent, ...]) -> None:
            assert host is not None
            await host._render_event_batch(events)

        async def end_session_scope() -> None:
            assert host is not None
            # Tool grants and background processes belong to the session that was left:
            # neither is inherited by another one.
            approval_policy.reset_session_grants()
            failed = await runtime.process_supervisor.cancel_all()
            # Frontends list and read only the new session's processes.
            runtime.process_supervisor.unlist_all()
            # After the cancel, so an exit that lands during it is dropped too.
            process_exits.clear()
            if failed:
                processes = "process" if len(failed) == 1 else "processes"
                process_ids = ", ".join(update.process_id for update in failed)
                publish_event(
                    ErrorEvent(
                        message=(
                            f"Could not stop {len(failed)} background {processes} from the "
                            f"previous session: {process_ids}. Wisp retries when the session "
                            "changes again and when it exits."
                        )
                    )
                )

        async def work_from_active_path(session: JsonlSession | None, command_id: str) -> None:
            assert host is not None
            plugin_transition_events: list[WispEvent] = []
            try:
                moved = await host._refresh_working_directory(
                    partial(
                        working_directory.restore,
                        session,
                        reserve_protected_paths=host.project_files.reserve_protected_paths,
                    )
                )
                move_events = directory_move_events(
                    agent, approval_policy, moved, command_id=command_id
                )
                if moved.project_root is not None:
                    await refresh_project_plugin_state(
                        agent=agent,
                        mcp_servers=host.mcp_servers,
                        write_event=plugin_transition_events.append,
                    )
            except Exception as exc:
                # This runs inside the coordinator's completion of the selection, so a
                # project that cannot be entered must not stop the host.
                _logger.exception("Could not restore the session's folder")
                move_events = (ErrorEvent(message=_restore_failure(agent, exc)),)
                plugin_transition_events.clear()
            # Rendered now, before the command's own completion events, so a client
            # knows the folder and project by the time the selection finishes.
            events: tuple[WispEvent, ...] = (
                *move_events,
                *plugin_transition_events,
                await rpc_workspace_report(
                    agent.tool_context.cwd,
                    session_images_dir=sessions.root / IMAGE_DIRECTORY_NAME,
                ),
            )
            await host._render_event_batch(events)

        wake_on_process_exit = (
            wake_by_default if config.wake_on_process_exit is None else config.wake_on_process_exit
        )

        def next_wake() -> ParsedRpcCommand | None:
            # Asked by the coordinator whenever nothing runs or waits.
            if not wake_on_process_exit or not process_exits.take_wake():
                return None
            return ParsedRpcCommand.from_known(ProcessWakeCommand(id=f"wake-{uuid4().hex}"))

        coordinator = RpcCoordinator(
            session_state,
            wake=next_wake,
            wake_due=lambda: wake_on_process_exit and process_exits.wake_due,
            session_changed=end_session_scope,
            session_activated=work_from_active_path,
            input_closed_handlers=(
                approval_policy.deny_pending_on_input_closed,
                trust_gate.deny_pending_on_input_closed,
            ),
            max_queued_commands=(
                _MAX_QUEUED_RPC_COMMANDS if max_queued_commands is None else max_queued_commands
            ),
            input_closed_type=_RpcInputClosed,
            command_completed_type=_RpcCommandCompleted,
            completion_event_writer=publish_event,
            completion_event_renderer=render_completion_events,
            queued_message_rejection=CodingSession.queued_message_rejection,
        )
        settings_reloader = None
        if config_overrides is not None:
            reload_settings = await anyio.to_thread.run_sync(
                partial(
                    resolve_settings,
                    project_dir=agent.project_context_root or project_context_root,
                    trust_project=agent.trusted,
                )
            )
            startup_keybindings = (
                reload_settings.tui_keybindings
                if CAPABILITY_TUI_SETTINGS in options.negotiated_capabilities
                else None
            )
            settings_reloader = RpcSettingsReloader(
                project_configuration,
                startup_keybindings,
                startup_tui_images=reload_settings.tui_images,
                startup_tui_keybindings=reload_settings.tui_keybindings,
                has_startup_tui_snapshot=True,
            )
        host = cls(
            settings_reloader=settings_reloader,
            project_configuration=project_configuration,
            runtime=runtime,
            sessions=sessions,
            agent=agent,
            approval_policy=approval_policy,
            trust_gate=trust_gate,
            configure_overrides=configure_overrides,
            coordinator=coordinator,
            write_event=write_event,
            render_events=render_events,
            outbound_frame_limit=outbound_frame_limit,
            working_directory=working_directory,
            tool_selection=RpcToolSelection(
                all_tools=options.all_tools,
                allow_read_tools=options.allow_read_tools,
                allowed_tools=options.allowed_tools,
            ),
            process_exits=process_exits,
            client_opens_urls=CAPABILITY_CLIENT_OPENS_URLS in options.negotiated_capabilities,
        )
        for event in runtime.startup_events:
            write_event(event)
        for notice in _broad_root_notices(project_context_root):
            write_event(ErrorEvent(message=notice))
        for event in startup_move_events:
            write_event(event)
        if startup_moved_project:
            if runtime.mcp_connecting and host.mcp_servers is not None:
                await host.mcp_servers.prepare_startup_project_move()
            await refresh_project_plugin_state(
                agent=agent,
                mcp_servers=host.mcp_servers if not runtime.mcp_connecting else None,
                write_event=write_event,
            )
        write_event(
            await rpc_workspace_report(
                agent.tool_context.cwd,
                session_images_dir=sessions.root / IMAGE_DIRECTORY_NAME,
            )
        )
        return host

    async def run_with_streams(
        self,
        receive: RpcControlReceiver,
        *,
        send: MemoryObjectSendStream[_RpcControlEvent],
        task_group: TaskGroup,
    ) -> bool:
        """Serve a bidirectional control stream until it is closed or shut down."""

        async def dispatch(
            command: ParsedRpcCommand,
            running_command: _RpcRunningCommand | None,
        ) -> _RpcDispatchResult:
            if self._process_exits is not None and command.command_type in {"prompt", "init"}:
                # The user is back, so exits may wake the agent again.
                self._process_exits.user_prompted()
            buffered_events: list[WispEvent] = []
            capturing = True

            def write_event(event: WispEvent) -> None:
                if capturing:
                    buffered_events.append(event)
                else:
                    self._publish_event(event)

            start_gate = anyio.Event()
            after_flush: list[Callable[[], None]] = []
            executor = RpcCommandExecutor(
                agent=self.agent,
                runtime=self.runtime,
                sessions=self.sessions,
                session_state=self.coordinator.session_state,
                task_group=cast(TaskGroup, _StartGatedTaskGroup(task_group, start_gate)),
                send=send,
                approval_policy=self.approval_policy,
                trust_gate=self.trust_gate,
                configure_overrides=self.configure_overrides,
                coordinator=self.coordinator,
                project_files=self.project_files,
                publish_project_files=self._publish_project_files,
                mcp_servers=self.mcp_servers,
                write_event=write_event,
                render_events=self._render_event_stream,
                defer_until_after_flush=after_flush.append,
                outbound_frame_limit=self._outbound_frame_limit,
                change_directory=self._change_directory,
                project_configuration=self.project_configuration,
                settings_reloader=self.settings_reloader,
                project_trust_gate=self.trust_gate,
                apply_project_trust=self.apply_project_trust,
                record_trust_decision=(
                    self.working_directory.record_trust_decision
                    if self.working_directory is not None
                    else None
                ),
                clear_trust_decision=(
                    self.working_directory.clear_trust_decision
                    if self.working_directory is not None
                    else None
                ),
            )
            try:
                result = await executor.dispatch_parsed(command, running_command)
                if buffered_events:
                    await self._render_event_batch(tuple(buffered_events))
                    buffered_events.clear()
                capturing = False
                for release in after_flush:
                    release()
                return result
            finally:
                start_gate.set()

        async def reject(command: ParsedRpcCommand, message: str) -> None:
            buffered_events: list[WispEvent] = []
            executor = RpcCommandExecutor(
                agent=self.agent,
                runtime=self.runtime,
                sessions=self.sessions,
                session_state=self.coordinator.session_state,
                task_group=task_group,
                send=send,
                approval_policy=self.approval_policy,
                trust_gate=self.trust_gate,
                configure_overrides=self.configure_overrides,
                coordinator=self.coordinator,
                project_files=self.project_files,
                publish_project_files=self._publish_project_files,
                write_event=buffered_events.append,
                render_events=self._render_event_stream,
            )
            executor.reject_parsed(command, message)
            if buffered_events:
                await self._render_event_batch(tuple(buffered_events))
                buffered_events.clear()

        def post_wake() -> None:
            try:
                send.send_nowait(_RpcProcessWake())
            except (anyio.WouldBlock, anyio.ClosedResourceError, anyio.BrokenResourceError):
                # A full stream already has the coordinator awake, and it looks for a
                # wake each time it goes idle; a closed one is shutting down.
                pass

        if self._process_exits is not None:
            self._process_exits.set_wake_listener(post_wake)
        previous_event_task_group = self._event_task_group
        self._event_task_group = task_group
        if self.mcp_servers is not None and self.runtime.mcp_connecting:
            # Beside the command queue, so the frontend can read the session while
            # servers connect. Leaving this method's task group cancels the connect.
            task_group.start_soon(self._connect_mcp_at_startup, self.mcp_servers)
        try:
            return await self.coordinator.run(
                receive,
                dispatch=dispatch,
                reject=reject,
            )
        finally:
            if self._process_exits is not None:
                self._process_exits.set_wake_listener(None)
            await self._wait_for_published_events()
            self._event_task_group = previous_event_task_group

    async def _connect_mcp_at_startup(self, mcp_servers: RpcMcpServers) -> None:
        """Connect the runtime's MCP servers, then report problems and the new status."""

        try:
            problems = await mcp_servers.connect_at_startup()
        except Exception as exc:  # noqa: BLE001 - a failed connect must not stop the host
            _logger.exception("Could not connect MCP servers at startup")
            problems = (f"MCP servers could not be started: {type(exc).__name__}",)
        for problem in problems:
            self._publish_event(ErrorEvent(message=problem))
        self._publish_event(McpStatusUpdated(status=rpc_mcp_status_snapshot(self.runtime)))

    def _publish_event(self, event: WispEvent) -> None:
        task_group = self._event_task_group
        if task_group is None:
            self._write_event(event)
            return
        if self._pending_published_events == 0:
            self._published_events_drained = anyio.Event()
        self._pending_published_events += 1
        try:
            task_group.start_soon(self._render_published_event, event)
        except BaseException:
            self._published_event_finished()
            raise

    async def _render_published_event(self, event: WispEvent) -> None:
        try:
            await self._render_event(event)
        finally:
            self._published_event_finished()

    async def _wait_for_published_events(self) -> None:
        while self._pending_published_events:
            await self._published_events_drained.wait()

    def _published_event_finished(self) -> None:
        self._pending_published_events -= 1
        if self._pending_published_events == 0:
            self._published_events_drained.set()

    async def apply_project_trust(
        self,
        trusted: bool,
        *,
        record: Callable[[], Awaitable[object]] | None = None,
    ) -> ProjectConfigApplied | None:
        """Apply the active project's trusted or untrusted layer and re-index files."""

        if self.project_configuration is None:
            if record is not None:
                await record()
            return None

        def commit(configuration: CodingSessionConfiguration) -> None:
            self.agent.reconfigure(configuration)
            if not trusted:
                self.approval_policy.revoke_trusted_default()

        return await self._refresh_working_directory(
            partial(
                self.project_configuration.apply_project,
                root=self.project_configuration.project_context_root,
                trusted=trusted,
                runtime=self.runtime,
                cwd=self.agent.tool_context.cwd,
                retained_protected_paths=self.agent.tool_context.protected_paths,
                commit=commit,
                record=record,
                reserve_protected_paths=self.project_files.reserve_protected_paths,
            )
        )

    async def _change_directory(self, path: str) -> DirectoryMove:
        """Move the agent to ``path``, entering its project if it lies in another.

        The move is saved in the active session first.

        Raises:
            DirectoryChangeError: When ``path`` is not an existing folder.
            RuntimeError: When the host cannot move the session, or while it is busy.
        """

        if self.working_directory is None:
            raise RuntimeError("This host cannot change the working directory")
        folder = self.agent.resolve_directory(path)
        return await self._refresh_working_directory(
            partial(
                self.working_directory.move,
                folder,
                record_in=self.coordinator.session_state.session,
                reserve_protected_paths=self.project_files.reserve_protected_paths,
            )
        )

    async def _refresh_working_directory(self, change: Callable[[], Awaitable[T]]) -> T:
        """Run ``change``, which may move the agent's working directory, and re-index.

        The project-file index is built from the working directory, so it is invalidated
        under the publication lock like a trust change, and settled with the agent's
        tool context afterwards, whether or not the folder changed.

        Args:
            change (Callable[[], Awaitable[T]]): The agent call that moves the folder.

        Returns:
            T: What ``change`` returned.
        """

        try:
            async with self._event_render_lock:
                invalidated = self.project_files.begin_policy_transition()

                async def invalidation_events() -> AsyncIterator[WispEvent]:
                    yield invalidated

                # Keep invalidation observable once its generation changed.
                with anyio.CancelScope(shield=True):
                    await self._render_events(invalidation_events())
            return await change()
        finally:
            self.project_files.settle_policy(self.agent.tool_context)

    async def _publish_project_files(
        self, report: RpcProjectFilesReported | RpcGitDiffReported, scope: anyio.CancelScope
    ) -> bool:
        """Commit only a current result, serialized against policy invalidation."""

        async with self._event_render_lock:
            if scope.cancel_called or not self.project_files.is_current(report.generation):
                return False

            async def events() -> AsyncIterator[WispEvent]:
                yield report

            # Publication commits here. Once bytes can reach the client, finish
            # this report even if cancellation arrives while output is blocked.
            with anyio.CancelScope(shield=True):
                await self._render_events(events())
            return True

    async def _render_event_stream(self, events: AsyncIterator[WispEvent]) -> None:
        async def serialized_events() -> AsyncGenerator[WispEvent, None]:
            async for event in events:
                with anyio.CancelScope(shield=True):
                    await self._event_render_lock.acquire()
                try:
                    yield event
                finally:
                    self._event_render_lock.release()

        # Cancellation can interrupt the renderer while the generator holds the
        # lock. Close it here so the acquiring task also releases it.
        async with aclosing(serialized_events()) as serialized:
            await self._render_events(serialized)

    async def _render_event(self, event: WispEvent) -> None:
        await self._render_event_batch((event,))

    async def _render_event_batch(self, batch: tuple[WispEvent, ...]) -> None:
        async def events() -> AsyncIterator[WispEvent]:
            for event in batch:
                yield event

        async with self._event_render_lock:
            await self._render_events(events())


async def build_runtime_for_config(
    config: WispConfig,
    *,
    anthropic_cache_ttl: AnthropicCacheTtl = "5m",
    connect_mcp: bool = True,
    include_plugin_mcp: bool = True,
    project_root: Path | None = None,
    trusted: bool = False,
    plugins_root: Path | None = None,
) -> WispRuntime:
    """Build a runtime from the configuration's auth, retry, timeout, MCP, and endpoint settings.

    Args:
        config (WispConfig): Runtime configuration.
        anthropic_cache_ttl (AnthropicCacheTtl, optional): Anthropic prompt-cache
            lifetime. Sessions hosted by `RpcHost` use `build_session_runtime`,
            which passes "1h". Defaults to "5m" for one-off runs.
        connect_mcp (bool, optional): Whether to connect the configured MCP servers
            before returning. Defaults to True.
        include_plugin_mcp (bool, optional): Whether to merge approved plugin MCP
            servers into the runtime's MCP list. Defaults to True.
        project_root (Path | None, optional): Active project root for trust-gated
            project plugin MCP servers. Defaults to None.
        trusted (bool, optional): Whether ``project_root`` is trusted. Defaults to False.
        plugins_root (Path | None, optional): Optional plugin store override. Defaults to None.

    Returns:
        WispRuntime: Runtime with built-in extensions and configured MCP servers.
    """

    effective_mcp_servers = config.mcp_servers
    if include_plugin_mcp:
        try:
            effective_mcp_servers = await anyio.to_thread.run_sync(
                partial(
                    load_effective_mcp_servers,
                    user_servers=config.mcp_servers,
                    plugins_root=plugins_root,
                    project_root=project_root,
                    trusted=trusted,
                )
            )
        except (PluginError, OSError) as exc:
            _logger.warning("Could not load approved plugin MCP servers: %s", exc)
            effective_mcp_servers = config.mcp_servers

    return await build_runtime(
        auth_path=config.auth_path,
        retry_policy=config.retry_policy,
        codex_read_timeout_seconds=config.codex_read_timeout_seconds,
        mcp_servers=effective_mcp_servers,
        openai_compatible=config.openai_compatible,
        anthropic_cache_ttl=anthropic_cache_ttl,
        connect_mcp=connect_mcp,
    )


async def build_session_runtime(
    config: WispConfig,
    *,
    connect_mcp: bool = True,
    include_plugin_mcp: bool = True,
    project_root: Path | None = None,
    trusted: bool = False,
    plugins_root: Path | None = None,
) -> WispRuntime:
    """Build the runtime for a session hosted by `RpcHost`, with a 1-hour Anthropic cache.

    Hosted sessions (such as the JSONL-RPC backend driven by the TUI) stay open
    between prompts, and the next prompt often arrives more than five minutes
    later, after a 5-minute cache entry would have expired. `RpcHost` uses this
    builder by default for trust-time and configuration rebuilds, so they keep
    the same lifetime.

    Args:
        config (WispConfig): Runtime configuration.
        connect_mcp (bool, optional): Whether to connect the configured MCP servers
            before returning. With False, the `RpcHost` given this runtime connects
            them in the background once it starts serving, and holds the first
            agent run until they have. Defaults to True.
        include_plugin_mcp (bool, optional): Whether to merge approved plugin MCP
            servers into the runtime's MCP list. Defaults to True.
        project_root (Path | None, optional): Active project root for trust-gated
            project plugin MCP servers. Defaults to None.
        trusted (bool, optional): Whether ``project_root`` is trusted. Defaults to False.
        plugins_root (Path | None, optional): Optional plugin store override. Defaults to None.

    Returns:
        WispRuntime: Runtime with built-in extensions and configured MCP servers.
    """

    if include_plugin_mcp:
        if project_root is None and not trusted and plugins_root is None:
            return await build_runtime_for_config(
                config,
                anthropic_cache_ttl="1h",
                connect_mcp=connect_mcp,
            )
        return await build_runtime_for_config(
            config,
            anthropic_cache_ttl="1h",
            connect_mcp=connect_mcp,
            project_root=project_root,
            trusted=trusted,
            plugins_root=plugins_root,
        )
    return await build_runtime_for_config(
        config,
        anthropic_cache_ttl="1h",
        connect_mcp=connect_mcp,
        include_plugin_mcp=False,
    )


__all__ = ["InProcessOptions", "RpcHost", "build_runtime_for_config", "build_session_runtime"]
