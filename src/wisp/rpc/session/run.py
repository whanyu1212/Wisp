"""Session prompt, init, compact, and statistics execution for the RPC frontend."""

from __future__ import annotations

import json
import stat
from collections.abc import AsyncIterator, Awaitable, Callable
from dataclasses import dataclass, field, replace
from functools import partial
from pathlib import Path
from typing import TypeVar

import anyio
from anyio.abc import TaskGroup
from anyio.streams.memory import MemoryObjectSendStream
from typing_extensions import TypeAliasType

from wisp.coding.prompt import resolve_project_context_root
from wisp.coding.session import CodingSession
from wisp.events import (
    AgentStarted,
    ErrorEvent,
    ImagePart,
    MessageCompleted,
    RpcCommandFinished,
    SessionStatsReported,
    ToolExecutionEnded,
    WispEvent,
)
from wisp.messages import Message
from wisp.rpc.commands import (
    CompactCommand,
    GetSessionStatsCommand,
    InitCommand,
    NewSessionCommand,
    ProcessWakeCommand,
    PromptCommand,
)
from wisp.rpc.coordinator import (
    _RpcCommandCompleted,
    _RpcControlEvent,
    _RpcPromptReady,
    _RpcRunningCommand,
    _RpcSessionState,
)
from wisp.rpc.errors import RpcOutputAlreadyReportedError
from wisp.rpc.handlers.control import RpcTrustResolver
from wisp.rpc.handlers.inspection import rpc_workspace_report
from wisp.rpc.lifecycle import RpcCommandLifecycle, RpcEventWriter
from wisp.rpc.session.images import decode_rpc_images
from wisp.rpc.session.state import updated_rpc_session_state
from wisp.rpc.session.titles import FirstExchange, start_session_title
from wisp.sessions.entries import MessageSessionEntry
from wisp.sessions.jsonl import JsonlSession, JsonlSessionStore
from wisp.sessions.replay import resolve_session_tree
from wisp.tools.context import ToolContext, WriteConstraint
from wisp.tools.files.operations import CreateOnlyWriteReceipt

T = TypeVar("T")

RpcEventRenderer = TypeAliasType(
    "RpcEventRenderer", Callable[[AsyncIterator[WispEvent]], Awaitable[None]]
)
RunningCommandFactory = TypeAliasType("RunningCommandFactory", Callable[..., _RpcRunningCommand])
CommandCompletedFactory = TypeAliasType(
    "CommandCompletedFactory", Callable[..., _RpcCommandCompleted]
)

_PROJECT_INIT_TOOL_NAMES = frozenset({"read", "grep", "find", "ls", "write"})


async def _run_abandonable_session_read(func: Callable[..., T], *args: object) -> T:
    return await anyio.to_thread.run_sync(func, *args, abandon_on_cancel=True)


def handle_rpc_new_session_command(
    command: NewSessionCommand,
    *,
    running_command: _RpcRunningCommand | None,
    write_event: RpcEventWriter,
) -> bool:
    """Synchronously reset the selected-session state."""

    lifecycle = RpcCommandLifecycle.for_command(command, write_event=write_event)
    if running_command is not None:
        lifecycle.fail("Cannot start a new session while another RPC operation is active")
        return False
    lifecycle.finish()
    return True


def _project_init_request(agent: CodingSession) -> tuple[str, Path]:
    if agent.mode != "build":
        raise ValueError("Project initialization requires build mode. Run /build first.")

    project_root = (
        agent.project_context_root or resolve_project_context_root(agent.tool_context.cwd)
    ).resolve(strict=False)
    for filename in ("AGENTS.md", "AGENTS.MD"):
        candidate = project_root / filename
        try:
            candidate.lstat()
        except FileNotFoundError:
            continue
        except OSError as exc:
            raise ValueError(f"Could not inspect project guidance path: {candidate}") from exc
        raise ValueError(f"Project guidance already exists: {candidate}")

    if "write" not in {tool.name for tool in agent.tools}:
        raise ValueError("Project initialization requires the write tool.")

    target = project_root / "AGENTS.md"
    encoded_target = json.dumps(str(target), ensure_ascii=False)
    prompt = f"""Initialize this repository for future coding agents.

Inspect the repository using read-only tools before writing anything. Base the guidance on verified
README files, manifests, lockfiles, CI configuration, source layout, and existing contributor
instructions. Do not run project code or copy secrets.

Create concise, repository-specific guidance at the exact absolute path
{encoded_target}. Include:
- a short project overview and mission;
- verified setup, build, format, lint, type-check, and test commands;
- the important architecture and module boundaries;
- repository-specific development conventions and safety rules;
- a practical definition of done.

Avoid generic advice and do not invent commands. Modify no other file. Immediately before writing,
check that neither AGENTS.md nor AGENTS.MD exists at the project root. If either exists, stop
without changing it. Create the target with the write tool using overwrite=false so the operation
remains create-only if the filesystem changes during your inspection."""
    return prompt, target


