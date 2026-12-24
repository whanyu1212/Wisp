"""Provider-neutral context estimation and budgeting."""

from __future__ import annotations

import json
import math
from collections.abc import Iterable, Iterator, Sequence
from dataclasses import dataclass
from hashlib import sha256
from itertools import groupby, islice
from json.encoder import encode_basestring

from wisp.events import (
    ContextAccountingMethod,
    ContextBudget,
    ContextEstimate,
    ContextObservation,
    ImagePart,
)
from wisp.messages import Message
from wisp.providers.base import ToolSpec

# Anthropic downscales images whose long edge exceeds this before counting tokens.
_IMAGE_LONG_EDGE_PX = 1568
# Limit temporary message payloads and JSON buffers on long histories.
_MESSAGE_BATCH_SIZE = 256


def _joined_size(left: int, right: int) -> int:
    """Join two JSON array sizes, counting an empty array as zero bytes."""

    # Adjacent nonempty arrays replace the two brackets between them with a comma.
    return left + right - 1 if left and right else left + right


@dataclass(slots=True)
class _MessageSizes:
    """Keep exact array sizes until the whole request or suffix can be rounded."""

    system_bytes: int = 0
    message_bytes: int = 0
    image_tokens: int = 0

    def add_batch(self, batch: list[Message], size: int) -> None:
        if batch[0].role == "system":
            self.system_bytes = _joined_size(self.system_bytes, size)
        else:
            self.message_bytes = _joined_size(self.message_bytes, size)
            self.image_tokens += sum(
                _message_image_tokens(message) for message in batch if message.images
            )

    def extend(self, other: _MessageSizes) -> None:
        self.system_bytes = _joined_size(self.system_bytes, other.system_bytes)
        self.message_bytes = _joined_size(self.message_bytes, other.message_bytes)
        self.image_tokens += other.image_tokens

    def estimate(self, schemas: bytes = b"[]") -> ContextEstimate:
        system = math.ceil(self.system_bytes / 4)
        conversation = math.ceil(self.message_bytes / 4) + self.image_tokens
        tool_tokens = 0 if schemas == b"[]" else math.ceil(len(schemas) / 4)
        return ContextEstimate(
            method="utf8_bytes_div_4_v2",
            system_tokens=system,
            message_tokens=conversation,
            tool_schema_tokens=tool_tokens,
            total_tokens=system + conversation + tool_tokens,
        )


def _encoded_batches(messages: Iterable[Message]) -> Iterator[tuple[list[Message], bytes]]:
    """Keep request order and split at system boundaries for separate byte counts."""

    for _, group in groupby(messages, key=lambda message: message.role == "system"):
        while batch := list(islice(group, _MESSAGE_BATCH_SIZE)):
            yield batch, _json_bytes([_message_payload(message) for message in batch])


def _measure_messages(messages: Iterable[Message]) -> _MessageSizes:
    sizes = _MessageSizes()
    for batch, encoded in _encoded_batches(messages):
        sizes.add_batch(batch, len(encoded))
    return sizes


def estimate_context(
    messages: Sequence[Message],
    tools: Sequence[ToolSpec] = (),
) -> ContextEstimate:
    """Estimate normalized request context with a stable UTF-8-bytes-per-token heuristic.

    Args:
        messages (Sequence[Message]): Request history; system messages are counted apart.
        tools (Sequence[ToolSpec]): Tool schemas advertised with the request.

    Returns:
        ContextEstimate: System, message, and tool-schema tokens and their total.
    """

    sizes = _measure_messages(messages)
    return sizes.estimate(_encoded_tools(tools))


def observe_context(
    messages: Sequence[Message],
    tools: Sequence[ToolSpec] = (),
    *,
    provider: str,
    model: str | None,
    input_tokens: int,
    prompt_cache_key: str | None = None,
) -> ContextObservation:
    """Capture provider-reported input usage for one exact request context.

    Args:
        messages (Sequence[Message]): Exact history the request sent.
        tools (Sequence[ToolSpec]): Tool schemas the request advertised.
        provider (str): Provider that reported the usage.
        model (str | None): Model the usage applies to.
        input_tokens (int): Provider-reported input tokens for the request.
        prompt_cache_key (str | None): Cache key the request carried, if any.

    Returns:
        ContextObservation: Usage keyed by a fingerprint of the messages and tools, so a
            later request can reuse it only while that prefix is unchanged.
    """

    return ContextObservation(
        provider=provider,
        model=model,
        input_tokens=input_tokens,
        message_count=len(messages),
        context_fingerprint=context_fingerprint(messages, tools),
        prompt_cache_key=prompt_cache_key,
    )


