"""Split a context budget's effective tokens by the source of the context."""

from __future__ import annotations

from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, field, replace
from heapq import heappush, heapreplace
from operator import is_
from typing import Literal

from wisp.agent.context_budget import message_tokens, text_tokens, tool_schema_tokens
from wisp.coding.prompt import PromptPart
from wisp.events import (
    ContextBreakdown,
    ContextItem,
    ContextSource,
    ContextSourceItem,
    ContextSourceUsage,
    ContextTurnGrowth,
    ToolCallSnapshot,
)
from wisp.mcp.discovery import DISCOVERY_TOOL_NAMES
from wisp.messages import Message
from wisp.providers.base import ToolSpec
from wisp.sessions.entries import MessageSessionEntry, SessionEntry
from wisp.sessions.replay import SessionContextRow, SessionReplay

# Rows every breakdown lists, even at zero, so frontends can keep a stable layout.
# `custom_prompt` is listed only when the session has a caller-supplied prompt.
_STANDARD_SOURCES: tuple[ContextSource, ...] = (
    "messages",
    "built_in_tools",
    "mcp_tools",
    "system_prompt",
    "skills",
    "project_instructions",
    "project_context",
)
_SOURCE_ORDER: tuple[ContextSource, ...] = (
    "messages",
    "built_in_tools",
    "mcp_tools",
    "custom_prompt",
    "system_prompt",
    "skills",
    "project_instructions",
    "project_context",
)
_MESSAGE_ROLE_LABELS = {"tool": "tool output", "assistant": "assistant", "user": "user"}
# What a source's `count` reports: the items its children hold ("items"), its
# number of children ("children"), or nothing. Only "items" sources also report
# a count per child, since only their children hold several items.
_SOURCE_COUNTS: dict[ContextSource, Literal["items", "children"]] = {
    "messages": "items",
    "mcp_tools": "items",
    "built_in_tools": "children",
    "project_instructions": "children",
}
_MCP_PREFIX = "mcp__"
_DISCOVERY_LABEL = "on-demand discovery"
_LARGEST_ITEM_COUNT = 3
_CANCEL_CHECK_INTERVAL = 256
_MAX_LABEL_CHARS = 60


@dataclass(slots=True)
class _Child:
    """Raw estimate for one part of a source, before apportioning."""

    tokens: int = 0
    count: int = 0


@dataclass(slots=True)
class _History:
    """Unscaled measurements in replay order and run numbering in durable order."""

    path: tuple[SessionEntry, ...]
    rows: tuple[SessionContextRow, ...]
    estimates: list[int] = field(default_factory=list)
    roles: dict[str, _Child] = field(default_factory=dict)
    turns: dict[int, int] = field(default_factory=dict)
    # Min-heap of (tokens, replay index, turn). Later rows win ties.
    largest: list[tuple[int, int, int]] = field(default_factory=list)
    calls: dict[str, ToolCallSnapshot | None] = field(default_factory=dict)
    last_turn: int = 0
    operation: str | None = None


@dataclass(slots=True)
class HistoryTokenCache:
    """Raw history totals and the last allocation for one saved session.

    The caller serializes refreshes and supplies read-only snapshots, including
    nested tool arguments. Only a completed breakdown replaces this cache.
    """

    _history: _History | None = field(default=None, repr=False)
    _growth: tuple[ContextTurnGrowth, ...] = field(default=(), repr=False)
    _fixed: int = 0
    _total: int = 0


