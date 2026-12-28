"""Read-only session pagination for the RPC frontend."""

from __future__ import annotations

import json
import os
import time
from collections.abc import AsyncIterator, Awaitable, Callable
from contextlib import AbstractContextManager
from functools import partial
from pathlib import Path
from typing import TypeVar

import anyio
from anyio.abc import TaskGroup
from anyio.streams.memory import MemoryObjectSendStream
from typing_extensions import TypeAliasType

from wisp.events import (
    RpcCommandFinished,
    RpcMessagesReported,
    RpcSessionsReported,
    RpcSessionSummary,
    RpcSessionTreeNode,
    RpcSessionTreeReported,
    WispEvent,
)
from wisp.messages import Message
from wisp.rpc.commands import GetMessagesCommand, GetSessionsCommand, GetSessionTreeCommand
from wisp.rpc.coordinator import (
    _RpcCommandCompleted,
    _RpcControlEvent,
    _RpcRunningCommand,
    _RpcSessionState,
)
from wisp.rpc.framing import RpcFrameError, encode_rpc_frame, prepare_rpc_publication
from wisp.rpc.lifecycle import RpcCommandLifecycle, RpcEventWriter
from wisp.rpc.protocol import MAX_LIVE_RPC_FRAME_BYTES
from wisp.rpc.session.state import rpc_selected_session_state, updated_rpc_session_state
from wisp.sessions.jsonl import (
    JsonlSession,
    JsonlSessionStore,
    SessionError,
    SessionMessagePage,
    SessionSummary,
    SessionTreeNodeSummary,
    SessionTreePage,
)

T = TypeVar("T")

RpcEventRenderer = TypeAliasType(
    "RpcEventRenderer", Callable[[AsyncIterator[WispEvent]], Awaitable[None]]
)
RunningCommandFactory = TypeAliasType("RunningCommandFactory", Callable[..., _RpcRunningCommand])
CommandCompletedFactory = TypeAliasType(
    "CommandCompletedFactory", Callable[..., _RpcCommandCompleted]
)


async def _run_abandonable_session_read(func: Callable[..., T], *args: object) -> T:
    return await anyio.to_thread.run_sync(func, *args, abandon_on_cancel=True)


def _record_hydration_profile(stage: str, started: float, count: int) -> None:
    """Record an opt-in, content-free session read timing for local benchmarks.

    Args:
        stage (str): Name of the measured handoff stage.
        started (float): ``perf_counter`` value before the measured work.
        count (int): Number of messages in the page.
    """
    directory = os.environ.get("WISP_HYDRATION_PROFILE_DIR")
    if directory is None:
        return
    record = {
        "stage": stage,
        "duration_ms": (time.perf_counter() - started) * 1_000,
        "count": count,
        "pid": os.getpid(),
    }
    try:
        with (Path(directory) / f"python-{os.getpid()}.jsonl").open(
            "a", encoding="utf-8"
        ) as output:
            output.write(json.dumps(record, separators=(",", ":")) + "\n")
    except OSError:
        pass


def start_rpc_messages_command(
    command: GetMessagesCommand,
    *,
    provided_fields: frozenset[str],
    sessions: JsonlSessionStore,
    session_state: _RpcSessionState,
    task_group: TaskGroup,
    send: MemoryObjectSendStream[_RpcControlEvent],
    write_event: RpcEventWriter,
    render_events: RpcEventRenderer,
    max_frame_bytes: int | None,
    running_command_factory: RunningCommandFactory = _RpcRunningCommand,
    command_completed_factory: CommandCompletedFactory = _RpcCommandCompleted,
) -> _RpcRunningCommand | None:
    lifecycle = RpcCommandLifecycle.for_command(command, write_event=write_event)
    command_id = lifecycle.command_id
    if "stream_older" in provided_fields and command.stream_older is None:
        lifecycle.fail("RPC get_messages stream_older must be a boolean")
        return None
    if "entry_ids" in provided_fields and command.entry_ids is None:
        lifecycle.fail("RPC get_messages command field entry_ids must contain non-empty strings")
        return None
    if (
        "complete_structure" in provided_fields
        and command.complete_structure is None
        or "full_content" in provided_fields
        and command.full_content is None
    ):
        lifecycle.fail(
            "RPC get_messages complete_structure and full_content fields must be booleans"
        )
        return None

    cancel_scope = anyio.CancelScope()
    task_group.start_soon(
        run_rpc_messages_command,
        sessions,
        session_state.session,
        session_state.entry_count,
        command,
        render_events,
        max_frame_bytes if max_frame_bytes is not None else MAX_LIVE_RPC_FRAME_BYTES,
        command_id,
        cancel_scope,
        send.clone(),
        write_event,
        command_completed_factory,
    )
    return running_command_factory(
        command_id=command_id,
        command_type="get_messages",
        cancel_scope=cancel_scope,
        streams_history=command.stream_older is True,
    )


