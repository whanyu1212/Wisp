"""Bounded read models projected from persisted session entries.

Message pages and tree pages are what frontends and the RPC host consume
instead of full transcripts. Every projection here clips content to fixed
byte budgets so a large session cannot produce an unbounded response.
"""

from __future__ import annotations

import json
from collections.abc import Iterable, Mapping, Sequence
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path
from typing import Literal

from pydantic import TypeAdapter, ValidationError
from typing_extensions import TypeAliasType

from wisp.events import (
    AgentCompleted,
    JsonObject,
    NestedToolCall,
    RpcMessageSnapshot,
    RpcMessageToolResultSnapshot,
    RpcSkillInvocationSnapshot,
    SessionDirectoryChanged,
    ToolApprovalResolved,
    ToolApprovalReviewed,
    ToolCallSnapshot,
    WebSearchPerformed,
    WebSearchSource,
)
from wisp.messages import Role
from wisp.sessions.entries import (
    CompactionSessionEntry,
    EventSessionEntry,
    MessageSessionEntry,
    SessionEntry,
    SessionTreeEntry,
    ToolResultPresentationSnapshot,
)
from wisp.sessions.errors import SessionError
from wisp.sessions.replay import SessionTreeState, resolve_session_tree
from wisp.skills.models import SkillInvocationEvidence

DEFAULT_SESSION_MESSAGE_PAGE_LIMIT = 200
MAX_SESSION_MESSAGE_PAGE_LIMIT = 500
DEFAULT_SESSION_TREE_PAGE_LIMIT = 200
MAX_SESSION_TREE_PAGE_LIMIT = 500
SessionTreeView = TypeAliasType("SessionTreeView", Literal["tree", "prompts"])
SESSION_TREE_PREVIEW_BYTE_LIMIT = 512
MESSAGE_CONTENT_BYTE_LIMIT = 64 * 1024
TOOL_ARGUMENTS_BYTE_LIMIT = 64 * 1024
MESSAGE_TOOL_CALL_LIMIT = 16
MESSAGE_PAGE_TEXT_BYTE_LIMIT = 512 * 1024
# The most of a codemode script's title a clipped call keeps.
SCRIPT_TITLE_BYTE_LIMIT = 256
# The codemode tool's name, as `wisp.tools.codemode.calls.CODEMODE` defines it; sessions sit
# below the tools package, which imports them.
_CODEMODE = "codemode"
_MESSAGE_SNAPSHOTS = TypeAdapter(tuple[RpcMessageSnapshot, ...])
_ARGUMENTS_ENCODER = json.JSONEncoder(ensure_ascii=False, separators=(",", ":"))


@dataclass(frozen=True, slots=True)
class SessionMessagePage:
    """Bounded active transcript page for frontend and RPC consumers."""

    session_id: str | None
    path: Path | None
    active_leaf_id: str | None
    messages: tuple[RpcMessageSnapshot, ...]
    truncated: bool
    next_before_entry_id: str | None
    next_after_entry_id: str | None = None
    session_name: str | None = None


@dataclass(frozen=True, slots=True)
class MessagePageIndex:
    """Resolved active-path messages and their stable cursor positions."""

    active_leaf_id: str | None
    messages: tuple[MessageSessionEntry, ...]
    positions: dict[str, int]
    web_searches: dict[str, tuple[WebSearchPerformed, ...]]
    # A run's totals, keyed by the last message the run persisted.
    run_totals: dict[str, AgentCompleted]
    # The folder the moves after a message ended in, keyed by that message, when they
    # left the session somewhere other than where they started.
    moves: dict[str, Path]
    # Tool message entry IDs with a preceding automatic grant in the same run.
    auto_approved: frozenset[str]
    approval_notes: dict[str, str]
    session_name: str | None = None


@dataclass(frozen=True, slots=True)
class SessionTreeNodeSummary:
    """Bounded frontend-facing metadata for one persisted session tree node."""

    entry_id: str
    parent_id: str | None
    operation_id: str | None
    created_at: datetime
    kind: Literal["message", "event", "compaction"]
    role: Role | None
    preview: str
    preview_truncated: bool


