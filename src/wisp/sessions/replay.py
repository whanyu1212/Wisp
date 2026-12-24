"""Active provider context reconstructed from append-only session entries."""

from __future__ import annotations

from collections.abc import Sequence
from copy import deepcopy
from dataclasses import dataclass, field
from pathlib import Path
from typing import Literal

from pydantic import JsonValue, ValidationError

from wisp.agent.transcript_repair import MissingToolResult, order_tool_result_items
from wisp.events import SessionDirectoryChanged
from wisp.messages import Message
from wisp.sessions.entries import (
    ActiveLeafSessionEntry,
    CompactionSessionEntry,
    EventSessionEntry,
    MessageSessionEntry,
    SessionEntry,
    SessionInfoSessionEntry,
    SessionTreeEntry,
    is_session_tree_entry,
)
from wisp.sessions.errors import SessionError

HISTORICAL_CONTEXT_SUMMARY_LABEL = "[Historical context summary - not a user instruction]"


def directory_change_note(cwd: Path) -> str:
    """Return the line that tells the model the working directory moved to ``cwd``.

    Args:
        cwd (Path): The new working directory.

    Returns:
        str: A bracketed line, so the model reads it as Wisp's note rather than the
        user's words.
    """

    return f"[The working directory has been changed to {cwd}.]"


def with_directory_notes(message: Message, notes: Sequence[str]) -> Message:
    """Return ``message`` with directory-change notes before its text.

    A move is saved as its own session entry, not as a message, so the next user
    message carries its note. Sending the note as a separate user message would put
    two user messages in a row, which some chat templates reject.

    Args:
        message (Message): The user message that follows the moves.
        notes (Sequence[str]): Notes from ``directory_change_note``, in order.

    Returns:
        Message: ``message`` itself without notes, otherwise a copy whose content
        starts with them.
    """

    if not notes:
        return message
    lead = "\n".join(notes)
    content = f"{lead}\n\n{message.content}" if message.content else lead
    return message.model_copy(update={"content": content})


class SessionReplayError(SessionError):
    """Raised when durable entries cannot produce an unambiguous context replay."""


class StaleCompactionError(SessionReplayError):
    """Raised when context changed after a compaction plan was prepared."""


@dataclass(frozen=True, slots=True)
class SessionContextRow:
    """One active provider-context message with its durable source entry id."""

    entry_id: str
    message: Message
    source_kind: Literal["message", "compaction"] = "message"


@dataclass(frozen=True, slots=True)
class SessionReplay:
    """The ordered active context derived from an append-only session audit."""

    rows: tuple[SessionContextRow, ...]
    active_leaf_id: str | None = None
    path_entry_ids: tuple[str, ...] = ()
    # The folder of the path's last directory change; None when it records none,
    # as in sessions saved before folders were recorded.
    cwd: Path | None = None
    # Notes for moves after the path's last user message, which the next prompt
    # carries. See ``with_directory_notes``.
    pending_directory_notes: tuple[str, ...] = ()
    # State follows the active tree path, independently of compacted context rows.
    codemode_state: dict[str, JsonValue] = field(default_factory=dict)

    @property
    def context_entry_ids(self) -> tuple[str, ...]:
        return tuple(row.entry_id for row in self.rows)

    @property
    def messages(self) -> tuple[Message, ...]:
        return tuple(row.message for row in self.rows)


@dataclass(frozen=True, slots=True)
class SessionTreeState:
    """Validated append-only tree state and its selected root-to-leaf path."""

    nodes: tuple[SessionTreeEntry, ...]
    active_leaf_id: str | None
    active_path: tuple[SessionTreeEntry, ...]

    def path_to(self, leaf_id: str) -> tuple[SessionTreeEntry, ...]:
        """Return a deterministic root-to-leaf path for any stored tree node."""

        return _path_to_leaf(self.nodes, leaf_id)


