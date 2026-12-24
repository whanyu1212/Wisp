"""Normalize portable message history without promoting tool output to instructions."""

from __future__ import annotations

import json
from collections.abc import Callable, Sequence

from wisp.events import ToolCallSnapshot

from .models import Message
from .snapshots import detached_message, immutable_timestamp


def active_turn_start(messages: Sequence[Message]) -> int | None:
    """Find the start of the latest user turn.

    Args:
        messages (Sequence[Message]): Ordered transcript to inspect.

    Returns:
        int | None: Index of the last user message, or None when there is none.
    """

    for index in range(len(messages) - 1, -1, -1):
        if messages[index].role == "user":
            return index
    return None


def surrogate_safe_text(text: str) -> str:
    """Preserve valid Unicode while escaping malformed UTF-16 surrogates."""

    if text.isascii():
        return text
    return text.encode("utf-8", errors="backslashreplace").decode("utf-8")


def _surrogate_safe_json_value(value: object) -> object:
    if isinstance(value, str):
        return surrogate_safe_text(value)
    if isinstance(value, dict):
        return {
            surrogate_safe_text(str(key)): _surrogate_safe_json_value(item)
            for key, item in value.items()
        }
    if isinstance(value, list | tuple):
        return [_surrogate_safe_json_value(item) for item in value]
    return value


_HISTORY_ENCODER = json.JSONEncoder(ensure_ascii=False, sort_keys=True, separators=(",", ":"))


def _canonical_history_json(payload: object) -> str:
    encoded = _HISTORY_ENCODER.encode(payload)
    if not encoded.isascii():
        try:
            encoded.encode("utf-8")
        except UnicodeEncodeError:
            # Escape before JSON encoding so a legacy surrogate remains literal text.
            return _HISTORY_ENCODER.encode(_surrogate_safe_json_value(payload))
    return encoded


def _tool_result_payload(message: Message) -> dict[str, object]:
    payload: dict[str, object] = {
        "call_id": message.tool_call_id,
        "is_error": message.is_error,
        "output": message.content,
        "tool_name": message.tool_name,
    }
    # This assistant-role record cannot carry images, so it names the ones the
    # tool returned; the key is absent otherwise, keeping older records identical.
    if message.images:
        payload["images_not_shown"] = [
            f"{image.media_type}, {image.width}x{image.height}" for image in message.images
        ]
    return payload


def _portable_orphan_tool_result(message: Message) -> Message:
    return Message(
        role="assistant",
        content=_canonical_history_json(
            {
                "result": _tool_result_payload(message),
                "type": "wisp.orphan_tool_result",
                "version": 1,
            }
        ),
        created_at=message.created_at,
    )


def historical_tool_observation(message: Message) -> Message:
    """Encode an unpaired stored tool result without promoting it to user input.

    Args:
        message (Message): The orphaned tool result.

    Returns:
        Message: An assistant-role JSON observation with the original timestamp.

    Raises:
        ValueError: If the message is not a tool result.
    """

    if message.role != "tool":
        raise ValueError("Historical tool observations require a tool message")
    return _portable_orphan_tool_result(message)


def _portable_tool_exchange(
    assistant: Message,
    results: Sequence[Message],
    *,
    compatible: bool,
) -> Message:
    calls: list[dict[str, object]] = [
        {
            "arguments": _surrogate_safe_json_value(call.arguments),
            "call_id": call.call_id,
            "name": call.name,
            "parse_error": call.parse_error,
        }
        for call in assistant.tool_calls or ()
    ]
    if compatible:
        for call, result in zip(calls, results, strict=True):
            call["result"] = _tool_result_payload(result)
        payload: dict[str, object] = {
            "assistant_content": assistant.content,
            "calls": calls,
            "type": "wisp.portable_tool_exchange",
            "version": 1,
        }
    else:
        payload = {
            "assistant_content": assistant.content,
            "calls": calls,
            "results": [_tool_result_payload(result) for result in results],
            "type": "wisp.incompatible_tool_exchange",
            "version": 1,
        }
    return Message(
        role="assistant",
        content=_canonical_history_json(payload),
        created_at=assistant.created_at,
    )


def _matched_result(call: ToolCallSnapshot, result: Message) -> Message | None:
    if (
        not call.call_id.strip()
        or not call.name.strip()
        or call.parse_error is not None
        or result.tool_call_id != call.call_id
    ):
        return None
    if result.tool_name is None:
        return result.model_copy(update={"tool_name": call.name})
    return result if result.tool_name == call.name else None