@dataclass(frozen=True, slots=True)
class SessionTreePage:
    """One page of nodes from a selected session tree."""

    session_id: str | None
    path: Path | None
    active_leaf_id: str | None
    total_node_count: int
    nodes: tuple[SessionTreeNodeSummary, ...]
    truncated: bool
    next_after_entry_id: str | None


@dataclass(slots=True)
class _MessagePageTextBudget:
    remaining: int


def validate_message_page_limit(limit: int) -> None:
    if limit < 1:
        raise ValueError("message page limit must be at least 1")
    if limit > MAX_SESSION_MESSAGE_PAGE_LIMIT:
        raise ValueError(f"message page limit cannot exceed {MAX_SESSION_MESSAGE_PAGE_LIMIT}")


def message_page_index_from_entries(
    entries: Iterable[SessionEntry],
    *,
    conversation_only: bool = False,
    tree: SessionTreeState | None = None,
    session_name: str | None = None,
) -> MessagePageIndex:
    resolved_tree = resolve_session_tree(tuple(entries)) if tree is None else tree
    messages = tuple(
        entry for entry in resolved_tree.active_path if isinstance(entry, MessageSessionEntry)
    )
    if conversation_only:
        messages = tuple(
            entry
            for entry in messages
            if entry.message.role in ("user", "assistant") and entry.message.user_visible_content
        )
        return MessagePageIndex(
            active_leaf_id=resolved_tree.active_leaf_id,
            messages=messages,
            positions={entry.id: index for index, entry in enumerate(messages)},
            web_searches={},
            run_totals={},
            moves={},
            auto_approved=frozenset(),
            approval_notes={},
        )
    searches: dict[str, tuple[WebSearchPerformed, ...]] = {}
    pending: list[WebSearchPerformed] = []
    run_totals: dict[str, AgentCompleted] = {}
    # The folder before the first move after each message, and the folder the latest
    # one entered.
    move_spans: dict[str, tuple[Path, Path]] = {}
    # The latest message on the path, which a move after it follows.
    last_message: str | None = None
    # The run's latest message, which its `agent.completed` closes. A run that persisted
    # no message of its own (its prompt rolled back) must not claim an earlier run's.
    run_last_message: str | None = None
    operation_id: str | None = None
    auto_approved: set[str] = set()
    pending_auto: set[str] = set()
    pending_notes: dict[str, str] = {}
    approval_notes: dict[str, str] = {}
    # Searches precede their assistant completion on the active branch. Never
    # carry evidence from an interrupted response into a later run or message.
    for entry in resolved_tree.active_path:
        if entry.operation_id != operation_id:
            pending_auto.clear()
            pending_notes.clear()
            pending.clear()
            run_last_message = None
            operation_id = entry.operation_id
        if isinstance(entry, MessageSessionEntry):
            message = entry.message
            if message.role == "user":
                pending.clear()
                pending_auto.clear()
                pending_notes.clear()
            elif message.role == "assistant" and pending:
                searches[entry.id] = tuple(pending)
                pending.clear()
            elif message.role == "tool" and message.tool_call_id is not None:
                if message.tool_call_id in pending_notes:
                    approval_notes[entry.id] = pending_notes.pop(message.tool_call_id)
                if message.tool_call_id in pending_auto:
                    auto_approved.add(entry.id)
                    pending_auto.discard(message.tool_call_id)
            run_last_message = entry.id
            last_message = entry.id
            continue
        if not isinstance(entry, EventSessionEntry):
            continue
        event_type = entry.event.payload.get("type")
        if event_type in {"message.started", "turn.started"}:
            pending.clear()
        elif event_type == "tool.approval.reviewed":
            review = ToolApprovalReviewed.model_validate(entry.event.payload)
            pending_notes[review.call_id] = f"Command review ({review.verdict}): {review.reason}"[
                :500
            ]
        elif event_type == "tool.approval.resolved":
            decision = ToolApprovalResolved.model_validate(entry.event.payload)
            if decision.source == "auto" and decision.approved:
                pending_auto.add(decision.call_id)
                if decision.reason is not None:
                    pending_notes[decision.call_id] = decision.reason[:500]
        elif event_type == "session.directory_changed" and last_message is not None:
            move = _directory_move(entry.event.payload)
            if move is not None:
                started, _ = move_spans.get(last_message, move)
                move_spans[last_message] = (started, move[1])
        elif event_type == "web.search":
            if len(pending) < 32:
                pending.append(WebSearchPerformed.model_validate(entry.event.payload))
        elif event_type == "agent.completed" and run_last_message is not None:
            try:
                run_totals[run_last_message] = AgentCompleted.model_validate(entry.event.payload)
            except ValidationError:
                pass
            run_last_message = None
    return MessagePageIndex(
        active_leaf_id=resolved_tree.active_leaf_id,
        session_name=session_name,
        messages=messages,
        positions={entry.id: index for index, entry in enumerate(messages)},
        web_searches=searches,
        auto_approved=frozenset(auto_approved),
        approval_notes=approval_notes,
        run_totals=run_totals,
        # Moves that end where they started, such as a failed move into another project
        # and the move back saved after it, changed nothing to show.
        moves={
            message: entered
            for message, (started, entered) in move_spans.items()
            if entered != started
        },
    )


