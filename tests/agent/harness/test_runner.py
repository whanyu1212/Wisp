"""AgentHarness transcript ownership, snapshots, offsets, and run lifecycle across invocations."""

from __future__ import annotations

import json
from collections.abc import AsyncGenerator, Sequence
from datetime import datetime, timedelta, tzinfo

import anyio
import pytest

import wisp.agent.harness.runner as agent_harness_module
from tests.agent.harness.support import (
    RecordingToolExecutor,
    append_nested_path,
    build_harness,
    message_with_nested_arguments,
)
from tests.agent.loop.support import completed_stream, tool_call_stream
from tests.support.agent_runtime import (
    assert_turn_terminals,
)
from wisp.agent.harness import AgentHarness, AgentHarnessConfig
from wisp.agent.loop import AgentLoopConfig, AgentLoopEvent
from wisp.events import (
    MessageCompleted,
    QueueMessageInjected,
    QueueUpdated,
    ToolCallSnapshot,
    TurnCompleted,
    TurnStarted,
)
from wisp.messages import Message, NativeOutput
from wisp.providers.base import (
    ToolSpec,
)
from wisp.providers.events import (
    ProviderResponseCompleted,
    ProviderResponseFailed,
    ProviderResponseStarted,
    ProviderTextDelta,
    ProviderToolCallCompleted,
    ToolCall,
)
from wisp.providers.fake import ScriptedProvider


@pytest.mark.parametrize(
    ("support", "effort", "expects_native"),
    [(True, None, True), (False, None, False), (None, None, False), (True, "high", False)],
)
def test_native_history_requires_explicit_opt_in(
    support: bool | None,
    effort: str | None,
    expects_native: bool,
) -> None:
    class CapabilityProvider(ScriptedProvider):
        if support is not None:

            def supports_structured_tool_replacement(self, *, effort: str | None) -> bool:
                return support and effort is None

    provider = CapabilityProvider(
        [[ProviderResponseStarted(model="test"), ProviderResponseCompleted(content="done")]]
    )
    messages = (
        Message(role="user", content="search"),
        Message(
            role="assistant",
            content="checking",
            tool_calls=(
                ToolCallSnapshot(call_id="call-1", name="lookup", arguments={"query": "wisp"}),
            ),
        ),
        Message(
            role="tool",
            content="found it",
            tool_call_id="call-1",
            tool_name="lookup",
            is_error=False,
        ),
    )
    harness = AgentHarness(
        AgentHarnessConfig(
            provider=provider,
            tool_executor=RecordingToolExecutor(),
            effort=effort,
        ),
        messages=messages,
    )

    async def run() -> None:
        _events = [event async for event in harness.prompt("what next?")]

    anyio.run(run)

    replayed = provider.calls[0].messages
    if expects_native:
        assert [message.role for message in replayed] == [
            "user",
            "assistant",
            "tool",
            "user",
        ]
        assert replayed[1].tool_calls is not None
    else:
        assert [message.role for message in replayed] == ["user", "assistant", "user"]
        assert json.loads(replayed[1].content)["type"] == "wisp.portable_tool_exchange"


def test_continue_replays_completed_tool_turn() -> None:
    class OpaqueProvider(ScriptedProvider):
        def supports_structured_tool_replacement(self, *, effort: str | None) -> bool:
            del effort
            return False

    provider = OpaqueProvider(
        [[ProviderResponseStarted(model="test"), ProviderResponseCompleted(content="continued")]]
    )
    harness = build_harness(
        provider,
        messages=(
            Message(role="user", content="search"),
            Message(
                role="assistant",
                content="checking",
                tool_calls=(
                    ToolCallSnapshot(
                        call_id="call-1",
                        name="lookup",
                        arguments={"query": "wisp"},
                    ),
                ),
            ),
            Message(
                role="tool",
                content="found it",
                tool_call_id="call-1",
                tool_name="lookup",
            ),
            Message(role="assistant", content="done"),
        ),
    )

    async def run() -> None:
        _events = [event async for event in harness.continue_()]

    anyio.run(run)

    replayed = provider.calls[0].messages
    assert [message.role for message in replayed] == [
        "user",
        "assistant",
        "assistant",
    ]
    assert json.loads(replayed[1].content)["type"] == "wisp.portable_tool_exchange"
    assert replayed[2].content == "done"