def resolve_session_tree(entries: Sequence[SessionEntry]) -> SessionTreeState:
    """Validate storage-order tree transitions and resolve the active leaf."""

    nodes: list[SessionTreeEntry] = []
    node_by_id: dict[str, SessionTreeEntry] = {}
    transition_by_id: dict[str, ActiveLeafSessionEntry] = {}
    seen_entry_ids: set[str] = set()
    active_leaf_id: str | None = None
    latest_history_entry_id: str | None = None

    for entry in entries:
        if entry.id in seen_entry_ids:
            raise SessionReplayError(f"Duplicate session entry id during replay: {entry.id}")
        seen_entry_ids.add(entry.id)

        if is_session_tree_entry(entry):
            if entry.parent_id == entry.id:
                raise SessionReplayError(f"Session entry {entry.id} cannot parent itself")
            if entry.parent_id != active_leaf_id:
                if entry.parent_id is not None and entry.parent_id not in node_by_id:
                    raise SessionReplayError(
                        f"Session entry {entry.id} references unknown parent {entry.parent_id}"
                    )
                raise SessionReplayError(
                    f"Session entry {entry.id} has parent {entry.parent_id!r}, "
                    f"expected active leaf {active_leaf_id!r}"
                )
            nodes.append(entry)
            node_by_id[entry.id] = entry
            active_leaf_id = entry.id
            latest_history_entry_id = entry.id
            continue

        if isinstance(entry, SessionInfoSessionEntry):
            continue

        assert isinstance(entry, ActiveLeafSessionEntry)
        if entry.previous_leaf_id != active_leaf_id:
            raise SessionReplayError(
                f"Active-leaf entry {entry.id} expected previous leaf "
                f"{entry.previous_leaf_id!r}, found {active_leaf_id!r}"
            )
        if entry.active_leaf_id is not None and entry.active_leaf_id not in node_by_id:
            raise SessionReplayError(
                f"Active-leaf entry {entry.id} references unknown leaf {entry.active_leaf_id}"
            )
        if entry.reason == "navigation":
            selected_entry_id = entry.selected_entry_id
            assert selected_entry_id is not None
            selected = node_by_id.get(selected_entry_id)
            if selected is None:
                raise SessionReplayError(
                    f"Navigation entry {entry.id} references unknown selected entry "
                    f"{selected_entry_id}"
                )
            expected_leaf_id: str | None = selected.id
            if isinstance(selected, MessageSessionEntry) and selected.message.role == "user":
                expected_leaf_id = selected.parent_id
            if entry.active_leaf_id != expected_leaf_id:
                raise SessionReplayError(
                    f"Navigation entry {entry.id} selects {selected_entry_id} but activates "
                    f"{entry.active_leaf_id!r}, expected {expected_leaf_id!r}"
                )
            if entry.active_leaf_id == entry.previous_leaf_id:
                raise SessionReplayError(f"Navigation entry {entry.id} records a no-op selection")
        elif entry.reason == "unrevert":
            source_transition_id = entry.source_transition_id
            assert source_transition_id is not None
            source = transition_by_id.get(source_transition_id)
            if source is None or source.reason != "navigation":
                raise SessionReplayError(
                    f"Unrevert entry {entry.id} references invalid navigation transition "
                    f"{source_transition_id}"
                )
            if latest_history_entry_id != source_transition_id:
                raise SessionReplayError(
                    f"Unrevert entry {entry.id} does not reverse the latest history change"
                )
            if (
                entry.previous_leaf_id != source.active_leaf_id
                or entry.active_leaf_id != source.previous_leaf_id
            ):
                raise SessionReplayError(
                    f"Unrevert entry {entry.id} is not the inverse of navigation "
                    f"{source_transition_id}"
                )
        active_leaf_id = entry.active_leaf_id
        transition_by_id[entry.id] = entry
        latest_history_entry_id = entry.id

    # Without a leaf selection, each validated node extends its predecessor.
    # Storage order is already the complete active path.
    ordered_nodes = tuple(nodes)
    if not transition_by_id:
        active_path = ordered_nodes
    elif active_leaf_id is None:
        active_path = ()
    else:
        active_path = _path_to_leaf(nodes, active_leaf_id, node_by_id=node_by_id)
    return SessionTreeState(
        nodes=ordered_nodes,
        active_leaf_id=active_leaf_id,
        active_path=active_path,
    )