def _directory_move(payload: Mapping[str, object]) -> tuple[Path, Path] | None:
    """Return the folders a saved move left and entered, or None for one not shown.

    A record with no previous folder is a session's starting folder, saved before its
    first prompt, not a move.
    """

    try:
        change = SessionDirectoryChanged.model_validate(payload)
    except ValidationError:
        return None
    if change.previous_cwd is None:
        return None
    return change.previous_cwd, change.cwd


def message_page_from_index(
    index: MessagePageIndex,
    *,
    session_id: str,
    path: Path,
    limit: int,
    before_entry_id: str | None,
    after_entry_id: str | None,
    entry_ids: tuple[str, ...] = (),
    complete_structure: bool = False,
    full_content: bool = False,
    conversation_only: bool = False,
) -> SessionMessagePage:
    validate_message_page_limit(limit)
    if before_entry_id is not None and after_entry_id is not None:
        raise ValueError("message page cursors are mutually exclusive")
    if entry_ids and (before_entry_id is not None or after_entry_id is not None):
        raise ValueError("exact message entry IDs cannot be combined with page cursors")
    if full_content and not entry_ids:
        raise ValueError("full message content requires exact entry IDs")
    active_messages = index.messages
    if entry_ids:
        if len(entry_ids) > 16:
            raise ValueError("exact message entry lookup cannot exceed 16 entries")
        if len(set(entry_ids)) != len(entry_ids):
            raise ValueError("exact message entry IDs must be unique")
        if full_content and len(entry_ids) != 1:
            raise ValueError("full message content requires exactly one entry ID")
        missing = tuple(entry_id for entry_id in entry_ids if entry_id not in index.positions)
        if missing:
            raise SessionError(f"Session message entry not found on active path: {missing[0]}")
        positions = sorted(index.positions[entry_id] for entry_id in entry_ids)
        selected = tuple(active_messages[position] for position in positions)
        truncated = False
    elif after_entry_id is not None:
        cursor_index = index.positions.get(after_entry_id)
        if cursor_index is None:
            raise SessionError(f"Session message cursor not found: {after_entry_id}")
        start = cursor_index + 1
        truncated = start + limit < len(active_messages)
        selected = active_messages[start : start + limit]
    else:
        if before_entry_id is None:
            end = len(active_messages)
        else:
            cursor_index = index.positions.get(before_entry_id)
            if cursor_index is None:
                raise SessionError(f"Session message cursor not found: {before_entry_id}")
            end = cursor_index
        truncated = end > limit
        selected = active_messages[max(0, end - limit) : end]
    text_budget = (
        None
        if full_content or complete_structure
        else _MessagePageTextBudget(remaining=MESSAGE_PAGE_TEXT_BYTE_LIMIT)
    )
    # Only clipped previews spend a shared budget, newest messages first.
    ordered = selected if text_budget is None else reversed(selected)
    messages = _MESSAGE_SNAPSHOTS.validate_python(
        _message_snapshot_fields(entry, index, text_budget, conversation_only) for entry in ordered
    )
    return SessionMessagePage(
        session_id=session_id,
        path=path,
        session_name=index.session_name,
        active_leaf_id=index.active_leaf_id,
        messages=messages if text_budget is None else tuple(reversed(messages)),
        truncated=truncated,
        next_before_entry_id=(
            selected[0].id
            if not entry_ids and after_entry_id is None and truncated and selected
            else None
        ),
        next_after_entry_id=(
            selected[-1].id
            if not entry_ids and after_entry_id is not None and truncated and selected
            else None
        ),
    )