def _project_init_tool_context(
    agent: CodingSession,
    target: Path,
    receipt: CreateOnlyWriteReceipt,
) -> ToolContext:
    return replace(
        agent.tool_context,
        cwd=target.parent,
        write_constraint=WriteConstraint(
            allowed_paths=(target,),
            conflicting_paths=(target.with_name("AGENTS.MD"),),
            create_only=True,
            non_empty=True,
            receipt=receipt,
        ),
    )


@dataclass(slots=True)
class _ProjectInitCompletion:
    target: Path
    conflicting_paths: tuple[Path, ...]
    receipt: CreateOnlyWriteReceipt
    matching_call_ids: set[str] = field(default_factory=set)
    created_file_id: tuple[int, int] | None = None

    def observe(self, event: WispEvent) -> None:
        if isinstance(event, MessageCompleted):
            for call in event.tool_calls:
                # The operation policy and ToolContext permit a successful write only
                # to ``target`` with create-only semantics, regardless of path spelling.
                if (
                    call.name == "write"
                    and call.parse_error is None
                    and call.arguments.get("overwrite") is False
                ):
                    self.matching_call_ids.add(call.call_id)
            return
        if (
            isinstance(event, ToolExecutionEnded)
            and event.call_id in self.matching_call_ids
            and event.name == "write"
            and not event.is_error
            and event.created
        ):
            if self.receipt.path == self.target:
                self.created_file_id = self.receipt.file_id

    def error(self) -> str | None:
        if self.created_file_id is None:
            return (
                "Project initialization completed without a successful create-only write to "
                f"{self.target}"
            )
        try:
            info = self.target.lstat()
        except FileNotFoundError:
            return f"Project initialization completed without creating {self.target}"
        except OSError as exc:
            return f"Could not inspect generated project guidance: {exc}"
        if not stat.S_ISREG(info.st_mode):
            return f"Project initialization did not create a regular file: {self.target}"
        if (info.st_dev, info.st_ino) != self.created_file_id:
            return f"Generated project guidance was replaced before completion: {self.target}"
        if info.st_size == 0:
            return f"Project initialization created an empty file: {self.target}"
        for conflict in self.conflicting_paths:
            try:
                conflict_info = conflict.lstat()
            except FileNotFoundError:
                continue
            except OSError as exc:
                return f"Could not inspect generated project guidance: {exc}"
            if (conflict_info.st_dev, conflict_info.st_ino) == self.created_file_id:
                continue
            return f"Conflicting project guidance appeared during initialization: {conflict}"
        return None