@pytest.mark.parametrize("entry_point", ["constructor", "append", "replace"])
def test_transcript_inputs_and_snapshots_detached(entry_point: str) -> None:
    original = message_with_nested_arguments(role="assistant")
    expected = original.model_copy(deep=True)
    if entry_point == "constructor":
        harness = build_harness(ScriptedProvider([]), messages=(original,))
    else:
        harness = build_harness(ScriptedProvider([]))
        if entry_point == "append":
            harness.append_message(original)
        else:
            harness.replace_messages((original,))
    append_nested_path(original)
    assert harness.messages == (expected,)
    snapshot = harness.messages
    append_nested_path(snapshot[0])
    assert harness.messages == (expected,)
    assert harness.messages[0].tool_calls is not None
    assert harness.messages[0].tool_calls[0].provider_call_id == "native-call"


def test_portable_history_skips_discarded_tool_copies(monkeypatch: pytest.MonkeyPatch) -> None:
    provider = ScriptedProvider([completed_stream("done")])
    call = message_with_nested_arguments(role="assistant")
    result = Message(role="tool", tool_call_id="nested", tool_name="read", content="saved")
    harness = build_harness(provider, messages=(call, result))

    # The harness owns its copy already. Neither raw row reaches this provider.
    original = Message.model_copy
    copied_roles: list[str] = []

    def record_copy(
        self: Message, *, update: dict[str, object] | None = None, deep: bool = False
    ) -> Message:
        if self.tool_calls or self.role == "tool":
            copied_roles.append(self.role)
        return original(self, update=update, deep=deep)

    async def run() -> None:
        with monkeypatch.context() as patch:
            patch.setattr(Message, "model_copy", record_copy)
            async for _ in harness.prompt("next"):
                pass

    anyio.run(run)
    assert (
        json.loads(provider.calls[0].messages[0].content)["type"] == "wisp.portable_tool_exchange"
    )
    assert not copied_roles
    assert harness.messages[:2] == (call, result)


@pytest.mark.parametrize("native", [False, True])
def test_replay_hook_and_provider_cannot_mutate_transcript(native: bool) -> None:
    class ReplayProvider(ScriptedProvider):
        def replays_saved_tool_exchange(self, message: Message, *, model: str | None) -> bool:
            append_nested_path(message)
            return native

    provider = ReplayProvider([completed_stream("done")])
    call = message_with_nested_arguments(role="assistant")
    result = Message(role="tool", tool_call_id="nested", tool_name="read", content="saved")
    harness = build_harness(provider, messages=(call, result))

    async def run() -> None:
        async for _ in harness.prompt("next"):
            pass

    anyio.run(run)
    sent = provider.calls[0].messages
    if native:
        append_nested_path(sent[0])
        sent[1].model_fields_set.clear()
    else:
        assert json.loads(sent[0].content)["type"] == "wisp.portable_tool_exchange"
    sent[-1].model_fields_set.clear()
    assert harness.messages[:2] == (call, result)
    assert harness.messages[1].model_fields_set == result.model_fields_set
    assert "content" in harness.messages[2].model_fields_set


def test_flat_call_snapshot_isolates_arguments_and_field_sets() -> None:
    call = ToolCallSnapshot(
        call_id="lookup",
        name="search",
        arguments={"query": "text", "limit": 2},
        provider_call_id="provider-id",
    )
    original = Message(role="assistant", content="", tool_calls=(call,))
    harness = build_harness(ScriptedProvider([]), messages=(original,))
    call.arguments.clear()
    call.model_fields_set.clear()
    first = harness.messages[0]
    assert first.tool_calls
    first.tool_calls[0].arguments.clear()
    first.tool_calls[0].model_fields_set.clear()
    second = harness.messages[0]
    assert second.tool_calls
    retained = second.tool_calls[0]
    assert retained.arguments == {"query": "text", "limit": 2}
    assert retained.model_fields_set == {"call_id", "name", "arguments", "provider_call_id"}
    assert retained.provider_call_id == "provider-id"