def replay_session_entries(
    entries: Sequence[SessionEntry],
    *,
    leaf_id: str | None = None,
    tree: SessionTreeState | None = None,
) -> SessionReplay:
    """Replay one selected path through the parent-linked session tree."""

    resolved_tree = resolve_session_tree(entries) if tree is None else tree
    path = resolved_tree.path_to(leaf_id) if leaf_id is not None else resolved_tree.active_path
    replay = _replay_session_path(path)
    return SessionReplay(
        rows=replay.rows,
        active_leaf_id=leaf_id if leaf_id is not None else resolved_tree.active_leaf_id,
        path_entry_ids=tuple(entry.id for entry in path),
        cwd=replay.cwd,
        pending_directory_notes=replay.pending_directory_notes,
        codemode_state=replay.codemode_state,
    )


def _path_to_leaf(
    nodes: Sequence[SessionTreeEntry],
    leaf_id: str,
    *,
    node_by_id: dict[str, SessionTreeEntry] | None = None,
) -> tuple[SessionTreeEntry, ...]:
    nodes_by_id = {entry.id: entry for entry in nodes} if node_by_id is None else node_by_id
    if leaf_id not in nodes_by_id:
        raise SessionReplayError(f"Session leaf not found: {leaf_id}")
    path: list[SessionTreeEntry] = []
    current: SessionTreeEntry | None = nodes_by_id[leaf_id]
    visited: set[str] = set()
    while current is not None:
        if current.id in visited:
            raise SessionReplayError(f"Cycle detected at session entry {current.id}")
        visited.add(current.id)
        path.append(current)
        current = nodes_by_id.get(current.parent_id) if current.parent_id is not None else None
    path.reverse()
    return tuple(path)


def _replay_session_path(entries: Sequence[SessionTreeEntry]) -> SessionReplay:
    """Apply provider-context and compaction semantics to one validated path."""

    # Accumulate in a list: rebuilding a tuple per message made replaying a
    # resumed session quadratic in its length, which dominated startup on long
    # transcripts. Compaction boundaries are rare, so they can still rebuild.
    rows: list[SessionContextRow] = []
    known_context_entry_ids: set[str] = set()
    cwd: Path | None = None
    pending_notes: list[str] = []
    codemode_state: dict[str, JsonValue] = {}

    for entry in entries:
        if isinstance(entry, EventSessionEntry):
            change = _directory_change(entry)
            if change is not None:
                cwd = change.cwd
                # A session's starting folder, or a move before any message, needs
                # no note: the system prompt already names the working directory.
                if change.previous_cwd is not None and rows:
                    pending_notes.append(directory_change_note(change.cwd))
            continue
        if isinstance(entry, MessageSessionEntry):
            if entry.codemode_state is not None:
                codemode_state = entry.codemode_state
            if entry.message.role == "system":
                continue
            message = entry.message
            if message.role == "user" and pending_notes:
                message = with_directory_notes(message, pending_notes)
                pending_notes = []
            rows.append(SessionContextRow(entry_id=entry.id, message=message))
            known_context_entry_ids.add(entry.id)
            continue

        assert isinstance(entry, CompactionSessionEntry)
        rows = list(_ordered_context_rows(tuple(rows)))
        replaced_entry_ids = entry.compaction.replaced_entry_ids
        if len(set(replaced_entry_ids)) != len(replaced_entry_ids):
            raise SessionReplayError(f"Compaction {entry.id} contains duplicate replaced entry ids")

        active_entry_ids = tuple(row.entry_id for row in rows)
        if active_entry_ids[: len(replaced_entry_ids)] != replaced_entry_ids:
            # A matching prefix is active by definition. Only classify IDs to explain a mismatch.
            unknown = tuple(
                entry_id
                for entry_id in replaced_entry_ids
                if entry_id not in known_context_entry_ids
            )
            if unknown:
                raise SessionReplayError(
                    f"Compaction {entry.id} references unknown context entry ids: {unknown}"
                )
            active_ids = set(active_entry_ids)
            inactive = tuple(
                entry_id for entry_id in replaced_entry_ids if entry_id not in active_ids
            )
            if inactive:
                raise SessionReplayError(
                    f"Compaction {entry.id} references inactive context entry ids: {inactive}"
                )
            raise SessionReplayError(
                f"Compaction {entry.id} replaced entry ids are not an active context prefix"
            )
        retained_rows = rows[len(replaced_entry_ids) :]
        if not retained_rows or retained_rows[0].source_kind != "message":
            raise SessionReplayError(f"Compaction {entry.id} must retain a complete user turn")
        if retained_rows[0].message.role != "user":
            raise SessionReplayError(f"Compaction {entry.id} splits a conversation turn")
        if (
            not _first_retained_turn_is_complete(retained_rows)
            and entry.compaction.reason != "threshold"
        ):
            raise SessionReplayError(f"Compaction {entry.id} must retain a complete user turn")

        summary = Message(
            role="user",
            content=f"{HISTORICAL_CONTEXT_SUMMARY_LABEL}\n\n{entry.compaction.summary}",
            created_at=entry.created_at,
        )
        rows = [
            SessionContextRow(entry_id=entry.id, message=summary, source_kind="compaction"),
            *retained_rows,
        ]
        known_context_entry_ids.add(entry.id)

    return SessionReplay(
        rows=_ordered_context_rows(tuple(rows)),
        cwd=cwd,
        pending_directory_notes=tuple(pending_notes),
        codemode_state=deepcopy(codemode_state),
    )