def trailing_context_estimate(
    messages: Sequence[Message],
    tools: Sequence[ToolSpec],
    observation: ContextObservation,
) -> ContextEstimate | None:
    """Estimate context appended after a still-valid observed request prefix.

    Args:
        messages (Sequence[Message]): Current request history.
        tools (Sequence[ToolSpec]): Current tool schemas.
        observation (ContextObservation): Usage observed for an earlier request.

    Returns:
        ContextEstimate | None: Estimate for messages after the observed prefix, or None
            when the history is shorter than that prefix or its fingerprint changed.
    """

    if observation.message_count > len(messages):
        return None
    prefix = messages[: observation.message_count]
    if context_fingerprint(prefix, tools) != observation.context_fingerprint:
        return None
    return estimate_context(messages[observation.message_count :])


class ContextPrefix:
    """Exact byte counts and unfinished fingerprint for a normalized request prefix.

    Extending a prefix leaves it reusable. Tool schemas are appended only when
    finishing a request, so changing them never requires re-encoding history.
    """

    def __init__(self) -> None:
        self._digest = sha256(b'{"messages":[')
        self._sizes = _MessageSizes()
        self.count = 0

    def extended(self, messages: Iterable[Message]) -> ContextPrefix:
        """Measure additional messages in order without retaining their payloads.

        Args:
            messages (Iterable[Message]): Next normalized messages in request order.

        Returns:
            ContextPrefix: An independently extensible prefix. The original is unchanged.
        """

        result = ContextPrefix()
        result._digest = self._digest.copy()
        result._sizes.extend(self._sizes)
        result.count = self.count
        for batch, encoded in _encoded_batches(messages):
            result._sizes.add_batch(batch, len(encoded))
            if result.count:
                result._digest.update(b",")
            # Each batch is an array. Only the outer envelope supplies the brackets.
            result._digest.update(memoryview(encoded)[1:-1])
            result.count += len(batch)
        return result

    def matches(self, other: ContextPrefix) -> bool:
        """Compare both canonical content and costs, including image dimensions.

        Args:
            other (ContextPrefix): Newly measured prompt to compare.

        Returns:
            bool: Whether both prefixes have the same digest and measurements.
        """

        return self._sizes == other._sizes and self._digest.digest() == other._digest.digest()

    def fingerprint(self, schemas: bytes) -> str:
        """Finish a copy of the digest with this request's encoded tool schemas.

        Args:
            schemas (bytes): Canonical JSON array of tool schemas.

        Returns:
            str: Request fingerprint, leaving the prefix open for later messages.
        """

        digest = self._digest.copy()
        digest.update(b'],"tools":')
        digest.update(schemas)
        digest.update(b"}")
        return digest.hexdigest()

    def estimate(self, messages: Sequence[Message], tools: Sequence[ToolSpec]) -> ContextEstimate:
        """Estimate the prefix together with additional messages and current tools.

        Args:
            messages (Sequence[Message]): Remaining normalized request messages.
            tools (Sequence[ToolSpec]): Current tool schemas.

        Returns:
            ContextEstimate: Estimate for the complete request.
        """

        return self.combined_estimate(_measure_messages(messages), _encoded_tools(tools))

    def combined_estimate(self, suffix: _MessageSizes, schemas: bytes) -> ContextEstimate:
        """Round after combining the prefix with the remaining request bytes.

        Args:
            suffix (_MessageSizes): Measurements of the remaining messages.
            schemas (bytes): Canonical JSON array of tool schemas.

        Returns:
            ContextEstimate: Whole-request totals with one rounding step per category.
        """

        sizes = _MessageSizes()
        sizes.extend(self._sizes)
        sizes.extend(suffix)
        return sizes.estimate(schemas)