def test_transcript_detaches_native_replay_and_model_metadata() -> None:
    prompt = Message(role="system", content="system", prompt_cache_boundary=True)
    output = NativeOutput(provider="test", model="model", items=({"parts": ["saved"]},))
    reply = Message(role="assistant", content="done", native_output=output)
    harness = build_harness(ScriptedProvider([]), messages=(prompt, reply))

    prompt.model_fields_set.clear()
    output.items[0]["parts"] = []
    first, second = harness.messages
    assert first.prompt_cache_boundary
    assert "prompt_cache_boundary" in first.model_fields_set
    assert second.native_output is not None
    parts = second.native_output.items[0]["parts"]
    assert isinstance(parts, list)
    parts.append("changed")
    first.model_fields_set.clear()

    saved_prompt, saved_reply = harness.messages
    assert "prompt_cache_boundary" in saved_prompt.model_fields_set
    assert saved_reply.native_output is not None
    assert saved_reply.native_output.items == ({"parts": ["saved"]},)


@pytest.mark.parametrize("role", ["user", "assistant", "tool"])
def test_transcript_detaches_custom_time_zone(role: str) -> None:
    class MutableZone(tzinfo):
        offset = timedelta()

        def utcoffset(self, dt: datetime | None) -> timedelta:
            return self.offset

    zone = MutableZone()
    created_at = datetime(2026, 1, 1, tzinfo=zone)
    if role == "assistant":
        message = message_with_nested_arguments(role="assistant").model_copy(
            update={"created_at": created_at}
        )
    elif role == "tool":
        message = Message(
            role="tool", content="saved", tool_call_id="orphan", created_at=created_at
        )
    else:
        message = Message(role="user", content="hello", created_at=created_at)
    provider = ScriptedProvider([completed_stream("done")])
    harness = build_harness(provider, messages=(message,))
    zone.offset = timedelta(hours=1)
    assert harness.messages[0].created_at.utcoffset() == timedelta()

    async def run() -> None:
        async for _ in harness.prompt("next"):
            pass

    anyio.run(run)
    sent_zone = provider.calls[0].messages[0].created_at.tzinfo
    assert isinstance(sent_zone, MutableZone)
    sent_zone.offset = timedelta(hours=2)
    assert harness.messages[0].created_at.utcoffset() == timedelta()


@pytest.mark.parametrize("flat", [False, True])
def test_transcript_detaches_runtime_tool_metadata(flat: bool) -> None:
    message = message_with_nested_arguments(role="assistant")
    assert message.tool_calls
    if flat:
        message.tool_calls[0].arguments.clear()
    metadata = ["saved"]
    vars(message.tool_calls[0])["_metadata"] = metadata
    harness = build_harness(ScriptedProvider([]), messages=(message,))
    metadata.clear()
    calls = harness.messages[0].tool_calls
    assert calls
    assert vars(calls[0])["_metadata"] == ["saved"]


def test_transcript_detaches_metadata_referencing_tool_calls() -> None:
    message = message_with_nested_arguments(role="assistant")
    vars(message)["_saved_calls"] = message.tool_calls
    harness = build_harness(ScriptedProvider([]), messages=(message,))
    append_nested_path(message)
    snapshot = harness.messages[0]
    assert vars(snapshot)["_saved_calls"] == snapshot.tool_calls


def test_prompt_snapshots_input_before_run() -> None:
    provider = ScriptedProvider(
        [[ProviderResponseStarted(model="test"), ProviderResponseCompleted(content="done")]]
    )
    harness = build_harness(provider)
    original = message_with_nested_arguments(role="user")
    expected = original.model_copy(deep=True)
    events = harness.prompt_message(original)
    append_nested_path(original)
    assert harness.messages == ()
    assert not harness.is_running

    async def run() -> None:
        async for _ in events:
            pass

    anyio.run(run)
    assert provider.calls[0].messages == (expected,)
    assert harness.messages[0] == expected
    append_nested_path(provider.calls[0].messages[0])
    assert harness.messages[0] == expected