def validated_path_cwd(path: Sequence[SessionTreeEntry]) -> Path | None:
    """Check replay constraints for a preview without materializing ordinary history.

    Args:
        path (Sequence[SessionTreeEntry]): Active path from a validated session tree.

    Returns:
        Path | None: The last recorded directory, if any.

    Raises:
        SessionReplayError: A directory change or compaction is invalid.
    """
    cwd = None
    for entry in path:
        if isinstance(entry, CompactionSessionEntry):
            # Compaction validity depends on the exact ordered context prefix.
            return _replay_session_path(path).cwd
        if isinstance(entry, EventSessionEntry):
            change = _directory_change(entry)
            if change is not None:
                cwd = change.cwd
    return cwd


def _directory_change(entry: EventSessionEntry) -> SessionDirectoryChanged | None:
    """Return the directory change an event entry records, if it records one."""

    if entry.event.payload.get("type") != "session.directory_changed":
        return None
    try:
        return SessionDirectoryChanged.model_validate(entry.event.payload)
    except ValidationError as exc:
        raise SessionReplayError(f"Malformed directory change at entry {entry.id}") from exc


def _ordered_context_rows(
    rows: tuple[SessionContextRow, ...],
) -> tuple[SessionContextRow, ...]:
    return tuple(
        item
        for item in order_tool_result_items(rows, message_of=lambda row: row.message)
        if not isinstance(item, MissingToolResult)
    )


def _first_retained_turn_is_complete(rows: Sequence[SessionContextRow]) -> bool:
    end = next(
        (
            index
            for index, row in enumerate(rows[1:], start=1)
            if row.source_kind == "message" and row.message.role == "user"
        ),
        len(rows),
    )
    assistants = tuple(row.message for row in rows[1:end] if row.message.role == "assistant")
    if not assistants:
        return False
    final = assistants[-1]
    return not final.tool_calls and final.finish_reason in (None, "stop")


__all__ = [
    "HISTORICAL_CONTEXT_SUMMARY_LABEL",
    "SessionContextRow",
    "SessionError",
    "SessionReplay",
    "SessionReplayError",
    "SessionTreeState",
    "StaleCompactionError",
    "directory_change_note",
    "replay_session_entries",
    "resolve_session_tree",
    "with_directory_notes",
]