def build_context_breakdown(
    *,
    prompt_messages: Sequence[Message],
    prompt_parts: Sequence[Sequence[PromptPart]],
    tools: Sequence[ToolSpec],
    replay: SessionReplay,
    entries: Sequence[SessionEntry],
    effective_tokens: int,
    scaled: bool,
    active_entries: tuple[SessionEntry, ...] | None = None,
    history_cache: HistoryTokenCache | None = None,
    check_cancelled: Callable[[], None] = lambda: None,
) -> ContextBreakdown:
    """Split `effective_tokens` across context sources, turns, and large messages.

    Each source is estimated with the same heuristic as the context budget, then
    every figure is apportioned (largest remainder) so the sources, each source's
    children, and the turns all sum exactly to `effective_tokens`. Provider
    overhead the heuristic cannot see is thereby spread across the rows.

    Args:
        prompt_messages (Sequence[Message]): The prompt's system messages, as sent.
        prompt_parts (Sequence[Sequence[PromptPart]]): Labelled parts of each prompt
            message, aligned by index with `prompt_messages`.
        tools (Sequence[ToolSpec]): Tool schemas sent with the request.
        replay (SessionReplay): Active context, whose messages are measured by role
            and grouped by run.
        entries (Sequence[SessionEntry]): Session entries the replay came from.
        effective_tokens (int): The budget total to apportion.
        scaled (bool): Whether that total is a provider observation.
        active_entries (tuple[SessionEntry, ...] | None): Resolved path for this replay.
        history_cache (HistoryTokenCache | None): Measurements from a previous
            refresh of the same read-only session history.
        check_cancelled (Callable): Raise between passes and periodically while
            measuring saved messages.

    Returns:
        ContextBreakdown: Sources in display order, per-turn growth since the last
        compaction, and the largest single messages.
    """

    # Messages are measured as saved rather than as normalized for the provider:
    # providers without native tool history fold each tool result into an
    # assistant envelope, which would hide tool output. Apportioning absorbs the
    # small size difference.
    if active_entries is None:
        by_id = {entry.id: entry for entry in entries}
        active_entries = tuple(by_id[key] for key in replay.path_entry_ids if key in by_id)
    previous = history_cache._history if history_cache is not None else None
    history = _measure_history(replay.rows, active_entries, check_cancelled, previous)
    check_cancelled()
    raw = _raw_source_children(prompt_messages, prompt_parts, history, tools)
    check_cancelled()
    sources = [source for source in _SOURCE_ORDER if source in _STANDARD_SOURCES or raw[source]]
    source_raw = [sum(child.tokens for child in raw[source].values()) for source in sources]
    source_tokens = _apportion(source_raw, effective_tokens)
    usages = tuple(
        _source_usage(source, raw[source], tokens)
        for source, tokens in zip(sources, source_tokens, strict=True)
    )

    # The prompt and tool schemas were all sent with the first reported turn.
    raw_total = sum(source_raw)
    fixed_raw = raw_total - source_raw[sources.index("messages")]
    if (
        history_cache is not None
        and history is previous
        and history_cache._fixed == fixed_raw
        and history_cache._total == effective_tokens
    ):
        turns = history_cache._growth
    else:
        turns = _turn_growth(
            history,
            fixed_raw=fixed_raw,
            total=effective_tokens,
            previous=history_cache._growth if history_cache else (),
        )
    check_cancelled()
    scale = effective_tokens / raw_total if raw_total else 0.0
    breakdown = ContextBreakdown(
        sources=usages,
        scaled=scaled,
        turns=turns,
        largest=_largest_items(history, scale=scale),
    )
    if history_cache is not None:
        history_cache._history = history
        history_cache._growth = turns
        history_cache._fixed = fixed_raw
        history_cache._total = effective_tokens
    return breakdown


def _raw_source_children(
    prompt_messages: Sequence[Message],
    prompt_parts: Sequence[Sequence[PromptPart]],
    history: _History,
    tools: Sequence[ToolSpec],
) -> dict[ContextSource, dict[str, _Child]]:
    raw: dict[ContextSource, dict[str, _Child]] = {source: {} for source in _SOURCE_ORDER}
    for message, parts in zip(prompt_messages, prompt_parts, strict=True):
        _add_prompt_message(raw, message, parts)
    for role, measured in history.roles.items():
        child = raw["messages"].setdefault(_MESSAGE_ROLE_LABELS.get(role, role), _Child())
        child.tokens += measured.tokens
        child.count += measured.count
    for tool in tools:
        if tool.name.startswith(_MCP_PREFIX):
            server = tool.name[len(_MCP_PREFIX) :].split("__", 1)[0]
            child = raw["mcp_tools"].setdefault(server, _Child())
        elif tool.name in DISCOVERY_TOOL_NAMES:
            # On-demand MCP: the tools that stand in for every MCP tool's schema.
            child = raw["mcp_tools"].setdefault(_DISCOVERY_LABEL, _Child())
        else:
            child = raw["built_in_tools"].setdefault(tool.name, _Child())
        child.tokens += tool_schema_tokens(tool)
        child.count += 1
    return raw