def start_rpc_prompt_command(
    command: PromptCommand | InitCommand | ProcessWakeCommand,
    *,
    agent: CodingSession,
    sessions: JsonlSessionStore,
    session_state: _RpcSessionState,
    task_group: TaskGroup,
    send: MemoryObjectSendStream[_RpcControlEvent],
    trust_gate: RpcTrustResolver,
    write_event: RpcEventWriter,
    render_events: RpcEventRenderer,
    tool_context: ToolContext | None = None,
    tool_context_factory: Callable[[], ToolContext] | None = None,
    operation_instructions: str | None = None,
    operation_tool_names: frozenset[str] | None = None,
    event_observer: Callable[[WispEvent], None] | None = None,
    completion_error: Callable[[], str | None] | None = None,
    running_command_factory: RunningCommandFactory = _RpcRunningCommand,
    command_completed_factory: CommandCompletedFactory = _RpcCommandCompleted,
    after_run: Callable[[], Awaitable[str | None]] | None = None,
    tools_ready: Callable[[], Awaitable[None]] | None = None,
    auto_session_title: bool = False,
) -> tuple[_RpcRunningCommand, JsonlSession]:
    lifecycle = RpcCommandLifecycle.for_command(command, write_event=write_event)
    command_type = command.type
    command_id = lifecycle.command_id
    # A wake run's prompt is the process notices alone, which the session adds.
    if isinstance(command, PromptCommand):
        prompt = command.prompt
    elif isinstance(command, InitCommand):
        prompt = "/init"
    else:
        prompt = ""
    encoded_images = (command.images or ()) if isinstance(command, PromptCommand) else ()
    saved_session_id = command.saved_session_id if isinstance(command, PromptCommand) else None

    selected_session = session_state.session or sessions.create()
    title_callback = None
    if (
        auto_session_title
        and isinstance(command, PromptCommand)
        and (session_state.session is None or session_state.awaiting_first_prompt)
    ):
        title_callback = partial(
            start_session_title, task_group, send, agent, selected_session, prompt
        )
    cancel_scope = anyio.CancelScope()
    task_group.start_soon(
        run_rpc_prompt_command,
        agent,
        selected_session,
        session_state.history,
        session_state.entry_count,
        prompt,
        command_id,
        command_type,
        cancel_scope,
        send.clone(),
        trust_gate,
        write_event,
        render_events,
        command_completed_factory,
        tool_context,
        tool_context_factory,
        operation_instructions,
        operation_tool_names,
        event_observer,
        completion_error,
        after_run,
        encoded_images,
        tools_ready,
        saved_session_id,
        title_callback,
    )
    return (
        running_command_factory(
            command_id=command_id,
            command_type=command_type,
            cancel_scope=cancel_scope,
        ),
        selected_session,
    )


def start_rpc_init_command(
    command: InitCommand,
    *,
    agent: CodingSession,
    sessions: JsonlSessionStore,
    session_state: _RpcSessionState,
    task_group: TaskGroup,
    send: MemoryObjectSendStream[_RpcControlEvent],
    trust_gate: RpcTrustResolver,
    write_event: RpcEventWriter,
    render_events: RpcEventRenderer,
    running_command_factory: RunningCommandFactory = _RpcRunningCommand,
    command_completed_factory: CommandCompletedFactory = _RpcCommandCompleted,
    tools_ready: Callable[[], Awaitable[None]] | None = None,
) -> tuple[_RpcRunningCommand | None, JsonlSession | None]:
    try:
        instructions, target = _project_init_request(agent)
    except ValueError as exc:
        lifecycle = RpcCommandLifecycle.for_command(command, write_event=write_event)
        lifecycle.fail(str(exc))
        return None, session_state.session
    receipt = CreateOnlyWriteReceipt()
    completion = _ProjectInitCompletion(
        target,
        conflicting_paths=(target.with_name("AGENTS.MD"),),
        receipt=receipt,
    )
    return start_rpc_prompt_command(
        command,
        agent=agent,
        sessions=sessions,
        session_state=session_state,
        task_group=task_group,
        send=send,
        trust_gate=trust_gate,
        write_event=write_event,
        render_events=render_events,
        tool_context_factory=partial(
            _project_init_tool_context,
            agent,
            target,
            receipt,
        ),
        operation_instructions=instructions,
        operation_tool_names=_PROJECT_INIT_TOOL_NAMES,
        event_observer=completion.observe,
        completion_error=completion.error,
        running_command_factory=running_command_factory,
        command_completed_factory=command_completed_factory,
        tools_ready=tools_ready,
    )


def start_rpc_compact_command(
    command: CompactCommand,
    *,
    agent: CodingSession,
    session_state: _RpcSessionState,
    task_group: TaskGroup,
    send: MemoryObjectSendStream[_RpcControlEvent],
    trust_gate: RpcTrustResolver,
    write_event: RpcEventWriter,
    render_events: RpcEventRenderer,
    running_command_factory: RunningCommandFactory = _RpcRunningCommand,
    command_completed_factory: CommandCompletedFactory = _RpcCommandCompleted,
    tools_ready: Callable[[], Awaitable[None]] | None = None,
) -> _RpcRunningCommand | None:
    lifecycle = RpcCommandLifecycle.for_command(command, write_event=write_event)
    command_id = lifecycle.command_id
    instructions = (
        command.instructions.strip() or None if command.instructions is not None else None
    )

    session = session_state.session
    if session is None or not session.path.is_file():
        lifecycle.fail("RPC compact command requires an existing persisted session")
        return None

    cancel_scope = anyio.CancelScope()
    task_group.start_soon(
        run_rpc_compact_command,
        agent,
        session,
        session_state.history,
        session_state.entry_count,
        instructions,
        command_id,
        cancel_scope,
        send.clone(),
        trust_gate,
        write_event,
        render_events,
        command_completed_factory,
        tools_ready,
    )
    return running_command_factory(
        command_id=command_id,
        command_type="compact",
        cancel_scope=cancel_scope,
    )