@pytest.mark.parametrize("close_at_completion", [False, True])
def test_detaches_completion_before_exposing(close_at_completion: bool) -> None:
    call = ToolCall(call_id="call", name="read", arguments={"paths": ["original.txt"]})
    provider = ScriptedProvider(
        [
            tool_call_stream(call),
            [ProviderResponseStarted(model="test"), ProviderResponseCompleted(content="done")],
        ]
    )
    harness = build_harness(
        provider,
        tools=(ToolSpec(name="read", description="Read", input_schema={"type": "object"}),),
    )

    async def run() -> None:
        events = harness.prompt("read")
        async for event in events:
            if isinstance(event, MessageCompleted) and event.tool_calls:
                expected = harness.messages[-1]
                paths = event.tool_calls[0].arguments["paths"]
                assert isinstance(paths, list)
                paths.append("changed.txt")
                assert harness.messages[-1] == expected
                if close_at_completion:
                    await events.aclose()
                    break
        retained = next(message for message in harness.messages if message.tool_calls)
        assert retained.tool_calls is not None
        assert retained.tool_calls[0].arguments == {"paths": ["original.txt"]}
        assert not harness.is_running

    anyio.run(run)


def test_requeued_message_joins_next_drain() -> None:
    provider = ScriptedProvider(
        [
            [ProviderResponseStarted(model="test"), ProviderResponseCompleted(content=str(index))]
            for index in range(3)
        ]
    )
    harness = build_harness(provider)
    harness.set_steering_mode("all")
    harness.steer("first")
    harness.steer("second")

    async def run() -> None:
        injected: list[str] = []
        boundaries: list[tuple[str, ...]] = []
        async for event in harness.prompt("start"):
            if isinstance(event, QueueMessageInjected):
                injected.append(event.content)
                if event.content == "first":
                    removed = harness.pop_latest_steering()
                    assert removed is not None
                    harness.steer_message(removed)
            elif isinstance(event, QueueUpdated):
                boundaries.append(event.steering)
        assert injected == ["first", "second"]
        assert boundaries == [("second",), ()]

    anyio.run(run)


def test_prompt_appends_without_mutating_snapshots() -> None:
    initial = Message(role="system", content="system prompt")
    provider = ScriptedProvider([completed_stream("hello", response_id=None)])
    harness = build_harness(provider, messages=(initial,))
    before = harness.messages

    async def run() -> list[object]:
        return [event async for event in harness.prompt("hi")]

    events = anyio.run(run)

    assert before == (initial,)
    assert [(message.role, message.content) for message in harness.messages] == [
        ("system", "system prompt"),
        ("user", "hi"),
        ("assistant", "hello"),
    ]
    assert [(message.role, message.content) for message in provider.calls[0].messages] == [
        ("system", "system prompt"),
        ("user", "hi"),
    ]
    assert [event.type for event in events] == [
        "turn.started",
        "context.estimated",
        "message.started",
        "message.delta",
        "message.completed",
        "turn.completed",
    ]
    assert harness.is_running is False


def test_continue_adds_no_user_message() -> None:
    existing = Message(role="user", content="previous")
    provider = ScriptedProvider(
        [
            [
                ProviderResponseStarted(model="test"),
                ProviderResponseCompleted(content="continued"),
            ]
        ]
    )
    harness = build_harness(provider, messages=(existing,))

    async def run() -> None:
        _events = [event async for event in harness.continue_()]

    anyio.run(run)

    assert [(message.role, message.content) for message in harness.messages] == [
        ("user", "previous"),
        ("assistant", "continued"),
    ]
    assert provider.calls[0].messages == (existing,)


