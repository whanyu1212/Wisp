"""Provider history reuse across statistics refreshes."""

from __future__ import annotations

from dataclasses import replace
from pathlib import Path

import anyio
import pytest

from wisp.agent.context_budget import estimate_context, observe_context
from wisp.coding import stats_history
from wisp.coding.session import CodingSession
from wisp.events import ImagePart, ToolCallSnapshot
from wisp.messages import Message
from wisp.messages.history import normalize_provider_history
from wisp.providers.fake import FakeProvider
from wisp.sessions.jsonl import JsonlSessionStore


class _ReplayProvider(FakeProvider):
    def __init__(self) -> None:
        self.replayed: list[str] = []
        self.native = False

    def supports_structured_tool_replacement(self, *, effort: str | None) -> bool:
        return self.native or effort == "high"

    def replays_saved_tool_exchange(self, message: Message, *, model: str | None) -> bool:
        self.replayed.append(message.content)
        return model == "saved"


def _turn(label: str) -> tuple[Message, ...]:
    call = ToolCallSnapshot(call_id="same-id", name="read", arguments={"path": label})
    return (
        Message(role="user", content="inspect"),
        Message(role="assistant", content=label, tool_calls=(call,)),
        Message(role="tool", content=label * 20, tool_call_id=call.call_id),
        Message(role="assistant", content="done"),
    )


def test_stats_reuse_closed_exchanges_and_recheck_late_results(tmp_path: Path) -> None:
    store = JsonlSessionStore(tmp_path)
    session = store.create()
    provider = _ReplayProvider()
    agent = CodingSession(provider=provider, sessions=store, prompt_messages=(), tools=())

    async def scenario() -> None:
        first = _turn("first")
        second = _turn("second")
        for message in (*first, *second[:2]):
            await session.append_message(message)
        initial = await agent.get_session_stats(session)
        assert provider.replayed == ["first"]
        assert initial == await agent.get_session_stats(session)
        assert provider.replayed == ["first"]

        await session.append_message(second[2])
        updated = await agent.get_session_stats(session)
        assert provider.replayed == ["first", "second"]
        assert updated.context.estimate == estimate_context(
            normalize_provider_history((*first, *second[:3]))
        )
        # Another result invalidates the previously complete exchange.
        await session.append_message(second[2])
        invalid = await agent.get_session_stats(session)
        assert invalid.context.estimate == estimate_context(
            normalize_provider_history((*first, *second[:3], second[2]))
        )

    anyio.run(scenario)


@pytest.mark.parametrize("batch_rows", [1, 2, 3, 4, 256])
def test_stats_match_one_shot_across_exchanges_and_observations(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, batch_rows: int
) -> None:
    monkeypatch.setattr(stats_history, "_BATCH_ROWS", batch_rows)
    store = JsonlSessionStore(tmp_path)
    session = store.create()
    provider = _ReplayProvider()
    prompt = (Message(role="system", content="rules"),)
    agent = CodingSession(provider=provider, sessions=store, prompt_messages=prompt, tools=())
    history = (*_turn("first"), *_turn("second"))
    portable = (*prompt, *normalize_provider_history(history))

    async def scenario() -> None:
        for message in history:
            await session.append_message(message)
        assert (await agent.get_session_stats(session)).context.estimate == estimate_context(
            portable
        )
        # An earlier observation can end inside an already measured batch.
        observation = observe_context(portable[:3], provider="fake", model="fake", input_tokens=41)
        reply = Message(role="assistant", content="reply", context_observation=observation)
        await session.append_message(reply)
        stats = await agent.get_session_stats(session)
        assert stats.context.observed_is_current
        assert (
            stats.context.effective_tokens
            == 41 + estimate_context((*portable[3:], reply)).total_tokens
        )
        assert stats == await agent.get_session_stats(session)

    anyio.run(scenario)


