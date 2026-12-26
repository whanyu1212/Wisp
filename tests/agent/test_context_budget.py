"""Unit tests for request context estimation, observation fingerprints, and budgets."""

from __future__ import annotations

import json
import math
from hashlib import sha256
from unittest.mock import Mock

import pytest
from pydantic import BaseModel, ConfigDict, Field

from wisp.agent import context_budget
from wisp.agent.context_budget import (
    build_context_budget,
    context_fingerprint,
    estimate_context,
    estimate_context_budget,
    image_tokens,
    message_tokens,
    observe_context,
)
from wisp.events import ContextBudget, ContextObservation, ImagePart, ToolCallSnapshot
from wisp.messages import Message, NativeOutput
from wisp.providers.base import ToolSpec


def test_estimate_counts_system_messages_and_tools() -> None:
    messages = (
        Message(role="system", content="system"),
        Message(role="user", content="hello"),
    )
    tools = (
        ToolSpec(
            name="lookup",
            description="Look up a value",
            input_schema={"type": "object", "properties": {"key": {"type": "string"}}},
        ),
    )

    initial = estimate_context(messages, tools)
    continued = estimate_context(
        (
            *messages,
            Message(role="tool", content="a large tool result" * 20, tool_call_id="call-1"),
        ),
        tools,
    )

    assert initial.method == "utf8_bytes_div_4_v2"
    assert initial.system_tokens > 0
    assert initial.message_tokens > 0
    assert initial.tool_schema_tokens > 0
    assert initial.total_tokens == (
        initial.system_tokens + initial.message_tokens + initial.tool_schema_tokens
    )
    assert continued.message_tokens > initial.message_tokens
    assert continued.total_tokens > initial.total_tokens


def _serialized_tokens(payload: object) -> int:
    text = json.dumps(payload, ensure_ascii=False, separators=(",", ":"), sort_keys=True)
    return math.ceil(len(text.encode("utf-8")) / 4)


def test_observed_prefix_plus_trailing_estimate() -> None:
    prefix = (Message(role="system", content="system"), Message(role="user", content="hello"))
    trailing = Message(role="assistant", content="world 🌍")
    observation = observe_context(
        prefix,
        provider="test",
        model="model",
        input_tokens=123,
    )

    budget = estimate_context_budget(
        (*prefix, trailing),
        context_window=1_000,
        reserve_tokens=100,
        observation=observation,
        provider="test",
        model="model",
    )

    trailing_tokens = estimate_context((trailing,)).total_tokens
    assert budget.observed_tokens == 123
    assert budget.observed_is_current is True
    assert budget.trailing_estimated_tokens == trailing_tokens
    assert budget.effective_tokens == 123 + trailing_tokens
    assert budget.accounting_method == "provider_observed_plus_estimate"
    assert budget.remaining_tokens == 1_000 - 100 - 123 - trailing_tokens


def test_observed_budget_encodes_each_payload_once(monkeypatch: pytest.MonkeyPatch) -> None:
    messages = (
        Message(role="system", content="policy"),
        Message(role="user", content="question"),
        Message(role="assistant", content="answer"),
    )
    tools = (ToolSpec(name="read", description="Read", input_schema={"type": "object"}),)
    observation = observe_context(messages[:2], tools, provider="p", model="m", input_tokens=41)
    message_payload = Mock(wraps=context_budget._message_payload)
    tool_payload = Mock(wraps=context_budget._tool_payload)
    monkeypatch.setattr(context_budget, "_message_payload", message_payload)
    monkeypatch.setattr(context_budget, "_tool_payload", tool_payload)

    budget = estimate_context_budget(
        messages,
        tools,
        context_window=None,
        reserve_tokens=0,
        observation=observation,
        provider="p",
        model="m",
    )

    assert budget.observed_is_current
    assert message_payload.call_count == len(messages)
    assert tool_payload.call_count == len(tools)


