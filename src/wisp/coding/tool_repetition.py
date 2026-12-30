"""Advisory feedback for direct tool calls, scoped to the current context."""

from __future__ import annotations

from collections.abc import Sequence

from wisp.messages import Message
from wisp.providers.events import ToolCall

SKILL_REUSE_SUMMARY = "Unchanged skill already in context"
SKILL_REUSE_NOTICE = (
    "[Unchanged skill resource. Use the complete earlier result in this context. "
    "If it is no longer visible, call skill with refresh=true.]"
)
REPEAT_NOTICE = (
    "[This exact call already failed in this context. Change the inputs or check "
    "what changed before repeating it, unless the user requested a retry.]"
)


def previous_result(call: ToolCall, messages: Sequence[Message]) -> Message | None:
    """Find the newest matching result, pairing IDs only within their own exchange.

    A new user message resets retry guidance. Skill text can still be used across
    prompts, but only a complete matching tool row counts, never a summary or a
    string quoted by a user. The caller checks fresh content before shortening it.
    """
    results: dict[str, Message] = {}
    for row in reversed(messages):
        if row.role == "user" and call.name != "skill":
            break
        if row.role == "tool":
            # A different command or a potential writer can change the environment.
            # Reuse only evidence still present in this conversation.
            if call.name == "bash" and row.tool_name not in {
                "bash",
                "read",
                "ls",
                "grep",
                "find",
                "read_output",
            }:
                break
            if row.tool_name == call.name and row.tool_call_id:
                results[row.tool_call_id] = row
            continue
        if row.role == "assistant" and results:
            for prior in reversed(row.tool_calls or ()):
                result = results.get(prior.call_id)
                if result is None or prior.name != call.name or prior.parse_error is not None:
                    continue
                if call.name == "skill":
                    if prior.arguments.get("name") != call.arguments.get("name"):
                        continue
                    if prior.arguments.get("resource", "SKILL.md") != call.arguments.get(
                        "resource", "SKILL.md"
                    ):
                        continue
                    if result.content == SKILL_REUSE_NOTICE and result.is_error is False:
                        continue
                    return result
                if prior.arguments == call.arguments:
                    return result
                if call.name == "bash":
                    return None
        results.clear()
    return None