def _add_prompt_message(
    raw: Mapping[ContextSource, dict[str, _Child]],
    message: Message,
    parts: Sequence[PromptPart],
) -> None:
    """Split one prompt message's measured tokens across its labelled parts."""

    weights = [text_tokens(part.text) for part in parts]
    for part, tokens in zip(parts, _apportion(weights, message_tokens(message)), strict=True):
        child = raw[part.source].setdefault(part.label, _Child())
        child.tokens += tokens
        child.count += 1


def _source_usage(
    source: ContextSource,
    children: Mapping[str, _Child],
    tokens: int,
) -> ContextSourceUsage:
    counts = _SOURCE_COUNTS.get(source)
    labels = list(children)
    child_tokens = _apportion([children[label].tokens for label in labels], tokens)
    items = tuple(
        ContextSourceItem(
            label=label,
            tokens=child_tokens[index],
            count=children[label].count if counts == "items" else None,
        )
        for index, label in enumerate(labels)
    )
    count: int | None
    if counts == "items":
        count = sum(child.count for child in children.values())
    elif counts == "children":
        count = len(children)
    else:
        count = None
    return ContextSourceUsage(source=source, tokens=tokens, count=count, children=items)


def _can_extend(
    previous: _History, rows: tuple[SessionContextRow, ...], path: tuple[SessionEntry, ...]
) -> bool:
    """Check that both the durable path and the replay retain the measured prefix.

    Args:
        previous (_History): Last complete measurement.
        rows (tuple[SessionContextRow, ...]): Current replay in provider order.
        path (tuple[SessionEntry, ...]): Current active branch in durable order.

    Returns:
        bool: Whether the previous aggregates can be extended without rebuilding.
    """

    # A changed operation can change the turn even for the same message.
    if len(path) < len(previous.path) or len(rows) < len(previous.rows):
        return False
    if path is not previous.path and not all(map(is_, path, previous.path)):
        return False
    if rows is previous.rows:
        return True
    for new, old in zip(rows, previous.rows, strict=False):
        if new.entry_id != old.entry_id or new.source_kind != old.source_kind:
            return False
        if new.message is old.message:
            continue
        # Replay recreates summaries and user messages with directory notes.
        # Tool arguments require identity because equal dicts can differ in
        # iteration order (labels) or numeric representation (token count).
        if old.message.role != "user" or old.message.tool_calls or new.message != old.message:
            return False
    return True


def _measure_history(
    rows: tuple[SessionContextRow, ...],
    path: tuple[SessionEntry, ...],
    check_cancelled: Callable[[], None],
    previous: _History | None,
) -> _History:
    """Measure new rows, rebuilding the aggregates if earlier history changed.

    Args:
        rows (tuple[SessionContextRow, ...]): Current active context.
        path (tuple[SessionEntry, ...]): Active branch used to number runs.
        check_cancelled (Callable): Checkpoint that can interrupt measurement.
        previous (_History | None): Last complete measurement for this session.

    Returns:
        _History: Unscaled totals and ranking. Cancellation propagates without
        mutating the preceding measurement.
    """

    if previous is not None and _can_extend(previous, rows, path):
        start = len(previous.rows)
        if len(rows) == start and len(path) == len(previous.path):
            return previous
        # Stage the append separately so cancellation never publishes partial totals.
        history = replace(
            previous,
            path=path,
            rows=rows,
            estimates=previous.estimates.copy(),
            roles={role: replace(child) for role, child in previous.roles.items()},
            turns=previous.turns.copy(),
            largest=previous.largest.copy(),
        )
        numbers = _turn_numbers(history, path[len(previous.path) :], start)
    else:
        history = _History(path, rows)
        start = 0
        numbers = _turn_numbers(history, path, start)
    _add_rows(history, start, numbers, previous, check_cancelled)
    history.calls = _largest_calls(history, start)
    return history