def start_rpc_sessions_command(
    command: GetSessionsCommand,
    *,
    sessions: JsonlSessionStore,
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
        run_rpc_sessions_command,
        sessions,
        session_state.session,
        session_state.entry_count,
        command.limit,
        command_id,
        cancel_scope,
        send.clone(),
        write_event,
        command_completed_factory,
        command.query or "",
        command.cursor,
        command.read_only is True,
        session_state.name,
    )
    return running_command_factory(
        command_id=command_id,
        command_type="get_sessions",
        cancel_scope=cancel_scope,
    )


def start_rpc_session_tree_command(
    command: GetSessionTreeCommand,
    *,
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
        run_rpc_session_tree_command,
        session_state.session,
        session_state.entry_count,
        command,
        command_id,
        cancel_scope,
        send.clone(),
        write_event,
        command_completed_factory,
    )
    return running_command_factory(
        command_id=command_id,
        command_type="get_session_tree",
        cancel_scope=cancel_scope,
    )


async def run_rpc_messages_command(
    sessions: JsonlSessionStore,
    selected_session: JsonlSession | None,
    selected_entry_count: int,
    command: GetMessagesCommand,
    render_events: RpcEventRenderer,
    max_frame_bytes: int,
    command_id: str,
    cancel_scope: anyio.CancelScope,
    send: MemoryObjectSendStream[_RpcControlEvent],
    write_event: RpcEventWriter,
    command_completed_factory: CommandCompletedFactory = _RpcCommandCompleted,
) -> None:
    ok = False
    error: str | None = None
    refreshed_history: tuple[Message, ...] | None = None
    refreshed_entry_count = selected_entry_count
    try:
        with cancel_scope:
            read_started = time.perf_counter()
            session_id = command.session_id
            selected_read = session_id is None
            if session_id is None or (
                selected_session is not None and session_id == selected_session.session_id
            ):
                session = selected_session
            else:
                session = await _run_abandonable_session_read(sessions.load, session_id)

            if command.stream_older:
                if session is None or command.before_entry_id is None:
                    raise SessionError("Missing history stream session or cursor")
                await _stream_older_messages(
                    session,
                    command_id,
                    command.before_entry_id,
                    command.limit,
                    render_events,
                    max_frame_bytes,
                )
                ok = True
                return

            page = await _read_message_page(session, command)
            _record_hydration_profile("python.page_read", read_started, len(page.messages))

            if selected_read and session is not None:
                refresh_started = time.perf_counter()
                refreshed_entry_count, refreshed_history = await _run_abandonable_session_read(
                    updated_rpc_session_state,
                    session,
                    (),
                    selected_entry_count,
                )
                _record_hydration_profile(
                    "python.session_refresh", refresh_started, refreshed_entry_count
                )
            if cancel_scope.cancel_called:
                error = "RPC get_messages command cancelled"
                refreshed_history = None
                refreshed_entry_count = selected_entry_count
            else:
                report = _message_report(command_id, page)
                publish_started = time.perf_counter()
                _write_messages_page(
                    report,
                    write_event=write_event,
                    forward=command.after_entry_id is not None,
                    exact=bool(command.entry_ids),
                    max_frame_bytes=max_frame_bytes,
                )
                _record_hydration_profile(
                    "python.page_publish", publish_started, len(page.messages)
                )
                ok = True
        if cancel_scope.cancel_called and error is None:
            error = "RPC get_messages command cancelled"
    except BaseException as exc:
        if isinstance(exc, anyio.get_cancelled_exc_class()):
            error = "RPC get_messages command cancelled"
        else:
            error = str(exc)
    finally:
        write_event(
            RpcCommandFinished(
                command_id=command_id,
                command_type="get_messages",
                ok=ok,
                error=error,
            )
        )
        await send.send(
            command_completed_factory(
                command_id=command_id,
                command_type="get_messages",
                ok=ok,
                history=refreshed_history,
                entry_count=refreshed_entry_count,
            )
        )
        await send.aclose()