def estimate_context_budget(
    messages: Sequence[Message],
    tools: Sequence[ToolSpec] = (),
    *,
    context_window: int | None,
    reserve_tokens: int,
    observation: ContextObservation | None = None,
    provider: str | None = None,
    model: str | None = None,
    prefix: ContextPrefix | None = None,
) -> ContextBudget:
    """Build a budget, anchoring a valid prefix to provider-reported input usage.

    Args:
        messages (Sequence[Message]): Request history to budget.
        tools (Sequence[ToolSpec]): Tool schemas advertised with the request.
        context_window (int | None): Model context capacity, when known.
        reserve_tokens (int): Tokens held back from the window.
        observation (ContextObservation | None): Latest provider-observed usage, if any.
        provider (str | None): Provider for the next request.
        model (str | None): Model for the next request.
        prefix (ContextPrefix | None): Already measured messages preceding
            ``messages``, ending no later than the observation being checked.

    Returns:
        ContextBudget: Observed usage plus a trailing estimate when the observation
            matches this provider, model, and history prefix; otherwise a full estimate.

    Raises:
        ValueError: The reserve is negative or the prefix extends past the observation.
    """

    prefix = prefix or ContextPrefix()
    if observation is not None and observation.message_count < prefix.count:
        raise ValueError("Measured prefix extends past the observed request")
    trailing = None
    schemas = _encoded_tools(tools)
    if (
        observation is not None
        and observation.provider == provider
        and observation.model == model
        and observation.message_count <= prefix.count + len(messages)
    ):
        # The full estimate is reported even if the observation is current.
        # Consume the prefix and suffix once, sharing the prefix with the fingerprint.
        history = iter(messages)
        prefix = prefix.extended(islice(history, observation.message_count - prefix.count))
        suffix = _measure_messages(history)
        if prefix.fingerprint(schemas) == observation.context_fingerprint:
            trailing = suffix.estimate()
    else:
        suffix = _measure_messages(messages)
    estimate = prefix.combined_estimate(suffix, schemas)
    return build_context_budget(
        estimate,
        context_window=context_window,
        reserve_tokens=reserve_tokens,
        observed_tokens=observation.input_tokens if observation is not None else None,
        observed_is_current=trailing is not None,
        trailing_estimated_tokens=trailing.total_tokens if trailing is not None else None,
    )


def build_context_budget(
    estimate: ContextEstimate,
    *,
    context_window: int | None,
    reserve_tokens: int,
    observed_tokens: int | None = None,
    observed_is_current: bool = False,
    trailing_estimated_tokens: int | None = None,
) -> ContextBudget:
    """Combine an estimate with optional model-window and provider observations.

    Args:
        estimate (ContextEstimate): Heuristic estimate for the whole request.
        context_window (int | None): Model context capacity; None omits window fields.
        reserve_tokens (int): Tokens held back from the window.
        observed_tokens (int | None): Provider-reported input tokens, if any.
        observed_is_current (bool): Whether the observation still covers this request's
            prefix.
        trailing_estimated_tokens (int | None): Estimate for messages after that prefix.

    Returns:
        ContextBudget: Effective tokens from the current observation plus its trailing
            estimate, or from the full estimate, with remaining-window fields when the
            window is known.

    Raises:
        ValueError: reserve_tokens is negative.
    """

    if reserve_tokens < 0:
        raise ValueError("reserve_tokens must be non-negative")
    if observed_is_current and observed_tokens is not None:
        trailing_tokens = trailing_estimated_tokens or 0
        effective_tokens = observed_tokens + trailing_tokens
        accounting_method: ContextAccountingMethod = (
            "provider_observed" if trailing_tokens == 0 else "provider_observed_plus_estimate"
        )
    else:
        trailing_tokens = None
        effective_tokens = estimate.total_tokens
        accounting_method = "fully_estimated"
    if context_window is None:
        return ContextBudget(
            estimate=estimate,
            observed_tokens=observed_tokens,
            observed_is_current=observed_is_current,
            trailing_estimated_tokens=trailing_tokens,
            effective_tokens=effective_tokens,
            accounting_method=accounting_method,
            reserve_tokens=reserve_tokens,
        )
    remaining = context_window - reserve_tokens - effective_tokens
    return ContextBudget(
        estimate=estimate,
        observed_tokens=observed_tokens,
        observed_is_current=observed_is_current,
        trailing_estimated_tokens=trailing_tokens,
        effective_tokens=effective_tokens,
        accounting_method=accounting_method,
        context_window=context_window,
        reserve_tokens=reserve_tokens,
        remaining_tokens=remaining,
        estimated_percent=(effective_tokens / context_window) * 100,
        over_budget=remaining <= 0,
    )


def context_fingerprint(
    messages: Sequence[Message],
    tools: Sequence[ToolSpec] = (),
) -> str:
    """Return a stable identity for the provider-visible context and tool schemas.

    Args:
        messages (Sequence[Message]): Messages whose provider-visible fields are hashed.
        tools (Sequence[ToolSpec]): Tool schemas included in the identity.

    Returns:
        str: SHA-256 hex digest of the canonical JSON payload.
    """

    return ContextPrefix().extended(messages).fingerprint(_encoded_tools(tools))