def _add_rows(
    history: _History,
    start: int,
    numbers: list[int],
    previous: _History | None,
    check_cancelled: Callable[[], None],
) -> None:
    """Accumulate role totals, turn weights and the largest items together.

    Args:
        history (_History): Staged measurements to update in replay order.
        start (int): First unmeasured replay row.
        numbers (list[int]): Turn for each row starting at ``start``.
        previous (_History | None): Source of reusable per-message estimates.
        check_cancelled (Callable): Periodic checkpoint. Exceptions propagate.
    """

    # When replay order changes, earlier measurements can still be used by ID
    # and message identity. Appends never need this index.
    prior = (
        {row.entry_id: index for index, row in enumerate(previous.rows)}
        if previous is not None and not start
        else {}
    )
    rows = history.rows
    for index in range(start, len(rows)):
        row = rows[index]
        if (index - start) % _CANCEL_CHECK_INTERVAL == 0:
            check_cancelled()
        message = row.message
        if message.role == "system":
            history.estimates.append(0)
            continue
        old = prior.get(row.entry_id) if prior else None
        if previous is not None and old is not None and previous.rows[old].message is message:
            tokens = previous.estimates[old]
        else:
            tokens = message_tokens(message)
        history.estimates.append(tokens)
        turn = numbers[index - start]
        child = history.roles.get(message.role)
        if child is None:
            child = history.roles[message.role] = _Child()
        child.tokens += tokens
        child.count += 1
        history.turns[turn] = history.turns.get(turn, 0) + tokens
        if len(history.largest) < _LARGEST_ITEM_COUNT:
            heappush(history.largest, (tokens, index, turn))
        elif tokens >= history.largest[0][0]:
            heapreplace(history.largest, (tokens, index, turn))


def _turn_numbers(history: _History, entries: Sequence[SessionEntry], start: int) -> list[int]:
    """Advance run numbering in durable order, then align it with replay order.

    Args:
        history (_History): Staged totals carrying the last operation and turn.
        entries (Sequence[SessionEntry]): Unmeasured part of the active path.
        start (int): First unmeasured replay row.

    Returns:
        list[int]: One turn per new replay row. Summaries share the first
        remaining turn, including the offset from compacted runs.
    """

    turns: list[int] = []
    rows = history.rows
    aligned = True
    for entry in entries:
        if not isinstance(entry, MessageSessionEntry) or entry.message.role == "system":
            continue
        operation = entry.operation_id
        starts_turn = (
            operation != history.operation
            if operation is not None
            else entry.message.role == "user"
        )
        if history.last_turn == 0 or starts_turn:
            history.last_turn += 1
        history.operation = operation
        if aligned:
            index = start + len(turns)
            aligned = index < len(rows) and entry.id == rows[index].entry_id
        turns.append(history.last_turn)
    if aligned and len(turns) + start == len(rows):
        return turns
    # Only compaction or reordered results normally require an ID lookup.
    ids = (
        entry.id
        for entry in entries
        if isinstance(entry, MessageSessionEntry) and entry.message.role != "system"
    )
    numbers = dict(zip(ids, turns, strict=True))
    first = next((numbers[row.entry_id] for row in rows[start:] if row.entry_id in numbers), 1)
    return [numbers.get(row.entry_id, first) for row in rows[start:]]