def start_rpc_session_stats_command(
    command: GetSessionStatsCommand,
    *,
    agent: CodingSession,
    session_state: _RpcSessionState,
    task_group: TaskGroup,
    send: MemoryObjectSendStream[_RpcControlEvent],
    write_event: RpcEventWriter,
    running_command_factory: RunningCommandFactory = _RpcRunningCommand,
    command_completed_factory: CommandCompletedFactory = _RpcCommandCompleted,
) -> _RpcRunningCommand:
    lifecycle = RpcCommandLifecycle.for_command(command, write_event=write_event)
    command_id = lifecycle.command_id

    cancel_scope = anyio.CancelScope()
    task_group.start_soon(
        run_rpc_session_stats_command,
        agent,
        session_state.session,
        session_state.entry_count,
        command_id,
        cancel_scope,
        send.clone(),
        write_event,
        command_completed_factory,
    )
    return running_command_factory(
        command_id=command_id,
        command_type="get_session_stats",
        cancel_scope=cancel_scope,
    )


async def run_rpc_session_stats_command(
    agent: CodingSession,
    session: JsonlSession | None,
    entry_count: int,
    command_id: str,
    cancel_scope: anyio.CancelScope,
    send: MemoryObjectSendStream[_RpcControlEvent],
    write_event: RpcEventWriter,
    command_completed_factory: CommandCompletedFactory = _RpcCommandCompleted,
) -> None:
    ok = False
    error: str | None = None
    refreshed_history: tuple[Message, ...] | None = None
    refreshed_entry_count = entry_count
    try:
        with cancel_scope:
            stats = await agent.get_session_stats(session)
            if session is not None:
                refreshed_entry_count, refreshed_history = await _run_abandonable_session_read(
                    updated_rpc_session_state,
                    session,
                    (),
                    entry_count,
                )
            write_event(SessionStatsReported(command_id=command_id, stats=stats))
            ok = True
        if cancel_scope.cancel_called:
            error = "RPC get_session_stats command cancelled"
    except BaseException as exc:
        if isinstance(exc, anyio.get_cancelled_exc_class()):
            error = "RPC get_session_stats command cancelled"
        else:
            error = str(exc)
    finally:
        write_event(
            RpcCommandFinished(
                command_id=command_id,
                command_type="get_session_stats",
                ok=ok,
                error=error,
            )
        )
        await send.send(
            command_completed_factory(
                command_id=command_id,
                command_type="get_session_stats",
                ok=ok,
                history=refreshed_history,
                entry_count=refreshed_entry_count,
            )
        )
        await send.aclose()