async def _read_message_page(
    session: JsonlSession | None, command: GetMessagesCommand
) -> SessionMessagePage:
    if session is None or not session.path.is_file():
        return SessionMessagePage(
            session_id=session.session_id if session else None,
            path=session.path if session else None,
            active_leaf_id=None,
            messages=(),
            truncated=False,
            next_before_entry_id=None,
        )
    return await _run_abandonable_session_read(
        partial(
            session.read_message_page,
            limit=command.limit,
            before_entry_id=command.before_entry_id,
            after_entry_id=command.after_entry_id,
            entry_ids=command.entry_ids or (),
            complete_structure=command.complete_structure is True,
            full_content=command.full_content is True,
        )
    )


def _message_report(
    command_id: str, page: SessionMessagePage, *, stream_before_entry_id: str | None = None
) -> RpcMessagesReported:
    return RpcMessagesReported(
        command_id=command_id,
        session_id=page.session_id,
        session_path=page.path,
        session_name=page.session_name,
        active_leaf_id=page.active_leaf_id,
        messages=page.messages,
        truncated=page.truncated,
        stream_before_entry_id=stream_before_entry_id,
        next_before_entry_id=page.next_before_entry_id,
        next_after_entry_id=page.next_after_entry_id,
    )


async def _stream_older_messages(
    session: JsonlSession,
    command_id: str,
    cursor: str,
    limit: int,
    render_events: RpcEventRenderer,
    max_frame_bytes: int,
) -> None:
    leaf: str | None = None
    page_limit = limit
    while True:
        started = time.perf_counter()
        page = await _run_abandonable_session_read(
            partial(
                session.read_message_page,
                limit=page_limit,
                before_entry_id=cursor,
                complete_structure=True,
            )
        )
        _record_hydration_profile("python.page_read", started, len(page.messages))
        if (
            not page.messages
            or page.active_leaf_id is None
            or (leaf is not None and page.active_leaf_id != leaf)
        ):
            raise SessionError("Session history changed during streaming")
        leaf = page.active_leaf_id
        started = time.perf_counter()
        report, publication = _fit_messages_page(
            _message_report(command_id, page, stream_before_entry_id=cursor),
            forward=False,
            exact=False,
            max_frame_bytes=max_frame_bytes,
        )
        # Await this frame's actual write. No other page is queued behind a slow reader.
        with publication as frame_bytes:
            await render_events(_single_report(report))
        await anyio.lowlevel.checkpoint_if_cancelled()
        _record_hydration_profile("python.page_publish", started, len(report.messages))
        if report.next_before_entry_id is None:
            return
        # Fitting can defer whole rows. Resume at the boundary that reached the wire.
        cursor = report.next_before_entry_id
        # Estimate the next read from the fitted frame, recovering to the requested
        # limit when rows shrink. Each frame still passes the exact byte check.
        page_limit = min(limit, len(report.messages) * max_frame_bytes // frame_bytes)
        del page, report


async def _single_report(report: RpcMessagesReported) -> AsyncIterator[WispEvent]:
    yield report


def _write_messages_page(
    report: RpcMessagesReported,
    *,
    write_event: RpcEventWriter,
    forward: bool,
    exact: bool,
    max_frame_bytes: int = MAX_LIVE_RPC_FRAME_BYTES,
) -> None:
    report, publication = _fit_messages_page(
        report,
        forward=forward,
        exact=exact,
        max_frame_bytes=max_frame_bytes,
    )
    with publication:
        write_event(report)


def _fit_messages_page(
    report: RpcMessagesReported,
    *,
    forward: bool,
    exact: bool,
    max_frame_bytes: int,
) -> tuple[RpcMessagesReported, AbstractContextManager[int]]:
    """Fit a history transfer to the transport by deferring whole messages.

    Args:
        report (RpcMessagesReported): Unclipped messages in chronological order.
        forward (bool): Whether the request traverses toward newer messages.
        exact (bool): Whether every requested entry must be returned together.
        max_frame_bytes (int): Transport ceiling for a serialized report.

    Returns:
        The fitted report and its pre-serialized publication context.

    Raises:
        RpcFrameError: An exact lookup or single message exceeds the frame limit.
    """
    while True:
        try:
            return report, prepare_rpc_publication(report, max_frame_bytes=max_frame_bytes)
        except RpcFrameError:
            if exact or len(report.messages) <= 1:
                raise
            count = max(len(report.messages) // 2, 1)
            messages = report.messages[:count] if forward else report.messages[-count:]
            report = report.model_copy(
                update={
                    "messages": messages,
                    "truncated": True,
                    "next_after_entry_id": messages[-1].entry_id if forward else None,
                    "next_before_entry_id": None if forward else messages[0].entry_id,
                }
            )


def _session_catalog_report(
    sessions: JsonlSessionStore,
    *,
    limit: int,
    query: str,
    cursor: str | None,
    command_id: str,
    selected_session: JsonlSession | None,
    selected_session_name: str | None,
    check_cancelled: Callable[[], None] = lambda: None,
    max_frame_bytes: int = MAX_LIVE_RPC_FRAME_BYTES,
    read_only: bool = False,
) -> RpcSessionsReported:
    """Fit a catalog report, recomputing cursors at the actual page boundary.

    Args:
        sessions (JsonlSessionStore): Authoritative session store.
        limit (int): Requested maximum page size.
        query (str): Literal search query.
        cursor (str | None): Requested page boundary.
        command_id (str): Request correlation ID.
        selected_session (JsonlSession | None): Current session, independent of filtering.
        selected_session_name (str | None): Current display name.
        check_cancelled (Callable): Cooperative scan cancellation callback.
        max_frame_bytes (int): Maximum encoded report size.
        read_only (bool): List without repairing files or creating lock sidecars.

    Returns:
        RpcSessionsReported: A transport-safe page with truthful cursors.

    Raises:
        RpcFrameError: Even a single summary or empty report cannot fit.
        SessionError: The catalog is stale or unreadable.
    """
    while True:
        page = sessions.catalog_page(
            limit=limit,
            query=query,
            cursor=cursor,
            check_cancelled=check_cancelled,
            read_only=read_only,
        )
        report = RpcSessionsReported(
            command_id=command_id,
            sessions=tuple(_rpc_session_summary(item) for item in page.sessions),
            query=page.query,
            next_cursor=page.next_cursor,
            previous_cursor=page.previous_cursor,
            selected_session_id=selected_session.session_id if selected_session else None,
            selected_session_path=selected_session.path if selected_session else None,
            selected_session_name=selected_session_name,
        )
        try:
            encode_rpc_frame(report, max_frame_bytes=max_frame_bytes)
            return report
        except RpcFrameError:
            if len(page.sessions) <= 1:
                raise
            limit = max(1, len(page.sessions) // 2)


async def run_rpc_sessions_command(
    sessions: JsonlSessionStore,
    selected_session: JsonlSession | None,
    selected_entry_count: int,
    limit: int,
    command_id: str,
    cancel_scope: anyio.CancelScope,
    send: MemoryObjectSendStream[_RpcControlEvent],
    write_event: RpcEventWriter,
    command_completed_factory: CommandCompletedFactory = _RpcCommandCompleted,
    query: str = "",
    cursor: str | None = None,
    read_only: bool = False,
    cached_selected_name: str | None = None,
) -> None:
    ok = False
    error: str | None = None
    try:
        with cancel_scope:
            selected_session_name = cached_selected_name
            if not read_only and selected_session is not None:
                selected_session_name = await _run_abandonable_session_read(
                    selected_session.read_name
                )
            if cancel_scope.cancel_called:
                error = "RPC get_sessions command cancelled"
            else:
                report = await _run_abandonable_session_read(
                    partial(
                        _session_catalog_report,
                        sessions,
                        limit=limit,
                        query=query,
                        cursor=cursor,
                        command_id=command_id,
                        selected_session=selected_session,
                        selected_session_name=selected_session_name,
                        check_cancelled=anyio.from_thread.check_cancelled,
                        read_only=read_only,
                    )
                )
                write_event(report)
                ok = True
        if cancel_scope.cancel_called and error is None:
            error = "RPC get_sessions command cancelled"
    except BaseException as exc:
        if isinstance(exc, anyio.get_cancelled_exc_class()):
            error = "RPC get_sessions command cancelled"
        else:
            error = str(exc)
    finally:
        write_event(
            RpcCommandFinished(
                command_id=command_id,
                command_type="get_sessions",
                ok=ok,
                error=error,
            )
        )
        await send.send(
            command_completed_factory(
                command_id=command_id,
                command_type="get_sessions",
                ok=ok,
                history=None,
                entry_count=selected_entry_count,
            )
        )
        await send.aclose()


async def run_rpc_session_tree_command(
    session: JsonlSession | None,
    selected_entry_count: int,
    command: GetSessionTreeCommand,
    command_id: str,
    cancel_scope: anyio.CancelScope,
    send: MemoryObjectSendStream[_RpcControlEvent],
    write_event: RpcEventWriter,
    command_completed_factory: CommandCompletedFactory = _RpcCommandCompleted,
) -> None:
    ok = False
    error: str | None = None
    refreshed_history: tuple[Message, ...] | None = None
    refreshed_entry_count = selected_entry_count
    try:
        with cancel_scope:
            if session is None:
                if command.after_entry_id is not None:
                    raise SessionError(f"Session tree cursor not found: {command.after_entry_id}")
                page = SessionTreePage(
                    session_id=None,
                    path=None,
                    active_leaf_id=None,
                    total_node_count=0,
                    nodes=(),
                    truncated=False,
                    next_after_entry_id=None,
                )
            else:
                page = await _run_abandonable_session_read(
                    partial(
                        session.read_tree_page,
                        limit=command.limit,
                        after_entry_id=command.after_entry_id,
                        view=command.view,
                    )
                )
                if session.path.is_file():
                    (
                        refreshed_entry_count,
                        refreshed_history,
                        _,
                        _name,
                    ) = await _run_abandonable_session_read(
                        rpc_selected_session_state,
                        session,
                    )
            if cancel_scope.cancel_called:
                error = "RPC get_session_tree command cancelled"
                refreshed_history = None
                refreshed_entry_count = selected_entry_count
            else:
                write_event(
                    RpcSessionTreeReported(
                        command_id=command_id,
                        session_id=page.session_id,
                        session_path=page.path,
                        active_leaf_id=page.active_leaf_id,
                        total_node_count=page.total_node_count,
                        nodes=tuple(_rpc_session_tree_node(node) for node in page.nodes),
                        truncated=page.truncated,
                        next_after_entry_id=page.next_after_entry_id,
                    )
                )
                ok = True
        if cancel_scope.cancel_called and error is None:
            error = "RPC get_session_tree command cancelled"
    except BaseException as exc:
        if isinstance(exc, anyio.get_cancelled_exc_class()):
            error = "RPC get_session_tree command cancelled"
        else:
            error = str(exc)
    finally:
        write_event(
            RpcCommandFinished(
                command_id=command_id,
                command_type="get_session_tree",
                ok=ok,
                error=error,
            )
        )
        await send.send(
            command_completed_factory(
                command_id=command_id,
                command_type="get_session_tree",
                ok=ok,
                history=refreshed_history,
                entry_count=refreshed_entry_count,
            )
        )
        await send.aclose()


def _rpc_session_summary(summary: SessionSummary) -> RpcSessionSummary:
    return RpcSessionSummary(
        session_id=summary.session_id,
        session_path=summary.path,
        updated_at=summary.updated_at,
        entry_count=summary.entry_count,
        active_leaf_id=summary.active_leaf_id,
        name=summary.name,
    )


def _rpc_session_tree_node(summary: SessionTreeNodeSummary) -> RpcSessionTreeNode:
    return RpcSessionTreeNode(
        entry_id=summary.entry_id,
        parent_id=summary.parent_id,
        operation_id=summary.operation_id,
        created_at=summary.created_at,
        kind=summary.kind,
        role=summary.role,
        preview=summary.preview,
        preview_truncated=summary.preview_truncated,
    )