def _message_snapshot_fields(
    entry: MessageSessionEntry,
    index: MessagePageIndex,
    text_budget: _MessagePageTextBudget | None,
    conversation_only: bool,
) -> dict[str, object]:
    # Let the page validator fill absent defaults. The wire still carries every
    # field, but we need only construct and validate the fields this entry has.
    message = entry.message
    fields: dict[str, object] = {
        "entry_id": entry.id,
        "created_at": entry.created_at,
        "role": message.role,
    }
    if conversation_only:
        assert text_budget is not None
        fields["content"], fields["content_original_bytes"], fields["content_truncated"] = (
            _clip_text_with_budget(
                message.user_visible_content,
                limit=MESSAGE_CONTENT_BYTE_LIMIT,
                text_budget=text_budget,
            )
        )
        return fields

    # Budget order matters: skill evidence, prompt, result, approval, calls, then searches.
    if message.skill_invocation is not None:
        fields["skill_invocation"] = _rpc_skill_invocation_snapshot(
            message.skill_invocation, text_budget=text_budget
        )
    content = message.prompt_content
    if text_budget is None:
        original_bytes = len(content) if content.isascii() else len(content.encode("utf-8"))
        truncated = False
    else:
        content, original_bytes, truncated = _clip_text_with_budget(
            content, limit=MESSAGE_CONTENT_BYTE_LIMIT, text_budget=text_budget
        )
    fields["content"] = content
    fields["content_original_bytes"] = original_bytes

    if entry.tool_result is not None:
        fields["tool_result"], result_truncated = _rpc_tool_result_snapshot(
            entry.tool_result, text_budget=text_budget
        )
        truncated |= result_truncated
    if (note := index.approval_notes.get(entry.id)) is not None:
        if text_budget is not None:
            note, _, note_truncated = _clip_text_with_budget(
                note, limit=MESSAGE_CONTENT_BYTE_LIMIT, text_budget=text_budget
            )
            if note_truncated:
                note = None
                truncated = True
        fields["approval_note"] = note
    if truncated:
        fields["content_truncated"] = True
    if calls := message.tool_calls:
        selected = calls if text_budget is None else calls[:MESSAGE_TOOL_CALL_LIMIT]
        fields["tool_calls"] = [_tool_call_fields(call, text_budget) for call in selected]
        fields["tool_calls_original_count"] = len(calls)
        fields["tool_calls_truncated"] = len(calls) > len(selected)
    if searches := index.web_searches.get(entry.id):
        fields["web_searches"] = tuple(_bounded_search(search, text_budget) for search in searches)

    _add_message_metadata(fields, entry, index)
    return fields


def _add_message_metadata(
    fields: dict[str, object], entry: MessageSessionEntry, index: MessagePageIndex
) -> None:
    message = entry.message
    if entry.parent_id is not None:
        fields["parent_id"] = entry.parent_id
    if entry.operation_id is not None:
        fields["operation_id"] = entry.operation_id
    if message.images:
        fields["images"] = message.images
    if message.is_process_wake:
        fields["process_wake"] = True
    if entry.id in index.auto_approved:
        fields["auto_approved"] = True
    if message.tool_call_id is not None:
        fields["tool_call_id"] = message.tool_call_id
    if message.tool_name is not None:
        fields["tool_name"] = message.tool_name
    if message.response_id is not None:
        fields["response_id"] = message.response_id
    if message.finish_reason is not None:
        fields["finish_reason"] = message.finish_reason
    if message.is_error is not None:
        fields["is_error"] = message.is_error
    if message.usage is not None:
        fields["usage"] = message.usage
    if message.cost is not None:
        fields["cost"] = message.cost
    if (completed := index.run_totals.get(entry.id)) is not None:
        fields["run_completed"] = completed
    if (folder := index.moves.get(entry.id)) is not None:
        fields["moved_to"] = folder