def test_keeps_tool_result_order_across_runs() -> None:
    call = ToolCall(
        call_id="call-1",
        name="lookup",
        arguments={"query": "wisp"},
        response_id="response-1",
    )
    provider = ScriptedProvider(
        [
            [
                ProviderResponseStarted(model="test", response_id="response-1"),
                ProviderTextDelta(delta="checking "),
                ProviderToolCallCompleted(tool_call=call),
                ProviderResponseCompleted(
                    content="checking ",
                    tool_calls=(call,),
                    response_id="response-1",
                    finish_reason="tool_calls",
                ),
            ],
            completed_stream("done", response_id="response-2"),
            completed_stream("follow-up", response_id="response-3"),
        ]
    )
    executor = RecordingToolExecutor("found it")
    harness = build_harness(
        provider,
        executor=executor,
        tools=(
            ToolSpec(
                name="lookup",
                description="Look something up.",
                input_schema={"type": "object"},
            ),
        ),
    )

    async def run() -> None:
        _first_events = [event async for event in harness.prompt("search")]
        _second_events = [event async for event in harness.prompt("what next?")]

    anyio.run(run)

    assert executor.calls == [call]
    assert [(message.role, message.content) for message in harness.messages] == [
        ("user", "search"),
        ("assistant", "checking "),
        ("tool", "found it"),
        ("assistant", "done"),
        ("user", "what next?"),
        ("assistant", "follow-up"),
    ]
    tool_call_message = harness.messages[1]
    assert tool_call_message.response_id == "response-1"
    assert tool_call_message.finish_reason == "tool_calls"
    assert tool_call_message.tool_calls is not None
    assert [snapshot.call_id for snapshot in tool_call_message.tool_calls] == ["call-1"]
    tool_message = harness.messages[2]
    assert tool_message.tool_call_id == "call-1"
    assert tool_message.tool_name == "lookup"
    assert tool_message.is_error is False
    final_message = harness.messages[3]
    assert final_message.response_id == "response-2"
    assert final_message.finish_reason == "stop"
    assert final_message.tool_calls == ()
    assert provider.calls[1].tool_results[0].output == "found it"
    replayed = provider.calls[2].messages
    assert [(message.role, message.content) for message in replayed[::2]] == [
        ("user", "search"),
        ("assistant", "done"),
    ]
    assert (replayed[-1].role, replayed[-1].content) == ("user", "what next?")
    portable_exchange = replayed[1]
    assert portable_exchange.role == "assistant"
    assert portable_exchange.tool_calls is None
    payload = json.loads(portable_exchange.content)
    assert payload["type"] == "wisp.portable_tool_exchange"
    assert payload["assistant_content"] == "checking "
    assert payload["calls"][0]["result"]["output"] == "found it"


def test_replay_drops_empty_tool_call_assistant() -> None:
    call = ToolCall(
        call_id="call-1",
        name="lookup",
        arguments={"query": "wisp"},
        response_id="response-1",
    )
    provider = ScriptedProvider(
        [
            tool_call_stream(call, response_id="response-1"),
            [
                ProviderResponseStarted(model="test", response_id="response-2"),
                ProviderResponseCompleted(content="done", response_id="response-2"),
            ],
            [
                ProviderResponseStarted(model="test", response_id="response-3"),
                ProviderResponseCompleted(content="follow-up", response_id="response-3"),
            ],
        ]
    )
    harness = build_harness(
        provider,
        executor=RecordingToolExecutor("found it"),
        tools=(
            ToolSpec(
                name="lookup",
                description="Look something up.",
                input_schema={"type": "object"},
            ),
        ),
    )

    async def run() -> None:
        _first_events = [event async for event in harness.prompt("search")]
        _second_events = [event async for event in harness.prompt("what next?")]

    anyio.run(run)

    assert harness.messages[1].tool_calls is not None
    assert harness.messages[1].content == ""
    replayed = provider.calls[2].messages
    assert [message.role for message in replayed] == ["user", "assistant", "assistant", "user"]
    payload = json.loads(replayed[1].content)
    assert payload["type"] == "wisp.portable_tool_exchange"
    assert payload["assistant_content"] == ""
    assert payload["calls"][0]["result"]["output"] == "found it"


def test_repairs_interrupted_call_before_request() -> None:
    provider = ScriptedProvider(
        [
            [
                ProviderResponseStarted(model="test"),
                ProviderResponseCompleted(content="recovered"),
            ]
        ]
    )
    harness = build_harness(
        provider,
        messages=(
            Message(role="user", content="read the file"),
            Message(
                role="assistant",
                content="",
                tool_calls=(
                    ToolCallSnapshot(
                        call_id="call-1",
                        name="read",
                        arguments={"path": "README.md"},
                    ),
                ),
                finish_reason="tool_calls",
            ),
        ),
    )

    async def run() -> None:
        _events = [event async for event in harness.prompt("what happened?")]

    anyio.run(run)

    repair = harness.messages[2]
    assert repair.role == "tool"
    assert repair.tool_call_id == "call-1"
    assert repair.tool_name == "read"
    assert repair.is_error is True
    replayed = provider.calls[0].messages
    assert [message.role for message in replayed] == ["user", "assistant", "user"]
    payload = json.loads(replayed[1].content)
    assert payload["type"] == "wisp.portable_tool_exchange"
    result = payload["calls"][0]["result"]
    assert result["is_error"] is True
    assert result["output"] == (
        "Tool call interrupted before completion; execution outcome is unknown."
    )