def _ordered_exchange_results(
    assistant: Message, results: Sequence[Message]
) -> tuple[Message, ...] | None:
    calls = assistant.tool_calls
    if not calls or len(results) != len(calls):
        return None
    if len(calls) == 1:
        matched = _matched_result(calls[0], results[0])
        return (matched,) if matched is not None else None

    # With equal counts, consuming each ID exactly once also rejects duplicate
    # calls, duplicate results, and missing or unexpected IDs.
    remaining = {result.tool_call_id: result for result in results}
    ordered = []
    for call in calls:
        result = remaining.pop(call.call_id, None)
        if result is None or (matched := _matched_result(call, result)) is None:
            return None
        ordered.append(matched)
    return tuple(ordered)


def provider_history_message(message: Message) -> Message:
    """Normalize one isolated durable row into non-instructional provider history.

    Sequence-aware callers should use ``normalize_provider_history`` so complete
    call/result exchanges can remain structured when the provider supports them.

    Args:
        message (Message): One isolated transcript row.

    Returns:
        Message: An assistant-role envelope for tool data, or the original row.
    """

    if message.role == "tool":
        return historical_tool_observation(message)
    if message.role == "assistant" and message.tool_calls:
        return _portable_tool_exchange(message, (), compatible=False)
    return message


def normalize_provider_history(
    messages: Sequence[Message],
    *,
    active_from: int | None = None,
    native_tool_history: bool = False,
    replays_exchange: Callable[[Message], bool] | None = None,
    detach: bool = False,
) -> tuple[Message, ...]:
    """Validate and normalize complete tool exchanges for provider replay.

    A complete historical exchange remains native only when the target provider
    explicitly supports reconstruction from portable snapshots, or says it can
    replay that one exchange, as from output saved on its assistant row. Otherwise
    the exchange becomes one canonical assistant-role JSON envelope, so tool output
    never acquires user-instruction semantics. Complete exchanges belonging to the
    active turn remain structured regardless of historical replay support.

    Malformed batches and orphan results always use the assistant-role fallback;
    strict providers therefore never receive dangling calls or unmatched results.
    Exchange classification follows the assistant row, so ``active_from`` cannot
    split one call/result group into incompatible representations.

    Args:
        messages (Sequence[Message]): Ordered transcript containing complete or
            interrupted tool exchanges.
        active_from (int | None): First row belonging to the active turn. None
            treats every exchange as historical.
        native_tool_history (bool): Whether complete historical exchanges may
            retain structured calls and results for this provider.
        replays_exchange (Callable[[Message], bool] | None): Given a complete
            historical exchange's assistant row, whether the provider can replay
            that exchange natively. The answer must depend only on the row, so
            an exchange keeps one form across requests. None replays none.
        detach (bool): Copy rows exposed to providers, including replay hooks.
            Portable records already own fresh data except for their timestamps.

    Returns:
        tuple[Message, ...]: Normalized history in transcript order, with each
        valid native exchange's results ordered to match its calls.

    Examples:
        An orphaned tool result becomes data in an assistant message:

        >>> from wisp.messages import Message
        >>> orphan = Message(role="tool", content="done", tool_call_id="call-1")
        >>> history = normalize_provider_history([orphan])
        >>> history[0].role
        'assistant'
        >>> json.loads(history[0].content)["type"]
        'wisp.orphan_tool_result'
    """

    normalized: list[Message] = []
    index = 0
    while index < len(messages):
        message = messages[index]
        if message.role == "assistant" and message.tool_calls:
            result_end = index + 1
            while result_end < len(messages) and messages[result_end].role == "tool":
                result_end += 1
            results = tuple(messages[index + 1 : result_end])
            ordered_results = _ordered_exchange_results(message, results)
            native = native_tool_history or (active_from is not None and index >= active_from)
            # A portable exchange becomes a fresh text record. Only a replay
            # hook, a native request or a mutable timestamp can expose its input.
            if detach and (
                native
                or replays_exchange is not None
                or not immutable_timestamp(message.created_at)
            ):
                message = detached_message(message)
            if ordered_results is not None and (
                native or (replays_exchange is not None and replays_exchange(message))
            ):
                normalized.append(message)
                normalized.extend(
                    map(detached_message, ordered_results) if detach else ordered_results
                )
            else:
                normalized.append(
                    _portable_tool_exchange(
                        message,
                        ordered_results if ordered_results is not None else results,
                        compatible=ordered_results is not None,
                    )
                )
            index = result_end
            continue
        if message.role == "tool":
            if detach and not immutable_timestamp(message.created_at):
                message = detached_message(message)
            normalized.append(_portable_orphan_tool_result(message))
        else:
            normalized.append(detached_message(message) if detach else message)
        index += 1
    return tuple(normalized)