async def run_rpc_prompt_command(
    agent: CodingSession,
    session: JsonlSession,
    committed_history: tuple[Message, ...],
    entry_start: int,
    prompt: str,
    command_id: str,
    command_type: str,
    cancel_scope: anyio.CancelScope,
    send: MemoryObjectSendStream[_RpcControlEvent],
    trust_gate: RpcTrustResolver,
    write_event: RpcEventWriter,
    render_events: RpcEventRenderer,
    command_completed_factory: CommandCompletedFactory = _RpcCommandCompleted,
    tool_context: ToolContext | None = None,
    tool_context_factory: Callable[[], ToolContext] | None = None,
    operation_instructions: str | None = None,
    operation_tool_names: frozenset[str] | None = None,
    event_observer: Callable[[WispEvent], None] | None = None,
    completion_error: Callable[[], str | None] | None = None,
    after_run: Callable[[], Awaitable[str | None]] | None = None,
    encoded_images: tuple[str | ImagePart, ...] = (),
    tools_ready: Callable[[], Awaitable[None]] | None = None,
    saved_session_id: str | None = None,
    title_callback: Callable[[str], None] | None = None,
) -> None:
    error: str | None = None
    exchange = FirstExchange()
    run_entry_start = entry_start
    run_active_leaf_id: str | None = None
    run_start_captured = False

    async def mark_prompt_ready() -> None:
        with anyio.CancelScope(shield=True):
            await send.send(_RpcPromptReady(command_id=command_id))

    async def publish_live(event: WispEvent) -> None:
        # Rendered like the run's own events, so it takes the same output lock and
        # waits for the same client; it falls between the run's events, never inside.
        async def single_event() -> AsyncIterator[WispEvent]:
            yield event

        await render_events(single_event())

    async def track_run_start(events: AsyncIterator[WispEvent]) -> AsyncIterator[WispEvent]:
        nonlocal run_active_leaf_id, run_entry_start, run_start_captured
        async for event in events:
            exchange.observe(event)
            if event_observer is not None:
                event_observer(event)
            if isinstance(event, AgentStarted):
                run_entry_start, run_active_leaf_id = await anyio.to_thread.run_sync(
                    rpc_session_run_start,
                    session,
                    entry_start,
                    abandon_on_cancel=True,
                )
                run_start_captured = True
                yield event
                continue
            yield event

    with cancel_scope:
        try:
            if tools_ready is not None:
                # MCP servers may still be connecting after startup. The run waits
                # here, where cancelling the command still ends it, because its
                # tools cannot change once it has begun.
                await tools_ready()
            # Reject a bad attachment before the run records anything. Prompts
            # without images skip the worker thread, keeping their event timing.
            images = (
                await anyio.to_thread.run_sync(
                    partial(decode_rpc_images, encoded_images, session=session)
                )
                if encoded_images
                else ()
            )
            agent.trusted = await trust_gate.resolve()
            operation_context = (
                tool_context_factory() if tool_context_factory is not None else tool_context
            )
            # Tools may run outside the session folder (/init works from the project
            # root), so report where this run's commands run before any tool row.
            write_event(await rpc_workspace_report((operation_context or agent.tool_context).cwd))
            agent_events = (
                agent.run(
                    prompt,
                    images=images,
                    session=session,
                    history=committed_history,
                    operation_id=command_id,
                    operation_instructions=operation_instructions,
                    operation_tool_names=operation_tool_names,
                    operation_ready=mark_prompt_ready,
                    live_event_sink=publish_live,
                    process_wake=command_type == "process_wake",
                    saved_session_id=saved_session_id,
                )
                if operation_context is None
                else agent.run(
                    prompt,
                    images=images,
                    session=session,
                    history=committed_history,
                    operation_id=command_id,
                    tool_context=operation_context,
                    operation_instructions=operation_instructions,
                    operation_tool_names=operation_tool_names,
                    operation_ready=mark_prompt_ready,
                    live_event_sink=publish_live,
                    process_wake=command_type == "process_wake",
                    saved_session_id=saved_session_id,
                )
            )
            await render_events(track_run_start(agent_events))
            if completion_error is not None:
                error = await anyio.to_thread.run_sync(completion_error)
        except RpcOutputAlreadyReportedError as exc:
            error = str(exc)
        except anyio.get_cancelled_exc_class():
            error = f"RPC command cancelled: {command_id}"
        except Exception as exc:  # noqa: BLE001 - command failures must not stop RPC
            error = str(exc)

    # Process-level BaseException values deliberately skip this terminal lifecycle and
    # continue unwinding the host. Ordinary failures always reach the coordinator below.
    cancelled = error is not None and error.startswith("RPC command cancelled:")
    if cancelled:
        crossed_completion_boundary = await _run_abandonable_session_read(
            rpc_has_durable_completion,
            session,
            run_entry_start,
            command_id,
        )
        if not crossed_completion_boundary and run_start_captured:
            rolled_back = await session.restore_active_leaf_for_operation(
                run_entry_start,
                run_active_leaf_id,
                operation_id=command_id,
            )
            if rolled_back:
                # The prompt left the branch, so its process notices never reached
                # the model for good; the next prompt carries them instead.
                agent.restore_process_notices(command_id)
            if not rolled_back and session.path.is_file():
                entries = await _run_abandonable_session_read(session.read_entries)
                if any(entry.operation_id == command_id for entry in entries[run_entry_start:]):
                    error = (
                        f"RPC command cancelled: {command_id}; prompt entries were retained "
                        "because another writer appended to the session"
                    )
    if after_run is not None:
        # The run has ended and the prompt still holds the coordinator, so work
        # that must not overlap a run (restarting MCP servers) happens here.
        with anyio.CancelScope(shield=True):
            try:
                after_run_error = await after_run()
            except Exception as exc:  # noqa: BLE001 - the prompt must still finish
                after_run_error = f"Work after the run failed: {type(exc).__name__}"
        if after_run_error is not None:
            write_event(ErrorEvent(message=after_run_error))
    try:
        entry_count, updated_history = await _run_abandonable_session_read(
            updated_rpc_session_state,
            session,
            committed_history,
            entry_start,
        )
    except Exception as exc:  # noqa: BLE001 - preserve a usable RPC coordinator
        entry_count = entry_start
        updated_history = committed_history
        if error is None:
            error = str(exc)
    # A run may have switched branches; report the current one before it finishes.
    workspace = await rpc_workspace_report(agent.tool_context.cwd)
    async with send:
        if cancelled:
            assert error is not None
            write_event(ErrorEvent(message=error))
        write_event(workspace)
        if title_callback is not None and exchange.reply is not None:
            title_callback(exchange.reply)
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
                history=updated_history,
                entry_count=entry_count,
                exchange_completed=exchange.reply is not None and command_type == "prompt",
            )
        )