@pytest.mark.parametrize("field", ["turn_offset", "tool_iteration_offset"])
@pytest.mark.parametrize("value", [-1, True, 1.5])
def test_invalid_offsets_keep_transcript_for_retry(field: str, value: object) -> None:
    provider = ScriptedProvider(
        [[ProviderResponseStarted(model="test"), ProviderResponseCompleted(content="done")]]
    )
    interrupted = Message(
        role="assistant",
        content="",
        tool_calls=(ToolCallSnapshot(call_id="pending", name="read", arguments={}),),
    )
    harness = build_harness(provider, messages=(interrupted,))
    harness.steer("queued")
    before = harness.messages
    queued = harness.queued_messages

    async def run() -> None:
        stream = harness.prompt("invalid", **{field: value})  # type: ignore[arg-type]
        # Creating the stream must not append the prompt before validation runs.
        assert harness.messages == before
        with pytest.raises(ValueError, match=field):
            await anext(stream)
        assert harness.messages == before
        assert harness.queued_messages == queued
        assert not harness.is_running
        assert not harness.cancel()
        assert provider.calls == []
        harness.clear_queues()
        events = [event async for event in harness.prompt("retry")]
        assert isinstance(events[-1], TurnCompleted)
        assert events[-1].outcome == "completed"
        assert not harness.is_running

    anyio.run(run)


def test_history_failure_releases_run_state() -> None:
    class FailingReplayProvider(ScriptedProvider):
        fail_preparation = True

        def supports_structured_tool_replacement(self, *, effort: str | None) -> bool:
            if self.fail_preparation:
                raise RuntimeError("history preparation failed")
            return True

    provider = FailingReplayProvider(
        [[ProviderResponseStarted(model="test"), ProviderResponseCompleted(content="done")]]
    )
    harness = build_harness(provider)
    harness.follow_up("queued")
    queued = harness.queued_messages

    async def run() -> None:
        with pytest.raises(RuntimeError, match="history preparation failed"):
            await anext(harness.prompt("accepted"))
        assert not harness.is_running
        assert not harness.cancel()
        assert [message.content for message in harness.messages] == ["accepted"]
        assert harness.queued_messages == queued
        provider.fail_preparation = False
        harness.clear_queues()
        events = [event async for event in harness.continue_()]
        assert isinstance(events[-1], TurnCompleted)
        assert events[-1].outcome == "completed"
        assert not harness.is_running

    anyio.run(run)


@pytest.mark.parametrize("exit_mode", ["close", "error"])
def test_cleanup_failure_releases_run_state(
    monkeypatch: pytest.MonkeyPatch, exit_mode: str
) -> None:
    async def failing_loop(
        config: AgentLoopConfig, *, messages: Sequence[Message]
    ) -> AsyncGenerator[AgentLoopEvent, None]:
        try:
            yield TurnStarted(turn=1)
            raise ValueError("execution failed")
        finally:
            raise RuntimeError("cleanup failed")

    provider = ScriptedProvider(
        [[ProviderResponseStarted(model="test"), ProviderResponseCompleted(content="done")]]
    )
    harness = build_harness(provider)

    async def run() -> None:
        with monkeypatch.context() as patch:
            patch.setattr(agent_harness_module, "run_agent_loop", failing_loop)
            events = harness.prompt("first")
            assert isinstance(await anext(events), TurnStarted)
            with pytest.raises(RuntimeError, match="cleanup failed") as raised:
                if exit_mode == "close":
                    await events.aclose()
                else:
                    await anext(events)
            if exit_mode == "error":
                assert isinstance(raised.value.__context__, ValueError)
            assert not harness.is_running
            assert not harness.cancel()
        retry = [event async for event in harness.prompt("retry")]
        assert isinstance(retry[-1], TurnCompleted)
        assert retry[-1].outcome == "completed"

    anyio.run(run)


