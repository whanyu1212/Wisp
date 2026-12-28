"""State machine for scheduling RPC commands independently from stdin transport."""

from __future__ import annotations

from collections import deque
from collections.abc import Awaitable, Callable
from dataclasses import dataclass, field
from typing import Literal, Protocol, cast

import anyio
from typing_extensions import TypeAliasType

from wisp.events import RpcSessionTitleGenerated, WispEvent
from wisp.messages import Message
from wisp.rpc.commands import QUEUE_RPC_COMMAND_TYPES, ParsedRpcCommand
from wisp.rpc.protocol import MAX_LIVE_RPC_FRAME_BYTES
from wisp.sessions.errors import SessionError
from wisp.sessions.jsonl import JsonlSession

# A wake run is a prompt run that Wisp starts by itself; it takes queued messages
# the same way.
_PROMPT_RUN_COMMAND_TYPES = frozenset({"prompt", "init", "process_wake"})
# Runs a user starts, which cancel a wake run going when they arrive. A frontend that
# sent one before seeing the wake start may rely on the wake not running on.
_PREEMPTS_WAKE_COMMAND_TYPES = frozenset({"prompt", "init", "compact", "run_shell"})


_SequentialRpcCommandType = TypeAliasType(
    "_SequentialRpcCommandType",
    Literal[
        "prompt",
        "process_wake",
        "compact",
        "begin_device_code",
        "get_session_stats",
        "get_messages",
        "get_project_files",
        "get_git_diff",
        "check_update",
        "install_update",
        "get_plugins",
        "add_plugin_marketplace",
        "remove_plugin_marketplace",
        "update_plugin_marketplace",
        "install_plugin",
        "uninstall_plugin",
        "set_plugin_enabled",
        "update_plugin",
        "set_plugin_mcp_server_approved",
        "get_sessions",
        "new_session",
        "select_session",
        "clone_session",
        "fork_session",
        "get_session_tree",
        "navigate_session_tree",
        "unrevert_session_tree",
        "set_session_name",
        "delete_session",
        "add_mcp_server",
        "remove_mcp_server",
        "set_mcp_server_enabled",
        "mark_mcp_tools_read_only",
        "reconnect_mcp",
        "login_mcp_server",
        "logout_mcp_server",
        "run_shell",
    ],
)


# Commands after which the session's active path may record another folder.
_ACTIVE_PATH_COMMAND_TYPES = frozenset(
    {
        "select_session",
        "clone_session",
        "fork_session",
        "navigate_session_tree",
        "unrevert_session_tree",
    }
)


@dataclass(frozen=True)
class _RpcInputCommand:
    command: ParsedRpcCommand = field(repr=False)


@dataclass(frozen=True)
class _RpcInputClosed:
    pass


@dataclass(frozen=True)
class _RpcCommandCompleted:
    command_id: str
    command_type: _SequentialRpcCommandType
    ok: bool
    history: tuple[Message, ...] | None
    entry_count: int
    selected_session: JsonlSession | None = None
    post_apply_events: tuple[WispEvent, ...] = ()
    session_name: str | None = None
    session_name_updated: bool = False
    exchange_completed: bool = False


@dataclass(frozen=True)
class _RpcPromptReady:
    command_id: str


@dataclass(frozen=True)
class _RpcProcessWake:
    """A background process the agent asked to hear about has stopped."""


@dataclass(frozen=True)
class _RpcTitleReady:
    session: JsonlSession
    name: str = field(repr=False)


@dataclass
class _RpcSessionState:
    session: JsonlSession | None
    history: tuple[Message, ...]
    entry_count: int
    name: str | None = None
    awaiting_first_prompt: bool = False


@dataclass(frozen=True)
class _RpcRunningCommand:
    command_id: str
    command_type: _SequentialRpcCommandType
    cancel_scope: anyio.CancelScope
    streams_history: bool = False