def _turn_growth(
    history: _History,
    *,
    fixed_raw: int,
    total: int,
    previous: tuple[ContextTurnGrowth, ...],
) -> tuple[ContextTurnGrowth, ...]:
    """Reapportion all turns, reusing unchanged frozen records.

    Args:
        history (_History): Raw token totals by run.
        fixed_raw (int): Prompt and tool weight attributed to the first replayed run.
        total (int): Current effective context tokens.
        previous (tuple[ContextTurnGrowth, ...]): Last reported turn allocations.

    Returns:
        tuple[ContextTurnGrowth, ...]: Growth in run order, empty for no history.
    """

    if not history.turns:
        return ()
    turns = sorted(history.turns)
    weights = [history.turns[turn] for turn in turns]
    first = next(iter(history.turns))
    weights[turns.index(first)] += fixed_raw
    tokens = _apportion(weights, total)
    return tuple(
        previous[index]
        if index < len(previous)
        and previous[index].turn == turn
        and previous[index].tokens == count
        else ContextTurnGrowth(turn=turn, tokens=count)
        for index, (turn, count) in enumerate(zip(turns, tokens, strict=True))
    )


def _largest_calls(history: _History, start: int) -> dict[str, ToolCallSnapshot | None]:
    """Find the last call for each tool result among the largest messages.

    Args:
        history (_History): Updated ranking with the preceding call matches.
        start (int): First new row, or zero when rebuilding.

    Returns:
        dict[str, ToolCallSnapshot | None]: The matches, including absent calls
        so an orphan result does not trigger repeated full scans.
    """

    needed = {
        history.rows[index].message.tool_call_id or ""
        for _, index, _ in history.largest
        if history.rows[index].message.role == "tool"
    }
    if not needed:
        return {}
    # On append, old winners already have their previous matches. Later calls
    # can reuse an ID, so the new rows must still be checked in reverse order.
    stop = start if needed <= history.calls.keys() else 0
    matches = {key: history.calls.get(key) for key in needed}
    for index in range(len(history.rows) - 1, stop - 1, -1):
        message = history.rows[index].message
        if not message.tool_calls or message.role == "system":
            continue
        for call in reversed(message.tool_calls):
            if call.call_id in needed:
                matches[call.call_id] = call
                needed.remove(call.call_id)
        if not needed:
            break
    return matches


def _largest_items(history: _History, *, scale: float) -> tuple[ContextItem, ...]:
    return tuple(
        ContextItem(
            label=_item_label(history.rows[index], history.calls),
            tokens=round(raw_tokens * scale),
            turn=turn,
        )
        for raw_tokens, index, turn in sorted(history.largest, reverse=True)
    )


def _item_label(row: SessionContextRow, calls: Mapping[str, ToolCallSnapshot | None]) -> str:
    """Name a message by its tool and leading argument, or by its role."""

    message = row.message
    if row.source_kind == "compaction":
        return "compaction summary"
    if message.role != "tool":
        return "user prompt" if message.role == "user" else "assistant reply"
    name = message.tool_name or "tool"
    call = calls.get(message.tool_call_id or "")
    arguments = call.arguments if call is not None else {}
    argument = next((value for value in arguments.values() if isinstance(value, str)), "")
    return _clip(" ".join(f"{name} {argument}".split()) + " output")


def _clip(text: str) -> str:
    if len(text) <= _MAX_LABEL_CHARS:
        return text
    return f"{text[: _MAX_LABEL_CHARS - 1].rstrip()}…"


def _apportion(weights: Sequence[int], total: int) -> list[int]:
    """Split `total` in proportion to `weights` so the parts sum exactly to it.

    Uses largest-remainder rounding; ties go to the earlier weight. With no
    positive weight the total is split evenly.

    Examples:
        >>> _apportion([1, 1, 1], 10)
        [4, 3, 3]
        >>> _apportion([0, 5], 3)
        [0, 3]
    """

    if not weights:
        return []
    weight_sum = sum(weights)
    if weight_sum == 0:
        share, extra = divmod(total, len(weights))
        return [share + 1] * extra + [share] * (len(weights) - extra)
    shares = [total * weight // weight_sum for weight in weights]
    extra = total - sum(shares)
    if extra:
        # Python's stable sort keeps equal remainders in input order.
        remainders = sorted(
            range(len(weights)), key=lambda i: total * weights[i] % weight_sum, reverse=True
        )
        for index in remainders[:extra]:
            shares[index] += 1
    return shares


__all__ = ["HistoryTokenCache", "build_context_breakdown"]