def _bounded_search(
    search: WebSearchPerformed, budget: _MessagePageTextBudget | None
) -> WebSearchPerformed:
    """Bound web metadata independently, sharing the page text budget when present.

    Args:
        search (WebSearchPerformed): Persisted search evidence on the active branch.
        budget (_MessagePageTextBudget | None): Shared page allowance, if bounded.

    Returns:
        WebSearchPerformed: Display-only snapshot with bounded strings and sources.
    """

    def clip(text: str | None) -> str | None:
        if text is None:
            return None
        return _clip_text_with_budget(
            text, limit=1024, text_budget=budget or _MessagePageTextBudget(1024)
        )[0]

    return search.model_copy(
        update={
            "provider": clip(search.provider),
            "query": clip(search.query),
            "error": clip(search.error),
            "sources": tuple(
                WebSearchSource(url=clip(source.url) or "", title=clip(source.title))
                for source in search.sources[:8]
            ),
        }
    )


def _rpc_skill_invocation_snapshot(
    invocation: SkillInvocationEvidence,
    *,
    text_budget: _MessagePageTextBudget | None,
) -> RpcSkillInvocationSnapshot:
    if text_budget is None:
        request = invocation.request
        request_bytes = len(request.encode("utf-8"))
        request_truncated = False
        original = invocation.original_content
        original_bytes = len(original.encode("utf-8"))
        original_truncated = False
    else:
        request, request_bytes, request_truncated = _clip_text_with_budget(
            invocation.request,
            limit=MESSAGE_CONTENT_BYTE_LIMIT,
            text_budget=text_budget,
        )
        original, original_bytes, original_truncated = _clip_text_with_budget(
            invocation.original_content,
            limit=MESSAGE_CONTENT_BYTE_LIMIT,
            text_budget=text_budget,
        )
    return RpcSkillInvocationSnapshot(
        name=invocation.name,
        original_content=original,
        original_content_bytes=original_bytes,
        original_content_truncated=original_truncated,
        request=request,
        request_bytes=request_bytes,
        request_truncated=request_truncated,
        content_sha256=invocation.content_sha256,
        instructions_truncated=invocation.instructions_truncated,
    )


def _rpc_tool_result_snapshot(
    tool_result: ToolResultPresentationSnapshot,
    *,
    text_budget: _MessagePageTextBudget | None,
) -> tuple[RpcMessageToolResultSnapshot, bool]:
    before_text = tool_result.before_text
    projection_truncated = False
    truncated = tool_result.truncated
    if before_text is not None and text_budget is not None:
        clipped_before_text, _, before_text_truncated = _clip_text_with_budget(
            before_text,
            limit=MESSAGE_CONTENT_BYTE_LIMIT,
            text_budget=text_budget,
        )
        before_text = None if before_text_truncated else clipped_before_text
        projection_truncated = projection_truncated or before_text_truncated
        truncated = truncated or before_text_truncated
    # Shortening the calls leaves the message itself whole, so it marks nothing cut:
    # their count still says how many the script made.
    nested_calls, nested_calls_omitted = _rpc_nested_calls(
        tool_result.nested_calls,
        tool_result.nested_calls_omitted,
        text_budget=text_budget,
    )
    summary = tool_result.summary
    if summary is not None and text_budget is not None:
        summary, _, summary_truncated = _clip_text_with_budget(
            summary,
            limit=MESSAGE_CONTENT_BYTE_LIMIT,
            text_budget=text_budget,
        )
        projection_truncated = projection_truncated or summary_truncated
        truncated = truncated or summary_truncated
    return (
        RpcMessageToolResultSnapshot(
            status=tool_result.status,
            exit_code=tool_result.exit_code,
            output_has_exit_status=tool_result.output_has_exit_status,
            before_text=before_text,
            created=tool_result.created,
            summary=summary,
            truncated=truncated,
            duration_ms=tool_result.duration_ms,
            process_started_at=tool_result.process_started_at,
            process_ended_at=tool_result.process_ended_at,
            target=tool_result.target,
            edit_locations=tool_result.edit_locations,
            nested_calls=nested_calls,
            nested_calls_omitted=nested_calls_omitted,
        ),
        projection_truncated,
    )