def test_stats_invalidate_changed_provider_policy_and_prompt(tmp_path: Path) -> None:
    store = JsonlSessionStore(tmp_path)
    session = store.create()
    provider = _ReplayProvider()
    agent = CodingSession(provider=provider, sessions=store, prompt_messages=(), tools=())
    history = (*_turn("first"), Message(role="user", content="next"))

    async def check(*, native: bool) -> None:
        normalized = normalize_provider_history(history, native_tool_history=native)
        stats = await agent.get_session_stats(session)
        assert stats.context.estimate == estimate_context(
            (*(agent.prompt_messages or ()), *normalized)
        )

    async def scenario() -> None:
        for message in history:
            await session.append_message(message)
        await check(native=False)
        provider.native = True
        await check(native=True)
        provider.native = False
        await check(native=False)
        agent.reconfigure(replace(agent.configuration, model="saved"))
        await check(native=True)
        agent.reconfigure(replace(agent.configuration, provider=FakeProvider()))
        await check(native=False)
        agent.prompt_messages = (Message(role="system", content="updated instructions"),)
        await check(native=False)

    anyio.run(scenario)


def test_custom_prompt_image_measurements_are_refreshed(tmp_path: Path) -> None:
    store = JsonlSessionStore(tmp_path)
    session = store.create()
    image = ImagePart(media_type="image/png", sha256="a" * 64, byte_size=100, width=50, height=20)
    prompt = Message(role="user", content="inspect", images=(image,))
    question = Message(role="user", content="question")
    agent = CodingSession(
        provider=FakeProvider(), sessions=store, prompt_messages=(prompt,), tools=()
    )

    async def scenario() -> None:
        await session.append_message(question)
        await agent.get_session_stats(session)
        # A fingerprint uses the image hash, while estimates also use dimensions.
        changed = prompt.model_copy(update={"images": (image.model_copy(update={"width": 1500}),)})
        agent.prompt_messages = (changed,)
        updated = await agent.get_session_stats(session)
        assert updated.context.estimate == estimate_context((changed, question))

    anyio.run(scenario)


def test_cancelled_history_batch_does_not_reuse_partial_measurements(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(stats_history, "_BATCH_ROWS", 2)
    store = JsonlSessionStore(tmp_path)
    session = store.create()
    scope: anyio.CancelScope

    class CancellingProvider(_ReplayProvider):
        def replays_saved_tool_exchange(self, message: Message, *, model: str | None) -> bool:
            if not self.replayed:
                anyio.from_thread.run_sync(scope.cancel)
            return super().replays_saved_tool_exchange(message, model=model)

    provider = CancellingProvider()
    agent = CodingSession(provider=provider, sessions=store, prompt_messages=(), tools=())
    history = (*_turn("first"), *_turn("second"))

    async def scenario() -> None:
        nonlocal scope
        for message in history:
            await session.append_message(message)
        with anyio.CancelScope() as scope:
            await agent.get_session_stats(session)
            pytest.fail("cancelled history was returned")
        assert scope.cancelled_caught
        assert provider.replayed == ["first"]
        retried = await agent.get_session_stats(session)
        assert retried.context.estimate == estimate_context(normalize_provider_history(history))

    anyio.run(scenario)


def test_late_result_moves_across_cached_batch_boundary(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(stats_history, "_BATCH_ROWS", 2)
    store = JsonlSessionStore(tmp_path)
    session = store.create()
    agent = CodingSession(provider=FakeProvider(), sessions=store, prompt_messages=(), tools=())

    async def scenario() -> None:
        user, call, result, done = _turn("late")
        for message in (user, call, done):
            await session.append_message(message)
        await agent.get_session_stats(session)
        # Replay moves the late result immediately after the cached call.
        await session.append_message(result)
        updated = await agent.get_session_stats(session)
        assert updated.context.estimate == estimate_context(
            normalize_provider_history((user, call, result, done))
        )

    anyio.run(scenario)
