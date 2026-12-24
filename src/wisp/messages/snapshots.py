"""Isolate mutable message data at transcript ownership boundaries."""

from __future__ import annotations

from copy import deepcopy
from datetime import datetime, timezone

from pydantic_core import TzInfo

from wisp.events import ToolCallSnapshot

from .models import Message


def _detached_calls(calls: tuple[ToolCallSnapshot, ...]) -> tuple[ToolCallSnapshot, ...]:
    # Most saved exchanges are a single call with flat JSON arguments. Preserve
    # aliases across multiple calls and arbitrary extension data via deepcopy.
    if type(calls) is not tuple or len(calls) != 1 or type(calls[0]) is not ToolCallSnapshot:
        return deepcopy(calls)
    call = calls[0]
    arguments = call.arguments
    if type(arguments) is not dict or "arguments" not in call.model_fields_set:
        return deepcopy(calls)
    for name, value in vars(call).items():
        if value is not None and type(value) is not str and name != "arguments":
            return deepcopy(calls)
    for key, value in arguments.items():
        if type(key) is not str or type(value) not in (str, int, float, bool, type(None)):
            return deepcopy(calls)
    return (call.model_copy(update={"arguments": arguments.copy()}),)


def immutable_timestamp(value: object) -> bool:
    """Return whether a timestamp can safely cross a message ownership boundary."""

    # A custom tzinfo can carry mutable state. JSONL timestamps use TzInfo.
    return type(value) is datetime and (
        value.tzinfo is None or type(value.tzinfo) in (timezone, TzInfo)
    )


def detached_message(message: Message) -> Message:
    """Detach a transcript row without recursively copying immutable fields."""

    # Frozen models still have mutable field sets. Give each owner a fresh
    # model and use the full copy for extensions and richer nested records.
    if type(message) is not Message:
        return message.model_copy(deep=True)
    tool_calls = message.tool_calls
    for name, value in vars(message).items():
        if value is None or type(value) is str or type(value) is bool or name == "tool_calls":
            continue
        if immutable_timestamp(value):
            continue
        return message.model_copy(deep=True)
    if not tool_calls:
        return message.model_copy()

    if "tool_calls" not in message.model_fields_set:
        return message.model_copy(deep=True)
    return message.model_copy(update={"tool_calls": _detached_calls(tool_calls)})
