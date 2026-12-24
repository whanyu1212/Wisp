"""Provider-neutral transcript repair helpers."""

from __future__ import annotations

from collections.abc import Callable, Sequence
from dataclasses import dataclass
from typing import TypeVar

from wisp.events import ToolCallSnapshot
from wisp.messages import Message

TranscriptItem = TypeVar("TranscriptItem")

INTERRUPTED_TOOL_RESULT_TEXT = (
    "Tool call interrupted before completion; execution outcome is unknown."
)


@dataclass(frozen=True, slots=True)
class TranscriptRepairPlan:
    """Logical transcript plus newly synthesized messages that require persistence."""

    messages: tuple[Message, ...]
    repairs: tuple[Message, ...]


@dataclass(frozen=True, slots=True)
class MissingToolResult:
    """Placeholder for a call that has no matching result in the transcript."""

    tool_call: ToolCallSnapshot


def _results_already_ordered(
    items: Sequence[TranscriptItem], message_of: Callable[[TranscriptItem], Message]
) -> bool:
    """Recognize complete single-call exchanges without allocating a pairing index."""
    pending: str | None = None
    for item in items:
        message = message_of(item)
        if pending is not None:
            if message.role != "tool" or message.tool_call_id != pending:
                return False
            pending = None
        elif message.role == "assistant" and message.tool_calls:
            # Batches can contain repeated IDs. Leave occurrence matching to
            # the general path, along with delayed and missing results.
            if len(message.tool_calls) != 1:
                return False
            pending = message.tool_calls[0].call_id
    return pending is None


def order_tool_result_items(
    items: Sequence[TranscriptItem],
    *,
    message_of: Callable[[TranscriptItem], Message],
) -> tuple[TranscriptItem | MissingToolResult, ...]:
    """Place each result after its nearest preceding unmatched call occurrence.

    Shared across packages: ``wisp.sessions.replay`` also calls this to order
    persisted session rows, but applies a different policy to the resulting
    ``MissingToolResult`` markers (it filters them out, whereas
    ``plan_interrupted_tool_repairs`` below synthesizes an error result for
    each one). Keep both call sites in mind when changing this function.

    Args:
        items (Sequence[TranscriptItem]): Transcript rows in their recorded order.
        message_of (Callable[[TranscriptItem], Message]): Extracts each row's message.

    Returns:
        tuple[TranscriptItem | MissingToolResult, ...]: Rows with each assistant call
            group followed by its results in call order, a marker for each missing
            result, and unmatched tool rows left where they were.
    """

    source = tuple(items)
    if _results_already_ordered(source, message_of):
        return source

    # Reserve each result's position in call order. Reused IDs match the
    # most recent unmatched occurrence, even across assistant messages.
    ordered: list[TranscriptItem | MissingToolResult] = []
    pending: dict[str, list[int]] = {}
    for item in source:
        message = message_of(item)
        if message.role == "tool" and message.tool_call_id is not None:
            slots = pending.get(message.tool_call_id)
            if slots:
                ordered[slots.pop()] = item
                if not slots:
                    del pending[message.tool_call_id]
                continue

        ordered.append(item)
        if message.role == "assistant" and message.tool_calls:
            for call in message.tool_calls:
                pending.setdefault(call.call_id, []).append(len(ordered))
                ordered.append(MissingToolResult(call))
    return tuple(ordered)


def plan_interrupted_tool_repairs(messages: Sequence[Message]) -> TranscriptRepairPlan:
    """Pair tool results with calls and synthesize errors for missing results.

    Persisted sessions remain append-only, so an older repair may physically appear
    after later messages. The returned logical transcript moves each matched result
    next to its assistant call without rewriting the durable audit log.

    Args:
        messages (Sequence[Message]): Transcript to repair.

    Returns:
        TranscriptRepairPlan: The reordered transcript, plus the synthesized interrupted
            results the caller must persist.
    """

    repaired: list[Message] = []
    repairs: list[Message] = []

    for item in order_tool_result_items(messages, message_of=lambda message: message):
        if isinstance(item, MissingToolResult):
            tool_call = item.tool_call
            repair = Message(
                role="tool",
                content=INTERRUPTED_TOOL_RESULT_TEXT,
                tool_call_id=tool_call.call_id,
                tool_name=tool_call.name,
                is_error=True,
            )
            repaired.append(repair)
            repairs.append(repair)
        else:
            repaired.append(item)

    return TranscriptRepairPlan(messages=tuple(repaired), repairs=tuple(repairs))


__all__ = [
    "INTERRUPTED_TOOL_RESULT_TEXT",
    "MissingToolResult",
    "TranscriptRepairPlan",
    "order_tool_result_items",
    "plan_interrupted_tool_repairs",
]
