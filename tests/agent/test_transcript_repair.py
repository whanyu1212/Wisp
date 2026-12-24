"""Pairing tool results with their calls and synthesizing results for interrupted calls."""

from __future__ import annotations

from wisp.agent.transcript_repair import (
    INTERRUPTED_TOOL_RESULT_TEXT,
    MissingToolResult,
    order_tool_result_items,
    plan_interrupted_tool_repairs,
)
from wisp.events import ToolCallSnapshot
from wisp.messages import Message


def _assistant_with_calls(*call_ids: str) -> Message:
    return Message(
        role="assistant",
        content="",
        tool_calls=tuple(
            ToolCallSnapshot(
                call_id=call_id,
                name="read",
                arguments={"path": f"{call_id}.txt"},
            )
            for call_id in call_ids
        ),
        finish_reason="tool_calls",
    )


def test_synthesizes_missing_result_idempotently() -> None:
    messages = (
        Message(role="user", content="inspect files"),
        _assistant_with_calls("call-1", "call-2"),
        Message(role="user", content="historical follow-up"),
        Message(
            role="tool",
            content="first result",
            tool_call_id="call-1",
            tool_name="read",
        ),
    )

    plan = plan_interrupted_tool_repairs(messages)

    assert [(message.role, message.tool_call_id) for message in plan.messages] == [
        ("user", None),
        ("assistant", None),
        ("tool", "call-1"),
        ("tool", "call-2"),
        ("user", None),
    ]
    assert len(plan.repairs) == 1
    assert plan.repairs[0].tool_call_id == "call-2"
    assert plan.repairs[0].tool_name == "read"
    assert plan.repairs[0].content == INTERRUPTED_TOOL_RESULT_TEXT
    assert plan.repairs[0].is_error is True

    repeated = plan_interrupted_tool_repairs(plan.messages)

    assert repeated.messages == plan.messages
    assert repeated.repairs == ()


def test_leaves_complete_transcript_unchanged() -> None:
    messages = (
        _assistant_with_calls("call-1"),
        Message(
            role="tool",
            content="done",
            tool_call_id="call-1",
            tool_name="read",
        ),
        Message(role="assistant", content="complete", finish_reason="stop"),
    )

    plan = plan_interrupted_tool_repairs(messages)

    assert plan.messages == messages
    assert plan.repairs == ()


def test_keeps_orphan_results() -> None:
    orphan = Message(
        role="tool",
        content="legacy orphan",
        tool_call_id="orphan",
        tool_name="read",
    )

    plan = plan_interrupted_tool_repairs((orphan, _assistant_with_calls("call-1")))

    assert plan.messages[0] is orphan
    assert plan.messages[1].role == "assistant"
    assert plan.messages[2] == plan.repairs[0]
    assert plan.repairs[0].tool_call_id == "call-1"


def test_repairs_empty_call_id_idempotently() -> None:
    first = plan_interrupted_tool_repairs((_assistant_with_calls(""),))

    assert len(first.repairs) == 1
    assert first.repairs[0].tool_call_id == ""

    repeated = plan_interrupted_tool_repairs(first.messages)

    assert repeated.messages == first.messages
    assert repeated.repairs == ()


def test_consumes_reused_ids_per_occurrence() -> None:
    first_result = Message(
        role="tool",
        content="first completed",
        tool_call_id="call-1",
        tool_name="read",
    )
    messages = (
        _assistant_with_calls("call-1"),
        first_result,
        Message(role="user", content="try again"),
        _assistant_with_calls("call-1"),
    )

    plan = plan_interrupted_tool_repairs(messages)

    assert [(message.role, message.tool_call_id) for message in plan.messages] == [
        ("assistant", None),
        ("tool", "call-1"),
        ("user", None),
        ("assistant", None),
        ("tool", "call-1"),
    ]
    assert plan.messages[1] is first_result
    assert len(plan.repairs) == 1
    assert plan.messages[-1] is plan.repairs[0]
    assert plan.repairs[0].content == INTERRUPTED_TOOL_RESULT_TEXT

    repeated = plan_interrupted_tool_repairs(plan.messages)

    assert repeated.messages == plan.messages
    assert repeated.repairs == ()


def test_public_ordering_marks_missing_results() -> None:
    # Regression for #358: sessions.replay depends on this ordering primitive
    # directly, so it must be importable as a public name.
    result = Message(
        role="tool",
        content="done",
        tool_call_id="call-1",
        tool_name="read",
    )
    messages = (_assistant_with_calls("call-1", "call-2"), result)

    ordered = order_tool_result_items(messages, message_of=lambda message: message)

    assert ordered[0] is messages[0]
    assert ordered[1] is result
    assert isinstance(ordered[2], MissingToolResult)
    assert ordered[2].tool_call.call_id == "call-2"


def test_delayed_batch_results_fill_slots_in_call_order() -> None:
    calls = _assistant_with_calls("x", "y", "x")
    later = Message(role="user", content="continue")
    latest_x = Message(role="tool", content="last x", tool_call_id="x")
    first_x = Message(role="tool", content="first x", tool_call_id="x")
    orphan = Message(role="tool", content="extra", tool_call_id="x")
    result_y = Message(role="tool", content="y", tool_call_id="y")

    plan = plan_interrupted_tool_repairs((calls, later, latest_x, first_x, orphan, result_y))

    assert plan.messages == (calls, first_x, result_y, latest_x, later, orphan)
    assert plan.repairs == ()


def test_reused_id_matches_nearest_call() -> None:
    later_result = Message(
        role="tool",
        content="later completed",
        tool_call_id="call-1",
        tool_name="read",
    )
    messages = (
        _assistant_with_calls("call-1"),
        Message(role="user", content="try again"),
        _assistant_with_calls("call-1"),
        later_result,
    )

    plan = plan_interrupted_tool_repairs(messages)

    assert len(plan.repairs) == 1
    assert plan.messages[1] is plan.repairs[0]
    assert plan.messages[-1] is later_result
    assert [(message.role, message.tool_call_id) for message in plan.messages] == [
        ("assistant", None),
        ("tool", "call-1"),
        ("user", None),
        ("assistant", None),
        ("tool", "call-1"),
    ]