def _superseded_by_shutdown(command: ParsedRpcCommand | _RpcRunningCommand) -> bool:
    return command.command_type == "get_session_stats" or command.streams_history


@dataclass(frozen=True)
class _RpcDispatchResult:
    running_command: _RpcRunningCommand | None
    selected_session: JsonlSession | None = None
    reset_session: bool = False
    should_shutdown: bool = False


@dataclass(frozen=True)
class _RpcCancelResult:
    outcome: Literal["running", "queued", "missing"]
    command: ParsedRpcCommand | None = field(default=None, repr=False)


_RpcControlEvent = TypeAliasType(
    "_RpcControlEvent",
    _RpcInputCommand
    | _RpcInputClosed
    | _RpcCommandCompleted
    | _RpcPromptReady
    | _RpcProcessWake
    | _RpcTitleReady,
)
RpcDispatch = TypeAliasType(
    "RpcDispatch",
    Callable[
        [ParsedRpcCommand, _RpcRunningCommand | None],
        Awaitable[_RpcDispatchResult],
    ],
)
RpcReject = TypeAliasType("RpcReject", Callable[[ParsedRpcCommand, str], Awaitable[None]])
RpcCompletionEventWriter = TypeAliasType("RpcCompletionEventWriter", Callable[[WispEvent], None])
RpcCompletionEventRenderer = TypeAliasType(
    "RpcCompletionEventRenderer", Callable[[tuple[WispEvent, ...]], Awaitable[None]]
)
RpcQueuedMessageRejection = TypeAliasType("RpcQueuedMessageRejection", Callable[[int], str | None])

_MAX_QUEUED_RPC_COMMANDS = 100
_QUEUED_MESSAGE_COMMAND_TYPES = frozenset({"steer", "follow_up"})
_ACTIVE_COMMAND_BYPASS_COMMANDS = QUEUE_RPC_COMMAND_TYPES | {
    "approval",
    "cancel",
    "cancel_process",
    "get_processes",
    "get_process_output",
    "background_tool_call",
    "get_commands",
    "get_mcp_status",
    "preview_mcp_snippet",
    "get_model_catalog",
    "get_connection_catalog",
    "get_state",
    "get_permissions",
    "set_permissions",
    "revoke_command_rule",
    "get_codemode",
    "get_subagents",
    "get_settings",
    "get_skills",
    "get_trust",
    "trust",
}

_NON_BLOCKING_AUXILIARY_COMMANDS = frozenset(
    {"get_project_files", "get_git_diff", "check_update", "get_plugins"}
)


def _bypasses_active_command(command_type: str) -> bool:
    # Session reset reaches the executor during prompt runs so it can preserve
    # its existing busy behavior. Configuration is intentionally ordered behind
    # active sequential work and ahead of later sequential commands.
    return command_type == "new_session" or command_type in _ACTIVE_COMMAND_BYPASS_COMMANDS


class RpcControlReceiver(Protocol):
    async def receive(self) -> _RpcControlEvent: ...

    def receive_nowait(self) -> _RpcControlEvent: ...