async def run_rpc_compact_command(
    agent: CodingSession,
    session: JsonlSession,
    committed_history: tuple[Message, ...],
    entry_start: int,
    instructions: str | None,
    command_id: str,
    cancel_scope: anyio.CancelScope,
    send: MemoryObjectSendStream[_RpcControlEvent],
    trust_gate: RpcTrustResolver,
    write_event: RpcEventWriter,
    render_events: RpcEventRenderer,
    command_completed_factory: CommandCompletedFactory = _RpcCommandCompleted,
    tools_ready: Callable[[], Awaitable[None]] | None = None,
) -> None:
    error: str | None = None
    error_rendered = False

    async def track_errors(events: AsyncIterator[WispEvent]) -> AsyncIterator[WispEvent]:
        nonlocal error_rendered
        async for event in events:
            if isinstance(event, ErrorEvent):
                error_rendered = True
            yield event

    try:
        with cancel_scope:
            try:
                if tools_ready is not None:
                    # Compaction sends no tools, but it holds the session, and the
                    # startup MCP connect cannot hand a busy session its tools.
                    await tools_ready()
                agent.trusted = await trust_gate.resolve()
                await render_events(track_errors(agent.compact(session, instructions=instructions)))
            except RpcOutputAlreadyReportedError as exc:
                error = str(exc)
                error_rendered = True
            except anyio.get_cancelled_exc_class():
                error = f"RPC command cancelled: {command_id}"
            except Exception as exc:  # noqa: BLE001 - command failures must not stop RPC
                error = str(exc)
    finally:
        try:
            entry_count, updated_history = await _run_abandonable_session_read(
                updated_rpc_session_state,
                session,
                committed_history,
                entry_start,
            )
        except Exception as exc:  # noqa: BLE001 - preserve a usable RPC coordinator
            entry_count = entry_start
            updated_history = committed_history
            if error is None:
                error = str(exc)
        async with send:
            if error is not None and not error_rendered:
                write_event(ErrorEvent(message=error))
            write_event(
                RpcCommandFinished(
                    command_id=command_id,
                    command_type="compact",
                    ok=error is None,
                    error=error,
                )
            )
            await send.send(
                command_completed_factory(
                    command_id=command_id,
                    command_type="compact",
                    ok=error is None,
                    history=updated_history,
                    entry_count=entry_count,
                )
            )


def updated_rpc_history(
    session: JsonlSession,
    committed_history: tuple[Message, ...],
    entry_start: int,
) -> tuple[Message, ...]:
    return updated_rpc_session_state(session, committed_history, entry_start)[1]


def rpc_session_entry_count(session: JsonlSession, fallback: int) -> int:
    if not session.path.is_file():
        return fallback
    return len(session.read_entries())


def rpc_session_run_start(
    session: JsonlSession,
    fallback: int,
) -> tuple[int, str | None]:
    """Snapshot the audit offset and active leaf before a prompt starts writing."""

    if not session.path.is_file():
        return fallback, None
    entries = session.read_entries()
    return len(entries), resolve_session_tree(entries).active_leaf_id


def rpc_has_durable_completion(
    session: JsonlSession,
    entry_start: int,
    operation_id: str,
) -> bool:
    if not session.path.is_file():
        return False
    for entry in session.read_entries()[entry_start:]:
        if entry.operation_id != operation_id:
            continue
        if not isinstance(entry, MessageSessionEntry):
            continue
        message = entry.message
        if message.role == "assistant" and message.finish_reason is not None:
            return True
        if message.role == "tool" and message.tool_call_id is not None:
            return True
    return False