def _rpc_nested_calls(
    calls: tuple[NestedToolCall, ...] | None,
    omitted: int | None,
    *,
    text_budget: _MessagePageTextBudget | None,
) -> tuple[tuple[NestedToolCall, ...] | None, int | None]:
    """A codemode script's calls as one page can carry them.

    The whole list when the page's text budget allows it; otherwise the list without
    arguments and summaries, which keeps each call's tool, outcome and timing; and
    when even that does not fit, no list, every call counted as omitted.

    Returns:
        tuple[tuple[NestedToolCall, ...] | None, int | None]: The calls, and how
        many were left out.
    """

    if not calls or text_budget is None:
        return calls, omitted
    for shown in (
        calls,
        tuple(c.model_copy(update={"arguments": None, "summary": None}) for c in calls),
    ):
        size = sum(len(call.model_dump_json().encode("utf-8")) for call in shown)
        if size <= text_budget.remaining:
            text_budget.remaining -= size
            return shown, omitted
    return None, (omitted or 0) + len(calls)


def _tool_call_fields(
    tool_call: ToolCallSnapshot,
    text_budget: _MessagePageTextBudget | None,
) -> dict[str, object]:
    if text_budget is None:
        clipped_arguments = tool_call.arguments
        original_bytes = len(_ARGUMENTS_ENCODER.encode(clipped_arguments).encode("utf-8"))
        truncated = False
    else:
        clipped_arguments, original_bytes, truncated = _clip_json_object(
            tool_call.arguments,
            limit=TOOL_ARGUMENTS_BYTE_LIMIT,
            text_budget=text_budget,
        )
        title = tool_call.arguments.get("title")
        if truncated and tool_call.name == _CODEMODE and isinstance(title, str):
            # The card is named by its title; the clipped script is only a preview.
            kept, _, _ = _clip_text_with_budget(
                title, limit=SCRIPT_TITLE_BYTE_LIMIT, text_budget=text_budget
            )
            clipped_arguments = {**clipped_arguments, "title": kept}
    return {
        "call_id": tool_call.call_id,
        "name": tool_call.name,
        "arguments": clipped_arguments,
        "arguments_original_bytes": original_bytes,
        "arguments_truncated": truncated,
        "parse_error": tool_call.parse_error,
    }


def _clip_text_with_budget(
    text: str,
    *,
    limit: int,
    text_budget: _MessagePageTextBudget,
) -> tuple[str, int, bool]:
    effective_limit = min(limit, max(text_budget.remaining, 0))
    clipped, original_bytes, truncated = _clip_text(text, limit=effective_limit)
    text_budget.remaining = max(text_budget.remaining - len(clipped.encode("utf-8")), 0)
    return clipped, original_bytes, truncated


def _clip_text(text: str, *, limit: int) -> tuple[str, int, bool]:
    encoded = text.encode("utf-8")
    if len(encoded) <= limit:
        return text, len(encoded), False
    return encoded[:limit].decode("utf-8", errors="ignore"), len(encoded), True


def tree_page_from_entries(
    entries: Sequence[SessionEntry],
    *,
    session_id: str | None,
    path: Path | None,
    limit: int,
    after_entry_id: str | None,
    view: SessionTreeView = "tree",
) -> SessionTreePage:
    if type(limit) is not int or limit < 1 or limit > MAX_SESSION_TREE_PAGE_LIMIT:
        raise ValueError(
            f"Session tree page limit must be between 1 and {MAX_SESSION_TREE_PAGE_LIMIT}"
        )
    if after_entry_id is not None and not after_entry_id:
        raise ValueError("Session tree cursor must be non-empty")

    tree = resolve_session_tree(entries)
    nodes = tree.nodes
    if view == "prompts":
        # Use the persisted path, since replay can replace older prompts with a summary.
        nodes = tuple(
            entry
            for entry in reversed(tree.active_path)
            if isinstance(entry, MessageSessionEntry)
            and entry.message.role == "user"
            and not entry.message.is_process_wake
        )
    start = 0
    if after_entry_id is not None:
        cursor_index = next(
            (index for index, node in enumerate(nodes) if node.id == after_entry_id),
            None,
        )
        if cursor_index is None:
            raise SessionError(f"Session tree cursor not found: {after_entry_id}")
        start = cursor_index + 1

    selected = nodes[start : start + limit]
    end = start + len(selected)
    truncated = end < len(nodes)
    return SessionTreePage(
        session_id=session_id,
        path=path,
        active_leaf_id=tree.active_leaf_id,
        total_node_count=len(nodes),
        nodes=tuple(session_tree_node_summary(node, view=view) for node in selected),
        truncated=truncated,
        next_after_entry_id=selected[-1].id if truncated and selected else None,
    )