@pytest.mark.parametrize("length", [0, 1, 2, 3, 5])
def test_batch_boundaries_preserve_array_bytes(
    length: int, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(context_budget, "_MESSAGE_BATCH_SIZE", 2)
    message = Message(role="user", content='escaped " 🌏 \ud800')
    messages = [message] * length
    payload = [{"role": "user", "content": message.content}] * length
    array = json.dumps(payload, ensure_ascii=False, separators=(",", ":"), sort_keys=True)
    encoded = array.encode("utf-8", errors="backslashreplace")
    canonical = b'{"messages":' + encoded + b',"tools":[]}'

    assert context_fingerprint(messages) == sha256(canonical).hexdigest()
    assert estimate_context(messages).total_tokens == (math.ceil(len(encoded) / 4) if length else 0)


@pytest.mark.parametrize("prefix_size", [0, 1, 2, 3, 4, 5])
def test_budget_matches_canonical_arrays_across_prefixes(prefix_size: int) -> None:
    image = _image("a", 1000, 1000)
    call = ToolCallSnapshot(call_id="1", name="read", arguments={"z": "🌏", "a": [1, 2, 1e-7]})
    messages = (
        Message(role="user", content="look", images=(image,)),
        Message(role="system", content="policy"),
        Message(role="assistant", content="", tool_calls=(call,)),
        Message(role="tool", content="result", tool_call_id="1", tool_name="read"),
        Message(role="system", content="more"),
    )
    tools = (ToolSpec(name="read", description="Read", input_schema={"type": "object"}),)
    payloads = [
        {"role": "user", "content": "look", "images": [image.sha256]},
        {"role": "system", "content": "policy"},
        {"role": "assistant", "content": "", "tool_calls": [call.model_dump(exclude_none=True)]},
        {"role": "tool", "content": "result", "tool_call_id": "1", "tool_name": "read"},
        {"role": "system", "content": "more"},
    ]
    schemas = [{"name": "read", "description": "Read", "input_schema": {"type": "object"}}]
    canonical = json.dumps(
        {"messages": payloads[:prefix_size], "tools": schemas},
        ensure_ascii=False,
        separators=(",", ":"),
        sort_keys=True,
    )
    observation = observe_context(
        messages[:prefix_size], tools, provider="p", model="m", input_tokens=41
    )
    assert observation.context_fingerprint == sha256(canonical.encode()).hexdigest()

    budget = estimate_context_budget(
        messages,
        tools,
        context_window=None,
        reserve_tokens=0,
        observation=observation,
        provider="p",
        model="m",
    )

    assert budget.estimate.system_tokens == _serialized_tokens([payloads[1], payloads[4]])
    assert budget.estimate.message_tokens == _serialized_tokens(
        [payloads[0], payloads[2], payloads[3]]
    ) + image_tokens(image)
    assert budget.estimate.tool_schema_tokens == _serialized_tokens(schemas)
    assert budget.effective_tokens == 41 + estimate_context(messages[prefix_size:]).total_tokens

    # Any earlier checkpoint can be continued without changing the observation
    # or rounding estimates separately on either side of the split.
    for split in range(prefix_size + 1):
        prefix = context_budget.ContextPrefix().extended(messages[:split])
        tail = messages[split:]
        assert prefix.estimate(tail, tools) == budget.estimate
        assert (
            estimate_context_budget(
                tail,
                tools,
                context_window=None,
                reserve_tokens=0,
                observation=observation,
                provider="p",
                model="m",
                prefix=prefix,
            )
            == budget
        )
        assert not estimate_context_budget(
            tail,
            (),
            context_window=None,
            reserve_tokens=0,
            observation=observation,
            provider="p",
            model="m",
            prefix=prefix,
        ).observed_is_current


def test_measured_prefix_cannot_hide_an_earlier_observation() -> None:
    messages = (Message(role="user", content="hello"),)
    observation = observe_context((), provider="p", model=None, input_tokens=10)
    with pytest.raises(ValueError, match="past the observed request"):
        estimate_context_budget(
            (),
            context_window=None,
            reserve_tokens=0,
            observation=observation,
            provider="p",
            prefix=context_budget.ContextPrefix().extended(messages),
        )


def test_shorter_history_discards_observation() -> None:
    messages = (Message(role="user", content="new"),)
    observation = observe_context(messages * 2, provider="p", model="m", input_tokens=77)
    budget = estimate_context_budget(
        messages,
        context_window=None,
        reserve_tokens=0,
        observation=observation,
        provider="p",
        model="m",
    )

    assert budget.estimate == estimate_context(messages)
    assert budget.observed_is_current is False
    assert budget.trailing_estimated_tokens is None


@pytest.mark.parametrize("change", ["prefix", "tools", "provider", "model"])
def test_stale_observation_uses_full_estimate(change: str) -> None:
    prefix = (Message(role="user", content="hello"),)
    tools = (ToolSpec(name="read", description="Read", input_schema={"type": "object"}),)
    observation = observe_context(prefix, tools, provider="test", model="model", input_tokens=10)
    messages = (Message(role="user", content="changed"),) if change == "prefix" else prefix
    active_tools = (
        (ToolSpec(name="grep", description="Search", input_schema={"type": "object"}),)
        if change == "tools"
        else tools
    )
    provider = "other" if change == "provider" else "test"
    model = "other" if change == "model" else "model"

    budget = estimate_context_budget(
        messages,
        active_tools,
        context_window=100,
        reserve_tokens=10,
        observation=observation,
        provider=provider,
        model=model,
    )

    assert budget.observed_is_current is False
    assert budget.estimate == estimate_context(messages, active_tools)
    assert budget.trailing_estimated_tokens is None
    assert budget.effective_tokens == budget.estimate.total_tokens
    assert budget.accounting_method == "fully_estimated"


@pytest.mark.parametrize(
    "content",
    ["plain ASCII", "漢字かな", "👩‍💻🚀", "e\u0301", "ASCII と emoji 🌍"],
    ids=["ascii", "cjk", "emoji-zwj", "combining-mark", "mixed"],
)
def test_messages_use_utf8_size(content: str) -> None:
    payload = [{"role": "user", "content": content}]

    first = estimate_context((Message(role="user", content=content),))
    second = estimate_context((Message(role="user", content=content),))

    assert first == second
    assert first.message_tokens == _serialized_tokens(payload)
    assert first.message_tokens >= math.ceil(
        len(json.dumps(payload, ensure_ascii=False, separators=(",", ":"), sort_keys=True)) / 4
    )


def test_estimate_and_fingerprint_escape_lone_surrogates() -> None:
    content = "invalid surrogate: \ud800"
    payload = [{"role": "user", "content": content}]
    serialized = json.dumps(payload, ensure_ascii=False, separators=(",", ":"), sort_keys=True)
    expected_tokens = math.ceil(len(serialized.encode("utf-8", errors="backslashreplace")) / 4)
    message = Message(role="user", content=content)

    estimate = estimate_context((message,))
    first_fingerprint = context_fingerprint((message,))

    assert estimate.message_tokens == expected_tokens
    assert first_fingerprint == context_fingerprint((message,))


def test_every_payload_uses_utf8_size() -> None:
    messages = (
        Message(role="system", content="系统 🌐"),
        Message(role="user", content="質問 e\u0301"),
        Message(role="tool", content="結果 ✅", tool_call_id="呼出"),
    )
    tool = ToolSpec(
        name="検索",
        description="探す 🔎",
        input_schema={"type": "object", "properties": {"値": {"type": "string"}}},
    )

    estimate = estimate_context(messages, (tool,))

    assert estimate.system_tokens == _serialized_tokens([{"role": "system", "content": "系统 🌐"}])
    assert estimate.message_tokens == _serialized_tokens(
        [
            {"role": "user", "content": "質問 e\u0301"},
            {"role": "tool", "content": "結果 ✅", "tool_call_id": "呼出"},
        ]
    )
    assert estimate.tool_schema_tokens == _serialized_tokens(
        [
            {
                "name": "検索",
                "description": "探す 🔎",
                "input_schema": {
                    "type": "object",
                    "properties": {"値": {"type": "string"}},
                },
            }
        ]
    )
    assert estimate.total_tokens == (
        estimate.system_tokens + estimate.message_tokens + estimate.tool_schema_tokens
    )


def test_native_output_keeps_fingerprint() -> None:
    """Rows reloaded with saved provider items keep the same context identity."""

    plain = Message(role="assistant", content="answer", response_id="response-1")
    native = plain.model_copy(
        update={
            "native_output": NativeOutput(
                provider="openai-codex",
                model="gpt-test",
                items=({"type": "reasoning", "encrypted_content": "e"},),
            )
        }
    )

    assert context_fingerprint([native]) == context_fingerprint([plain])


def test_unicode_context_fingerprint_remains_compatible() -> None:
    messages = (
        Message(role="system", content="系统"),
        Message(role="user", content="café 👩‍💻 e\u0301"),
    )
    tools = (
        ToolSpec(
            name="検索",
            description="探す 🔎",
            input_schema={"type": "object", "properties": {"値": {"type": "string"}}},
        ),
    )

    assert context_fingerprint(messages, tools) == (
        "6b0bd768cecdf716c02766c3fdc84a68853b1b9cdc86b49355caba3980e1c2cd"
    )


def test_allows_unknown_models_and_tracks_reserve() -> None:
    estimate = estimate_context((Message(role="user", content="x" * 400),))

    unknown = build_context_budget(estimate, context_window=None, reserve_tokens=16)
    constrained = build_context_budget(estimate, context_window=100, reserve_tokens=16)

    assert unknown.context_window is None
    assert unknown.remaining_tokens is None
    assert unknown.over_budget is None
    assert constrained.remaining_tokens == 100 - 16 - estimate.total_tokens
    assert constrained.over_budget is (constrained.remaining_tokens <= 0)


def _image(sha: str, width: int, height: int) -> ImagePart:
    return ImagePart(
        media_type="image/png", sha256=sha * 64, byte_size=10, width=width, height=height
    )


@pytest.mark.parametrize(
    ("width", "height", "tokens"),
    [(750, 1, 1), (1000, 1000, 1334), (3136, 1568, math.ceil(1568 * 784 / 750))],
    ids=["tiny", "under-limit", "downscaled"],
)
def test_image_token_estimate(width: int, height: int, tokens: int) -> None:
    assert image_tokens(_image("a", width, height)) == tokens


def test_images_count_toward_budget() -> None:
    text_only = Message(role="user", content="look")
    with_image = Message(role="user", content="look", images=(_image("a", 1000, 1000),))
    other_image = Message(role="user", content="look", images=(_image("b", 1000, 1000),))

    assert message_tokens(with_image) >= message_tokens(text_only) + 1334
    assert (
        estimate_context([with_image]).message_tokens
        >= estimate_context([text_only]).message_tokens + 1334
    )
    assert context_fingerprint([with_image]) != context_fingerprint([other_image])
    assert context_fingerprint([with_image]) != context_fingerprint([text_only])


@pytest.mark.parametrize("padding", range(4))
def test_single_message_sizes_match_canonical_json(padding: int) -> None:
    text = '雪🌍\n"\\\t\x00\x1f' + "x" * padding
    simple = ToolCallSnapshot(
        call_id=text, name="read", arguments={"path": text}, provider_call_id="excluded"
    )
    nested = ToolCallSnapshot(
        call_id="2", name="shell", arguments={"values": [1e-7, None, True]}, parse_error=text
    )
    legacy = ToolCallSnapshot(call_id="3", name="read", arguments={"path": "\ud800"})
    messages = (
        Message(role="user", content=text),
        Message(role="system", content="bad \ud800" + text),
        Message(role="tool", content=text, tool_name="", tool_call_id=""),
        Message(role="tool", content=text, tool_name=text, tool_call_id=text),
        Message(role="assistant", content=text, tool_calls=(simple, simple)),
        Message(role="assistant", content=text, tool_calls=(simple, nested)),
        Message(role="assistant", content=text, tool_calls=(legacy,)),
    )
    for message in messages:
        payload = message.model_dump(
            mode="json",
            include={"role", "content", "tool_call_id", "tool_name", "tool_calls"},
            exclude_none=True,
        )
        canonical = json.dumps(payload, ensure_ascii=False, sort_keys=True, separators=(",", ":"))
        size = len(canonical.encode("utf-8", errors="backslashreplace"))
        assert message_tokens(message) == math.ceil(size / 4)


def test_loop_cache_matches_fresh_measurements_across_boundaries() -> None:
    cache = context_budget.RequestContextCache()
    image = _image("b", 1100, 500)
    history = (
        Message(role="system", content="a"),
        Message(role="user", content="hello", images=(image,)),
        Message(role="system", content="more"),
        Message(role="assistant", content="reply"),
        Message(role="user", content="next", images=(image,)),
    )
    tools = (ToolSpec(name="read", description="Read", input_schema={"type": "object"}),)

    def budget(
        messages: tuple[Message, ...],
        observation: ContextObservation,
        active: context_budget.RequestContextCache | None,
    ) -> ContextBudget:
        return estimate_context_budget(
            messages,
            tools,
            context_window=4000,
            reserve_tokens=12,
            observation=observation,
            provider="p",
            model="m",
            cache=active,
        )

    # Append after a response without usage, then move the observation back,
    # replace an equally long history and finally truncate it.
    for messages, cut in [
        (history[:3], 2),
        (history, 2),
        (history, 1),
        (history, 0),
        (history, 5),
        (history[::-1], 4),
        (history[:1], 4),
        ((), 0),
    ]:
        observation = observe_context(
            history[:cut], tools, provider="p", model="m", input_tokens=42
        )

        assert budget(messages, observation, cache) == budget(messages, observation, None)

    with pytest.raises(ValueError, match="complete request"):
        estimate_context_budget(
            history,
            context_window=None,
            reserve_tokens=0,
            prefix=context_budget.ContextPrefix(),
            cache=cache,
        )


def test_loop_cache_rechecks_mutable_arguments_and_schemas() -> None:
    cache = context_budget.RequestContextCache()
    call = ToolCallSnapshot(call_id="1", name="lookup", arguments={"values": [1, {"nested": 0.0}]})
    messages = (Message(role="assistant", content="", tool_calls=(call,)),)
    tools = (ToolSpec(name="lookup", description="Lookup", input_schema={"type": "object"}),)

    def capture() -> ContextObservation:
        return observe_context(
            messages, tools, provider="p", model="m", input_tokens=42, cache=cache
        )

    initial = capture()

    class OptionalValue(BaseModel):
        model_config = ConfigDict(serialize_by_alias=True)
        field: str | None = Field(default=None, serialization_alias="value")

    class Measurement(BaseModel):
        model_config = ConfigDict(ser_json_inf_nan="strings")
        x: float

    for value in [
        Measurement(x=math.inf),
        {"x": "Infinity"},
        True,
        1.0,
        "longer text",
        OptionalValue(),
        {"field": None},
        OptionalValue(field="text"),
        {"field": "text"},
        "\ud800",
        "\ud801",
        77,
    ]:
        # Change the same nested list, including values that compare equal in Python.
        values = call.arguments["values"]
        assert isinstance(values, list)
        values[0] = value
        budget = estimate_context_budget(
            messages, tools, context_window=1000, reserve_tokens=0, cache=cache
        )
        assert budget.estimate == estimate_context(messages, tools)
        current = capture()
        assert current.context_fingerprint == context_fingerprint(messages, tools)
        assert current.context_fingerprint != initial.context_fingerprint

    tools[0].input_schema["properties"] = {"value": {"type": "integer"}}
    budget = estimate_context_budget(
        messages,
        tools,
        context_window=1000,
        reserve_tokens=0,
        observation=current,
        provider="p",
        model="m",
        cache=cache,
    )
    assert not budget.observed_is_current
    assert budget.estimate == estimate_context(messages, tools)
    assert capture().context_fingerprint == context_fingerprint(messages, tools)


def test_flat_call_encoding_matches_sorted_json_at_batch_boundaries(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(context_budget, "_MESSAGE_BATCH_SIZE", 2)
    text = "".join(chr(i) for i in range(128)) + "🦀\u2028"
    call = ToolCallSnapshot(
        call_id="c",
        name="read",
        arguments={"z": text, "a": "α"},
        provider_call_id="private",
        parse_error="⚠",
    )
    messages = (
        Message(role="user", content=text, images=(_image("a", 200, 200),)),
        Message(role="assistant", content=text, tool_calls=(call,)),
        Message(role="tool", content=text, tool_call_id="c", tool_name="read"),
    )
    payloads = [
        {"role": "user", "content": text, "images": ["a" * 64]},
        {
            "role": "assistant",
            "content": text,
            "tool_calls": [call.model_dump(mode="json", exclude_none=True)],
        },
        {"role": "tool", "content": text, "tool_call_id": "c", "tool_name": "read"},
    ]
    canonical = json.dumps(
        {"messages": payloads, "tools": []},
        ensure_ascii=False,
        separators=(",", ":"),
        sort_keys=True,
    )
    assert context_fingerprint(messages) == sha256(canonical.encode()).hexdigest()


def test_extended_calls_keep_sorted_fields_and_recheck_mutable_data() -> None:
    class ExtendedCall(ToolCallSnapshot):
        details: dict[str, str]

    call = ExtendedCall(call_id="1", name="read", arguments={}, details={"z": "x", "a": "y"})
    messages = (Message(role="assistant", content="", tool_calls=(call,)),)
    cache = context_budget.RequestContextCache()
    for value in ("x", "changed"):
        call.details["z"] = value
        payload = {
            "role": "assistant",
            "content": "",
            "tool_calls": [call.model_dump(mode="json", exclude_none=True)],
        }
        encoded = json.dumps(
            {"messages": [payload], "tools": []}, sort_keys=True, separators=(",", ":")
        )
        observation = observe_context(
            messages, provider="p", model=None, input_tokens=1, cache=cache
        )
        assert observation.context_fingerprint == sha256(encoded.encode()).hexdigest()