def message_tokens(message: Message) -> int:
    """Estimate one message alone, with the heuristic `estimate_context` uses.

    Args:
        message (Message): Message to measure.

    Returns:
        int: Estimated tokens. Summing these over messages slightly overcounts a
        joint estimate, which rounds once.
    """

    if message.images:
        return _payload_tokens(_message_payload(message)) + _message_image_tokens(message)

    # The common flat payload needs no dict or encoder invocation. The role
    # vocabulary is ASCII. Count all other fields with JSON's string escaping.
    size = len(b'{"role":"","content":""}') + len(message.role) + _escaped_size(message.content)
    if message.tool_call_id is not None:
        size += len(b',"tool_call_id":""') + _escaped_size(message.tool_call_id)
    if message.tool_name is not None:
        size += len(b',"tool_name":""') + _escaped_size(message.tool_name)
    if message.tool_calls:
        # For flat string arguments the model's compact JSON has the same
        # byte count in any key order. Numbers (especially floats), nested
        # values and lone surrogates need the canonical encoder.
        size += len(b',"tool_calls":[]') + len(message.tool_calls) - 1
        for call in message.tool_calls:
            if not all(type(value) is str for value in call.arguments.values()):
                return _payload_tokens(_message_payload(message))
            try:
                size += len(call.model_dump_json(exclude_none=True).encode("utf-8"))
            except ValueError:
                return _payload_tokens(_message_payload(message))
    return (size + 3) // 4


def _escaped_size(text: str) -> int:
    """Count UTF-8 bytes between the quotes of a JSON string.

    Args:
        text (str): Message text or a tool identifier.

    Returns:
        int: Escaped byte count excluding the surrounding quotes.
    """

    quoted = encode_basestring(text)
    return (len(quoted) if quoted.isascii() else len(_utf8_bytes(quoted))) - 2


def image_tokens(image: ImagePart) -> int:
    """Estimate the tokens one image costs a vision model.

    Uses Anthropic's published estimate, width x height / 750, after the downscale
    it applies to images whose long edge exceeds 1568 px. Other providers count
    images differently (OpenAI and Gemini by tiles), so this is an approximation.

    Args:
        image (ImagePart): The image's reference, which records its dimensions.

    Returns:
        int: Estimated tokens.
    """

    scale = min(1.0, _IMAGE_LONG_EDGE_PX / max(image.width, image.height))
    return math.ceil(image.width * scale * image.height * scale / 750)


def tool_schema_tokens(tool: ToolSpec) -> int:
    """Estimate one tool's schema alone, with the heuristic `estimate_context` uses.

    Args:
        tool (ToolSpec): Tool whose name, description, and input schema to measure.

    Returns:
        int: Estimated tokens.
    """

    return _payload_tokens(_tool_payload(tool))


def text_tokens(text: str) -> int:
    """Estimate plain text with the UTF-8-bytes-per-token heuristic.

    Args:
        text (str): Text to measure, without JSON quoting.

    Returns:
        int: Estimated tokens; 0 for empty text.
    """

    return math.ceil(len(_utf8_bytes(text)) / 4)


def _encoded_tools(tools: Sequence[ToolSpec]) -> bytes:
    return _json_bytes([_tool_payload(tool) for tool in tools]) if tools else b"[]"


def _tool_payload(tool: ToolSpec) -> dict[str, object]:
    return {
        "name": tool.name,
        "description": tool.description,
        "input_schema": tool.input_schema,
    }


def _message_image_tokens(message: Message) -> int:
    return sum(image_tokens(image) for image in message.images or ())


def _message_payload(message: Message) -> dict[str, object]:
    payload: dict[str, object] = {"role": message.role, "content": message.content}
    if message.images:
        # Image identity, so the fingerprint changes when an image does; their
        # cost is counted separately from these few characters.
        payload["images"] = [image.sha256 for image in message.images]
    if message.tool_call_id is not None:
        payload["tool_call_id"] = message.tool_call_id
    if message.tool_name is not None:
        payload["tool_name"] = message.tool_name
    if message.tool_calls:
        payload["tool_calls"] = [
            call.model_dump(mode="json", exclude_none=True) for call in message.tool_calls
        ]
    return payload


def _payload_tokens(payload: object) -> int:
    return math.ceil(len(_json_bytes(payload)) / 4)


_CONTEXT_ENCODER = json.JSONEncoder(ensure_ascii=False, separators=(",", ":"), sort_keys=True)


def _json_bytes(payload: object) -> bytes:
    return _utf8_bytes(_CONTEXT_ENCODER.encode(payload))


def _utf8_bytes(text: str) -> bytes:
    """Encode valid Unicode normally and preserve lone surrogates as JSON escapes."""

    return text.encode("utf-8", errors="backslashreplace")


__all__ = [
    "build_context_budget",
    "context_fingerprint",
    "estimate_context",
    "estimate_context_budget",
    "message_tokens",
    "observe_context",
    "text_tokens",
    "tool_schema_tokens",
    "trailing_context_estimate",
]