class RpcCoordinator:
    """Own active-command, queue, session, and input-closure transitions."""

    def __init__(
        self,
        session_state: _RpcSessionState,
        *,
        input_closed_handlers: tuple[Callable[[], None], ...] = (),
        session_changed: Callable[[], Awaitable[None]] | None = None,
        session_activated: Callable[[JsonlSession | None, str], Awaitable[None]] | None = None,
        max_queued_commands: int = _MAX_QUEUED_RPC_COMMANDS,
        max_queued_bytes: int = MAX_LIVE_RPC_FRAME_BYTES,
        input_closed_type: type[object] = _RpcInputClosed,
        command_completed_type: type[object] = _RpcCommandCompleted,
        prompt_ready_type: type[object] = _RpcPromptReady,
        completion_event_writer: RpcCompletionEventWriter | None = None,
        completion_event_renderer: RpcCompletionEventRenderer | None = None,
        queued_message_rejection: RpcQueuedMessageRejection | None = None,
        wake: Callable[[], ParsedRpcCommand | None] | None = None,
        wake_due: Callable[[], bool] | None = None,
    ) -> None:
        if max_queued_commands < 0:
            raise ValueError("max_queued_commands must be non-negative")
        if max_queued_bytes < 0:
            raise ValueError("max_queued_bytes must be non-negative")
        self.session_state = session_state
        self.running_command: _RpcRunningCommand | None = None
        self.auxiliary_commands: dict[str, _RpcRunningCommand] = {}
        self._auxiliary_command_bytes: dict[str, int] = {}
        self.queued_commands: deque[ParsedRpcCommand] = deque()
        self.pending_prompt_queue_commands: deque[ParsedRpcCommand] = deque()
        self.input_closed = False
        self._input_closed_handlers = input_closed_handlers
        # Called after the active session changes to another one or to a new session,
        # before the new session is applied; nothing from the old one carries over.
        self._session_changed = session_changed
        # Called after a session, or a branch of it, becomes the active one, with the
        # command that made it so, so the agent can work from the folder that path
        # last recorded.
        self._session_activated = session_activated
        self._max_queued_commands = max_queued_commands
        self._max_queued_bytes = max_queued_bytes
        self._queued_command_bytes = 0
        self._input_closed_type = input_closed_type
        self._command_completed_type = command_completed_type
        self._prompt_ready_type = prompt_ready_type
        self._prompt_queue_ready = False
        self._pending_titles: deque[_RpcTitleReady] = deque()
        self._completion_event_writer = completion_event_writer
        self._completion_event_renderer = completion_event_renderer
        self._queued_message_rejection = queued_message_rejection
        # Asked, whenever the host is idle and `wake_due` says a background process
        # is waiting to wake the agent, for the wake run to start (or None).
        self._wake = wake
        self._wake_due = wake_due

    def _ordered_auxiliary_pending(self) -> bool:
        return any(
            command.command_type not in _NON_BLOCKING_AUXILIARY_COMMANDS
            for command in self.auxiliary_commands.values()
        )

    def _cancel_background_reads(self) -> None:
        """Cancel discovery reads, which only a live client needs."""

        for command in self.auxiliary_commands.values():
            if command.command_type in _NON_BLOCKING_AUXILIARY_COMMANDS:
                command.cancel_scope.cancel()

    def _shutdown_is_next(self) -> bool:
        return bool(self.queued_commands) and self.queued_commands[0].command_type == "shutdown"

    def _shutdown_pending(self) -> bool:
        return any(command.command_type == "shutdown" for command in self.queued_commands)

    def cancel(self, target_id: str) -> _RpcCancelResult:
        """Cancel an active command or remove the first queued command with this id."""

        if self.running_command is not None and self.running_command.command_id == target_id:
            self.running_command.cancel_scope.cancel()
            return _RpcCancelResult("running")
        auxiliary = self.auxiliary_commands.get(target_id)
        if auxiliary is not None:
            auxiliary.cancel_scope.cancel()
            return _RpcCancelResult("running")
        for queue in (self.pending_prompt_queue_commands, self.queued_commands):
            queued_target = next(
                (queued for queued in queue if queued.command_id == target_id),
                None,
            )
            if queued_target is not None:
                queue.remove(queued_target)
                self._release_queued_command(queued_target)
                return _RpcCancelResult("queued", command=queued_target)
        return _RpcCancelResult("missing")

    async def run(
        self,
        receive: RpcControlReceiver,
        *,
        dispatch: RpcDispatch,
        reject: RpcReject,
    ) -> bool:
        """Async-dispatch variant used when event delivery applies backpressure."""

        while True:
            if (
                self.running_command is None
                and not self.auxiliary_commands
                and self._shutdown_is_next()
            ):
                if await self._drain_buffered_events_before_shutdown(
                    receive,
                    dispatch=dispatch,
                    reject=reject,
                ):
                    return True
            if (
                self.running_command is None
                and not self._ordered_auxiliary_pending()
                and self.pending_prompt_queue_commands
            ):
                if await self._dispatch(
                    self._pop_queued_command(self.pending_prompt_queue_commands),
                    dispatch=dispatch,
                ):
                    return True
                continue
            if (
                self.running_command is None
                and not self._ordered_auxiliary_pending()
                and self.queued_commands
                and not (self._shutdown_is_next() and self.auxiliary_commands)
            ):
                command = self._pop_queued_command(self.queued_commands)
                if _superseded_by_shutdown(command) and self._shutdown_pending():
                    await reject(command, f"RPC {command.command_type} command cancelled")
                    continue
                if await self._dispatch(command, dispatch=dispatch):
                    return True
                continue
            if (
                self.input_closed
                and self.running_command is None
                and not self.auxiliary_commands
                and not self.pending_prompt_queue_commands
                and not self.queued_commands
            ):
                return False
            # Checked on every pass, not only on the wake event, so an exit during a
            # run that nobody polled wakes the agent once that run ends. When a wake
            # is due, input that already arrived, such as the user's prompt or the
            # client leaving, is handled first.
            if self._wake_possible():
                try:
                    buffered = receive.receive_nowait()
                except anyio.WouldBlock:
                    wake = self._next_wake()
                    if wake is not None:
                        if await self._dispatch(wake, dispatch=dispatch):
                            return True
                        continue
                else:
                    if await self.handle_event(buffered, dispatch=dispatch, reject=reject):
                        return True
                    continue
            event = await receive.receive()
            if await self.handle_event(
                event,
                dispatch=dispatch,
                reject=reject,
            ):
                return True

    def _wake_possible(self) -> bool:
        """Whether a wake run could start: nothing runs, waits, or is closing."""

        return not (
            self._wake is None
            or self._wake_due is None
            or not self._wake_due()
            or self.input_closed
            or self.running_command is not None
            or self.auxiliary_commands
            or self.pending_prompt_queue_commands
            or self.queued_commands
        )

    def _next_wake(self) -> ParsedRpcCommand | None:
        """Return a wake run to start, if one is due and nothing else is going on."""

        if self._wake is None or not self._wake_possible():
            return None
        return self._wake()

    async def _drain_buffered_events_before_shutdown(
        self,
        receive: RpcControlReceiver,
        *,
        dispatch: RpcDispatch,
        reject: RpcReject,
    ) -> bool:
        while self._shutdown_is_next():
            try:
                event = receive.receive_nowait()
            except anyio.WouldBlock:
                return False
            if isinstance(event, _RpcInputCommand):
                command = event.command
                duplicate_id = self._duplicate_outstanding_id(command)
                if duplicate_id is not None:
                    await reject(
                        self._duplicate_rejection_command(command),
                        f"RPC command id is already outstanding: {duplicate_id}",
                    )
                    continue
                if command.command_type not in _ACTIVE_COMMAND_BYPASS_COMMANDS:
                    await reject(command, "RPC command rejected because shutdown is pending")
                    continue
            if await self.handle_event(
                event,
                dispatch=dispatch,
                reject=reject,
            ):
                return True
        return False

    async def handle_event(
        self,
        event: _RpcControlEvent,
        *,
        dispatch: RpcDispatch,
        reject: RpcReject,
    ) -> bool:
        """Apply one event while allowing dispatch to await output capacity.

        Args:
            event (_RpcControlEvent): Input closure, a command's completion, a prompt
                run's readiness for queued messages, or a new command.
            dispatch (RpcDispatch): Starts a command; may await output capacity.
            reject (RpcReject): Reports a command that will not run.

        Returns:
            bool: Whether a dispatched command asked the host to shut down.
        """

        if isinstance(event, self._input_closed_type):
            await self._close_input(reject)
            return False
        if isinstance(event, self._command_completed_type):
            await self._complete_command(cast(_RpcCommandCompleted, event))
            return False
        if isinstance(event, _RpcTitleReady):
            # Never append metadata inside a prompt's cancellation/rollback window
            # or race a session selection's snapshot of the name and entry count.
            if self.running_command is None:
                await self._save_title(event)
            else:
                self._pending_titles.append(event)
            return False
        if isinstance(event, self._prompt_ready_type):
            return await self._mark_prompt_ready(cast(_RpcPromptReady, event), dispatch=dispatch)
        if isinstance(event, _RpcProcessWake):
            # It only ends the wait for input; the loop decides whether to wake.
            return False
        return await self._accept_command(
            cast(_RpcInputCommand, event).command, dispatch=dispatch, reject=reject
        )

    async def _close_input(self, reject: RpcReject) -> None:
        """Stop discovery and device-code logins, which need a live client."""

        if self.input_closed:
            return
        self.input_closed = True
        self._cancel_background_reads()
        for handler in self._input_closed_handlers:
            handler()
        if (
            self.running_command is not None
            and self.running_command.command_type == "begin_device_code"
        ):
            self.running_command.cancel_scope.cancel()
        for queue in (self.pending_prompt_queue_commands, self.queued_commands):
            retained: deque[ParsedRpcCommand] = deque()
            while queue:
                queued = queue.popleft()
                if queued.command_type == "begin_device_code":
                    self._release_queued_command(queued)
                    await reject(
                        queued,
                        f"RPC command cancelled: {queued.command_id or 'unknown'}",
                    )
                else:
                    retained.append(queued)
            queue.extend(retained)

    async def _complete_command(self, completed: _RpcCommandCompleted) -> None:
        """Retire a finished auxiliary read, or the running command and apply its result.

        A completion that matches neither, such as one for a command already replaced,
        is ignored.
        """

        auxiliary = self.auxiliary_commands.get(completed.command_id)
        if auxiliary is not None and completed.command_type == auxiliary.command_type:
            del self.auxiliary_commands[completed.command_id]
            self._release_command_bytes(self._auxiliary_command_bytes.pop(completed.command_id, 0))
            return
        running = self.running_command
        if (
            running is None
            or completed.command_id != running.command_id
            or completed.command_type != running.command_type
        ):
            return
        self.running_command = None
        self._prompt_queue_ready = False
        await self._apply_completion(completed)
        while self._pending_titles:
            await self._save_title(self._pending_titles.popleft())

    async def _save_title(self, title: _RpcTitleReady) -> None:
        try:
            change = await title.session.set_initial_name(title.name)
        except (OSError, SessionError, ValueError):
            # The session may have been removed or become unwritable meanwhile.
            return
        if change is None:
            return
        selected = self.session_state.session
        if (
            selected is not None
            and selected.session_id == change.session_id
            and selected.path == change.path
        ):
            self.session_state.name = change.name
            self.session_state.entry_count = change.entry_count
        await self._publish_completion_events(
            (
                RpcSessionTitleGenerated(
                    session_id=change.session_id, session_path=change.path, name=title.name
                ),
            )
        )

    async def _apply_completion(self, completed: _RpcCommandCompleted) -> None:
        self.session_state.entry_count = completed.entry_count
        if completed.history is not None:
            self.session_state.history = completed.history
        if getattr(completed, "session_name_updated", False):
            self.session_state.name = getattr(completed, "session_name", None)
        if getattr(completed, "exchange_completed", False) or (
            completed.command_type == "set_session_name"
            and getattr(completed, "session_name_updated", False)
        ):
            self.session_state.awaiting_first_prompt = False
        selected_session = getattr(completed, "selected_session", None)
        if completed.ok and selected_session is not None:
            previous_session = self.session_state.session
            if (
                completed.command_type in {"select_session", "clone_session", "fork_session"}
                and (
                    previous_session is None
                    or previous_session.session_id != selected_session.session_id
                )
                and self._session_changed is not None
            ):
                await self._session_changed()
            self.session_state.session = selected_session
            self.session_state.awaiting_first_prompt = False
        if (
            completed.ok
            and completed.command_type in _ACTIVE_PATH_COMMAND_TYPES
            and self._session_activated is not None
        ):
            await self._session_activated(self.session_state.session, completed.command_id)
        await self._publish_completion_events(getattr(completed, "post_apply_events", ()))

    async def _publish_completion_events(self, post_apply_events: tuple[WispEvent, ...]) -> None:
        if post_apply_events and self._completion_event_renderer is not None:
            await self._completion_event_renderer(post_apply_events)
        elif self._completion_event_writer is not None:
            for queued_event in post_apply_events:
                self._completion_event_writer(queued_event)

    async def _mark_prompt_ready(self, ready: _RpcPromptReady, *, dispatch: RpcDispatch) -> bool:
        """Release held steering and follow-ups once the running prompt accepts them."""

        running = self.running_command
        if (
            running is None
            or running.command_type not in _PROMPT_RUN_COMMAND_TYPES
            or ready.command_id != running.command_id
        ):
            return False
        self._prompt_queue_ready = True
        return await self._dispatch_pending_queue_commands(dispatch=dispatch)

    async def _accept_command(
        self,
        command: ParsedRpcCommand,
        *,
        dispatch: RpcDispatch,
        reject: RpcReject,
    ) -> bool:
        """Reject, hold, queue, or dispatch a new command, by the first rule that applies.

        The rules, in order: a duplicate ID is rejected; idle-only reloads wait for
        active work to finish; shutdown cancels discovery, statistics and history streams;
        discovery is rejected once shutdown is pending; shutdown is queued so buffered
        control drains first; a user's prompt, `/init`, or compaction cancels a
        running wake run and waits for it to stop; steering and follow-ups wait until
        a running prompt is ready for them; discovery, and reads a prompt allows, run
        alongside the active command; other work waits behind it unless it may bypass
        it.
        """

        duplicate_id = self._duplicate_outstanding_id(command)
        if duplicate_id is not None:
            await reject(
                self._duplicate_rejection_command(command),
                f"RPC command id is already outstanding: {duplicate_id}",
            )
            return False
        selected_type = command.command_type
        running = self.running_command
        if selected_type in {"reload", "update_settings"} and (
            running is not None
            or self.auxiliary_commands
            or self.queued_commands
            or self.pending_prompt_queue_commands
        ):
            rejection = (
                "Settings updates are idle-only; wait for active work to finish"
                if selected_type == "update_settings"
                else "Settings reload is idle-only; wait for active work to finish"
            )
            await reject(command, rejection)
            return False
        if selected_type == "shutdown":
            self._cancel_background_reads()
            # Only an admitted shutdown supersedes a refresh or stream. EOF alone still
            # drains the results requested by a piped RPC client.
            if await self._enqueue_command(command, queue=self.queued_commands, reject=reject):
                if running is not None and _superseded_by_shutdown(running):
                    running.cancel_scope.cancel()
                for auxiliary in self.auxiliary_commands.values():
                    if auxiliary.streams_history:
                        auxiliary.cancel_scope.cancel()
            return False
        if _superseded_by_shutdown(command) and self._shutdown_pending():
            await reject(command, "RPC command rejected because shutdown is pending")
            return False
        if selected_type in _NON_BLOCKING_AUXILIARY_COMMANDS and (
            self.input_closed or self._shutdown_pending()
        ):
            rejection = (
                "Update checks are unavailable during shutdown"
                if selected_type == "check_update"
                else (
                    "Plugin inspection is unavailable during shutdown"
                    if selected_type == "get_plugins"
                    else "Project file discovery unavailable during shutdown"
                )
            )
            await reject(command, rejection)
            return False
        if (
            running is not None
            and running.command_type == "process_wake"
            and selected_type in _PREEMPTS_WAKE_COMMAND_TYPES
        ):
            # The user is back and their own run comes first. Cancelling rolls the
            # wake's prompt back, so its notices lead the user's next prompt.
            running.cancel_scope.cancel()
        if (
            running is not None
            and running.command_type in _PROMPT_RUN_COMMAND_TYPES
            and selected_type in QUEUE_RPC_COMMAND_TYPES
            and not self._prompt_queue_ready
        ):
            await self._hold_for_prompt_run(command, reject=reject)
            return False
        if selected_type in _NON_BLOCKING_AUXILIARY_COMMANDS or (
            running is not None
            and running.command_type in _PROMPT_RUN_COMMAND_TYPES
            and command.allows_prompt_read
        ):
            return await self._dispatch_alongside(command, dispatch=dispatch, reject=reject)
        if self._waits_behind_active_work(selected_type):
            await self._enqueue_command(command, queue=self.queued_commands, reject=reject)
            return False
        return await self._dispatch(command, dispatch=dispatch)

    def _waits_behind_active_work(self, command_type: str) -> bool:
        """Whether a command must queue behind the running command or an ordered read.

        Bypassing commands run at once, except that a new session still waits for
        ordered work other than a prompt run or compaction.
        """

        running = self.running_command
        auxiliary_read_pending = self._ordered_auxiliary_pending()
        if running is None and not auxiliary_read_pending:
            return False
        if not _bypasses_active_command(command_type):
            return True
        return command_type == "new_session" and (
            auxiliary_read_pending
            or (
                running is not None
                and running.command_type not in {*_PROMPT_RUN_COMMAND_TYPES, "compact"}
            )
        )

    async def _hold_for_prompt_run(self, command: ParsedRpcCommand, *, reject: RpcReject) -> None:
        # The run's message limit, not the shared command bound, bounds held
        # steering and follow-ups, so an overflow gets the run's error however
        # other outstanding commands add up. The run checks each message again
        # when it accepts them, including against messages it restored.
        run_message_limit = (
            self._queued_message_rejection
            if command.command_type in _QUEUED_MESSAGE_COMMAND_TYPES
            else None
        )
        if run_message_limit is not None:
            message_rejection = run_message_limit(self._held_message_count())
            if message_rejection is not None:
                await reject(command, message_rejection)
                return
        await self._enqueue_command(
            command,
            queue=self.pending_prompt_queue_commands,
            reject=reject,
            apply_command_bound=run_message_limit is None,
        )

    async def _dispatch_alongside(
        self,
        command: ParsedRpcCommand,
        *,
        dispatch: RpcDispatch,
        reject: RpcReject,
    ) -> bool:
        """Run a read beside the active command, within the shared command and byte bounds.

        The active command stays active. A read that is still running afterwards is
        tracked as auxiliary and keeps its bytes reserved until it completes.
        """

        if self._outstanding_command_count() >= self._max_queued_commands:
            await reject(
                command,
                "RPC command queue is full while another RPC command is running",
            )
            return False
        command_bytes = self._command_payload_size(command)
        if command_bytes > self._max_queued_bytes - self._queued_command_bytes:
            await reject(
                command,
                "RPC command queue byte limit exceeded while another RPC command is running",
            )
            return False
        self._queued_command_bytes += command_bytes
        previous_running = self.running_command
        try:
            result = await dispatch(command, previous_running)
        except BaseException:
            self._release_command_bytes(command_bytes)
            raise
        auxiliary = result.running_command
        self.running_command = previous_running
        if auxiliary is not None and auxiliary is not previous_running:
            self.auxiliary_commands[auxiliary.command_id] = auxiliary
            self._auxiliary_command_bytes[auxiliary.command_id] = command_bytes
        else:
            self._release_command_bytes(command_bytes)
        return result.should_shutdown

    async def _dispatch(
        self,
        command: ParsedRpcCommand,
        *,
        dispatch: RpcDispatch,
    ) -> bool:
        previous_running = self.running_command
        result = await dispatch(command, previous_running)
        self.running_command = result.running_command
        if result.running_command is not previous_running:
            self._prompt_queue_ready = False
        if result.reset_session:
            if self._session_changed is not None:
                await self._session_changed()
            self.reset_session_state()
        elif result.selected_session is not None:
            if self.session_state.session is None:
                self.session_state.awaiting_first_prompt = True
            self.session_state.session = result.selected_session
        return result.should_shutdown

    def _held_message_count(self) -> int:
        return sum(
            1
            for held in self.pending_prompt_queue_commands
            if held.command_type in _QUEUED_MESSAGE_COMMAND_TYPES
        )

    def _duplicate_outstanding_id(self, command: ParsedRpcCommand) -> str | None:
        command_id = command.command_id
        if command_id is None:
            return None
        if self.running_command is not None and self.running_command.command_id == command_id:
            return command_id
        if command_id in self.auxiliary_commands:
            return command_id
        if any(
            queued.command_id == command_id
            for queue in (self.pending_prompt_queue_commands, self.queued_commands)
            for queued in queue
        ):
            return command_id
        return None

    @staticmethod
    def _duplicate_rejection_command(command: ParsedRpcCommand) -> ParsedRpcCommand:
        """Return a rejection command whose lifecycle cannot reuse the conflicting id."""

        return command.without_id()

    def reset_session_state(self) -> None:
        """Drop the selected session and transcript after command workers have finished."""

        self.session_state.session = None
        self.session_state.history = ()
        self.session_state.entry_count = 0
        self.session_state.name = None
        self.session_state.awaiting_first_prompt = False

    async def _dispatch_pending_queue_commands(
        self,
        *,
        dispatch: RpcDispatch,
    ) -> bool:
        while self.pending_prompt_queue_commands:
            command = self._pop_queued_command(self.pending_prompt_queue_commands)
            if await self._dispatch(command, dispatch=dispatch):
                return True
        return False

    async def _enqueue_command(
        self,
        command: ParsedRpcCommand,
        *,
        queue: deque[ParsedRpcCommand],
        reject: RpcReject,
        apply_command_bound: bool = True,
    ) -> bool:
        if apply_command_bound and self._outstanding_command_count() >= self._max_queued_commands:
            await reject(command, "RPC command queue is full while another RPC command is running")
            return False
        command_bytes = self._command_payload_size(command)
        if command_bytes > self._max_queued_bytes - self._queued_command_bytes:
            await reject(
                command,
                "RPC command queue byte limit exceeded while another RPC command is running",
            )
            return False
        queue.append(command)
        self._queued_command_bytes += command_bytes
        return True

    def _pop_queued_command(
        self,
        queue: deque[ParsedRpcCommand],
    ) -> ParsedRpcCommand:
        command = queue.popleft()
        self._release_queued_command(command)
        return command

    def _release_queued_command(self, command: ParsedRpcCommand) -> None:
        self._release_command_bytes(self._command_payload_size(command))

    def _release_command_bytes(self, command_bytes: int) -> None:
        self._queued_command_bytes = max(
            0,
            self._queued_command_bytes - command_bytes,
        )

    @staticmethod
    def _command_payload_size(command: ParsedRpcCommand) -> int:
        return command.payload_size

    def _outstanding_command_count(self) -> int:
        """Count queued and concurrent auxiliary work sharing the configured bound."""

        return (
            len(self.auxiliary_commands)
            + len(self.pending_prompt_queue_commands)
            + len(self.queued_commands)
        )


__all__ = ["RpcCoordinator"]