def session_tree_node_summary(
    entry: SessionTreeEntry, *, view: SessionTreeView = "tree"
) -> SessionTreeNodeSummary:
    role: Role | None = None
    if isinstance(entry, MessageSessionEntry):
        message = entry.message
        role = message.role
        if view == "prompts":
            preview = message.user_visible_content
            if not preview.strip() and message.images:
                image_count = len(message.images)
                preview = "[Image]" if image_count == 1 else f"[{image_count} images]"
        elif message.is_process_wake:
            preview = "[background process stopped]"
        else:
            preview = message.prompt_content
        if not preview and message.tool_calls:
            names = ", ".join(call.name for call in message.tool_calls)
            preview = f"[tool calls: {names}]"
        kind: Literal["message", "event", "compaction"] = "message"
    elif isinstance(entry, EventSessionEntry):
        event_type = entry.event.payload.get("type")
        preview = event_type if isinstance(event_type, str) else "event"
        kind = "event"
    else:
        assert isinstance(entry, CompactionSessionEntry)
        preview = entry.compaction.summary
        kind = "compaction"

    clipped, _original_bytes, truncated = _clip_text(
        preview,
        limit=SESSION_TREE_PREVIEW_BYTE_LIMIT,
    )
    return SessionTreeNodeSummary(
        entry_id=entry.id,
        parent_id=entry.parent_id,
        operation_id=entry.operation_id,
        created_at=entry.created_at,
        kind=kind,
        role=role,
        preview=clipped,
        preview_truncated=truncated,
    )


def _clip_json_object(
    arguments: JsonObject,
    *,
    limit: int,
    text_budget: _MessagePageTextBudget,
) -> tuple[JsonObject, int, bool]:
    rendered = json.dumps(
        arguments,
        ensure_ascii=False,
        sort_keys=True,
        separators=(",", ":"),
    )
    encoded = rendered.encode("utf-8")
    effective_limit = min(limit, max(text_budget.remaining, 0))
    if len(encoded) <= effective_limit:
        text_budget.remaining = max(text_budget.remaining - len(encoded), 0)
        return dict(arguments), len(encoded), False
    preview_arguments, preview_bytes = _clip_json_preview_wrapper(
        rendered,
        limit=effective_limit,
    )
    text_budget.remaining = max(text_budget.remaining - preview_bytes, 0)
    return preview_arguments, len(encoded), True


def _clip_json_preview_wrapper(rendered: str, *, limit: int) -> tuple[JsonObject, int]:
    empty_preview: JsonObject = {"truncated_json_preview": ""}
    empty_preview_bytes = _json_object_byte_count(empty_preview)
    if limit < empty_preview_bytes:
        return {}, 0

    rendered_bytes = rendered.encode("utf-8")
    low = 0
    high = len(rendered_bytes)
    best_preview = ""
    best_byte_count = empty_preview_bytes
    while low <= high:
        midpoint = (low + high) // 2
        preview = rendered_bytes[:midpoint].decode("utf-8", errors="ignore")
        candidate: JsonObject = {"truncated_json_preview": preview}
        candidate_byte_count = _json_object_byte_count(candidate)
        if candidate_byte_count <= limit:
            best_preview = preview
            best_byte_count = candidate_byte_count
            low = midpoint + 1
        else:
            high = midpoint - 1
    return {"truncated_json_preview": best_preview}, best_byte_count


def _json_object_byte_count(value: JsonObject) -> int:
    rendered = json.dumps(
        value,
        ensure_ascii=False,
        sort_keys=True,
        separators=(",", ":"),
    )
    return len(rendered.encode("utf-8"))