def test_rejects_overlapping_runs_until_close() -> None:
    provider = ScriptedProvider(
        [
            [
                ProviderResponseStarted(model="test"),
                ProviderResponseCompleted(content="done"),
            ]
        ]
    )
    harness = build_harness(provider)

    async def run() -> None:
        first = harness.prompt("first")
        first_event = await anext(first)
        assert first_event.type == "turn.started"
        assert harness.is_running

        overlapping = harness.prompt("second")
        with pytest.raises(RuntimeError, match="already running"):
            await anext(overlapping)
        with pytest.raises(RuntimeError, match="already running"):
            harness.append_message(Message(role="user", content="injected"))
        with pytest.raises(RuntimeError, match="already running"):
            harness.replace_messages(())
        with pytest.raises(RuntimeError, match="already running"):
            harness.replace_config(harness.config)

        steering_update = harness.steer("adjust this run")
        follow_up_update = harness.follow_up("then summarize")
        assert steering_update.steering == ("adjust this run",)
        assert follow_up_update.follow_up == ("then summarize",)

        assert [(message.role, message.content) for message in harness.messages] == [
            ("user", "first")
        ]
        await first.aclose()

    anyio.run(run)

    assert harness.is_running is False
    harness.replace_messages((Message(role="user", content="restored"),))
    harness.append_message(Message(role="assistant", content="ready"))
    harness.replace_config(harness.config)
    assert [(message.role, message.content) for message in harness.messages] == [
        ("user", "restored"),
        ("assistant", "ready"),
    ]


def test_drops_empty_failed_completion() -> None:
    provider = ScriptedProvider(
        [
            [
                ProviderResponseStarted(model="test"),
                ProviderResponseFailed(message="provider failed"),
            ]
        ]
    )
    harness = build_harness(provider)

    async def run() -> list[object]:
        return [event async for event in harness.prompt("initial")]

    events = anyio.run(run)

    assert any(event.type == "message.completed" and event.content == "" for event in events)
    assert [(message.role, message.content) for message in harness.messages] == [
        ("user", "initial")
    ]


@pytest.mark.parametrize("entry_point", ["prompt", "prompt_message", "continue_"])
@pytest.mark.parametrize("tool_iteration_offset", [1, 2])
def test_offsets_keep_turns_and_tool_limit(entry_point: str, tool_iteration_offset: int) -> None:
    call = ToolCall(call_id="call-1", name="lookup", arguments={})
    provider = ScriptedProvider(
        [
            tool_call_stream(call, content="checking"),
            [ProviderResponseStarted(model="test"), ProviderResponseCompleted(content="done")],
        ]
    )
    executor = RecordingToolExecutor()
    harness = AgentHarness(
        AgentHarnessConfig(
            provider=provider,
            tool_executor=executor,
            tools=(
                ToolSpec(name="lookup", description="Look up", input_schema={"type": "object"}),
            ),
            max_tool_iterations=2,
        ),
        messages=(Message(role="user", content="existing task"),),
    )

    async def run() -> list[object]:
        offsets = {"turn_offset": 7, "tool_iteration_offset": tool_iteration_offset}
        if entry_point == "prompt":
            stream = harness.prompt("next task", **offsets)
        elif entry_point == "prompt_message":
            stream = harness.prompt_message(Message(role="user", content="next task"), **offsets)
        else:
            stream = harness.continue_(**offsets)
        events: list[object] = []
        if tool_iteration_offset == 2:
            with pytest.raises(RuntimeError, match="Maximum tool iterations exceeded: 2"):
                async for event in stream:
                    events.append(event)
        else:
            events.extend([event async for event in stream])
        return events

    events = anyio.run(run)
    exhausted = tool_iteration_offset == 2
    assert executor.calls == ([] if exhausted else [call])
    assert [event.turn for event in events if isinstance(event, TurnStarted)] == (
        [8] if exhausted else [8, 9]
    )
    terminal = events[-1]
    assert isinstance(terminal, TurnCompleted)
    assert terminal.outcome == ("failed" if exhausted else "completed")
    assert not harness.is_running
    assert not harness.cancel()
    assert_turn_terminals(events)


def test_rejects_non_user_prompt_messages() -> None:
    harness = build_harness(ScriptedProvider([]))

    with pytest.raises(ValueError, match="require a user message"):
        harness.prompt_message(Message(role="assistant", content="not a prompt"))
