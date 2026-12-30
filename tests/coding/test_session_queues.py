from __future__ import annotations

import gc
import sys
import threading
import weakref
from collections.abc import Callable, Sequence
from dataclasses import replace
from pathlib import Path
from typing import Never, cast

import anyio
import pytest

from wisp.coding import stats
from wisp.coding.session import CodingSession, _run_stats_worker
from wisp.events import (
    AgentStarted,
    ContextEstimate,
    QueueKind,
    QueueMessageInjected,
    QueueMode,
    WispEvent,
)
from wisp.messages import Message
from wisp.providers import base as provider_base
from wisp.providers.base import ToolSpec
from wisp.providers.events import (
    ProviderResponseCompleted,
    ProviderResponseStarted,
)
from wisp.providers.fake import FakeProvider, ScriptedProvider
from wisp.runtime.event_bus import EventBus
from wisp.sessions.entries import (
    SessionEntry,
)
from wisp.sessions.jsonl import JsonlSessionStore, SessionStatsSnapshot


def test_accepts_and_persists_steering_from_agent_start(tmp_path: Path) -> None:
    async def run_agent() -> tuple[list[WispEvent], tuple[Message, ...], CodingSession]:
        provider = ScriptedProvider(
            [
                [
                    ProviderResponseStarted(model="test"),
                    ProviderResponseCompleted(content="first answer"),
                ],
                [
                    ProviderResponseStarted(model="test"),
                    ProviderResponseCompleted(content="steered answer"),
                ],
            ]
        )
        store = JsonlSessionStore(tmp_path)
        session = store.create()
        event_bus = EventBus()
        agent = CodingSession(provider=provider, sessions=store, events=event_bus)

        async def queue_at_start(event: WispEvent) -> None:
            assert event.type == "agent.started"
            update = await agent.steer("change direction")
            assert update.steering == ("change direction",)

        event_bus.on("agent.started", queue_at_start)
        events = [event async for event in agent.run("initial", session=session)]
        with pytest.raises(RuntimeError, match="no active agent run"):
            await agent.steer("too late")
        return events, session.read_context_messages(), agent

    events, messages, agent = anyio.run(run_agent)

    assert [
        (message.role, message.content) for message in messages if message.role != "system"
    ] == [
        ("user", "initial"),
        ("assistant", "first answer"),
        ("user", "change direction"),
        ("assistant", "steered answer"),
    ]
    assert any(
        isinstance(event, QueueMessageInjected)
        and event.kind == "steering"
        and event.content == "change direction"
        for event in events
    )


def test_rejects_steering_after_last_turn(tmp_path: Path) -> None:
    provider = ScriptedProvider(
        [[ProviderResponseStarted(model="test"), ProviderResponseCompleted(content="answer")]]
    )
    store = JsonlSessionStore(tmp_path)
    event_bus = EventBus()
    agent = CodingSession(provider=provider, sessions=store, events=event_bus)
    rejected: list[str] = []

    async def steer_while_saving(event: WispEvent) -> None:
        # No turn remains to deliver it, so the message must not be accepted
        # into a queue that only the next run would drain.
        with pytest.raises(RuntimeError, match="no active agent run") as error:
            await agent.steer("too late for this run")
        rejected.append(str(error.value))

    event_bus.on("session.saved", steer_while_saving)

    async def run() -> None:
        async for _event in agent.run("question"):
            pass

    anyio.run(run)

    assert len(rejected) == 1
    assert agent.queue_state().steering == ()


def test_queue_state_is_safe_while_idle(tmp_path: Path) -> None:
    agent = CodingSession(provider=FakeProvider(), sessions=JsonlSessionStore(tmp_path))

    state = agent.queue_state()

    assert state.steering == ()
    assert state.follow_up == ()
    assert state.steering_mode == "one_at_a_time"
    assert state.follow_up_mode == "one_at_a_time"
    with pytest.raises(RuntimeError, match="no active agent run"):
        agent.set_queue_mode("steering", "all")
    with pytest.raises(RuntimeError, match="no active agent run"):
        agent.pop_queue("steering")
    with pytest.raises(RuntimeError, match="no active agent run"):
        agent.clear_queue()


def test_state_snapshot_uses_effective_config_without_io(
    tmp_path: Path,
) -> None:
    store = JsonlSessionStore(tmp_path)
    default_agent = CodingSession(provider=FakeProvider(), sessions=store)
    configured_agent = CodingSession(
        provider=FakeProvider(),
        sessions=store,
        model="configured-model",
        effort="high",
        auto_compaction_enabled=False,
    )

    assert default_agent.state_snapshot().model_dump() == {
        "provider": "fake",
        "model": "fake",
        "mode": "build",
        "effort": None,
        "auto_compaction_enabled": True,
        "web_search": False,
        "steering_mode": "one_at_a_time",
        "follow_up_mode": "one_at_a_time",
        "pending_steering_count": 0,
        "pending_follow_up_count": 0,
    }
    assert configured_agent.state_snapshot().model_dump() == {
        "provider": "fake",
        "model": "configured-model",
        "mode": "build",
        "effort": "high",
        "auto_compaction_enabled": False,
        "web_search": False,
        "steering_mode": "one_at_a_time",
        "follow_up_mode": "one_at_a_time",
        "pending_steering_count": 0,
        "pending_follow_up_count": 0,
    }
    assert tuple(tmp_path.iterdir()) == ()


def test_cancelled_session_stats_releases_operation_lock(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    async def scenario() -> None:
        store = JsonlSessionStore(tmp_path)
        session = store.create()
        await session.append_message(Message(role="user", content="previous"))
        agent = CodingSession(provider=FakeProvider(), sessions=store)
        started = threading.Event()
        release = threading.Event()
        original_read = session.read_stats_snapshot

        def slow_read() -> SessionStatsSnapshot:
            started.set()
            release.wait(timeout=5)
            return original_read()

        monkeypatch.setattr(session, "read_stats_snapshot", slow_read)
        cancelled = anyio.Event()
        cancel_scope = anyio.CancelScope()

        async def read_stats() -> None:
            try:
                with cancel_scope:
                    await agent.get_session_stats(session)
            finally:
                cancelled.set()

        async with anyio.create_task_group() as task_group:
            task_group.start_soon(read_stats)
            await anyio.to_thread.run_sync(started.wait)
            cancel_scope.cancel()
            try:
                with anyio.fail_after(1):
                    await cancelled.wait()
                    await agent.get_session_stats()
            finally:
                release.set()

    anyio.run(scenario)


def test_queue_facade_delegates_to_active_harness(tmp_path: Path) -> None:
    async def run_agent() -> None:
        provider = ScriptedProvider(
            [[ProviderResponseStarted(model="test"), ProviderResponseCompleted(content="done")]]
        )
        store = JsonlSessionStore(tmp_path)
        event_bus = EventBus()
        agent = CodingSession(provider=provider, sessions=store, events=event_bus)

        async def exercise_queue_facade(event: WispEvent) -> None:
            if event.type != "agent.started":
                return
            assert agent.queue_state().steering == ()
            assert agent.set_queue_mode("steering", "all").steering_mode == "all"
            assert agent.set_queue_mode("follow_up", "all").follow_up_mode == "all"
            assert (await agent.steer("steer one")).steering == ("steer one",)
            assert (await agent.follow_up("follow one")).follow_up == ("follow one",)
            snapshot = agent.state_snapshot()
            assert snapshot.steering_mode == "all"
            assert snapshot.follow_up_mode == "all"
            assert snapshot.pending_steering_count == 1
            assert snapshot.pending_follow_up_count == 1
            assert agent.queue_state().steering == ("steer one",)
            assert agent.queue_state().follow_up == ("follow one",)
            popped, pop_state = agent.pop_queue("steering")
            assert popped is not None
            assert popped.content == "steer one"
            assert pop_state.steering == ()
            assert (await agent.steer("steer two")).steering == ("steer two",)
            cleared_follow_up, follow_up_state = agent.clear_queue("follow_up")
            assert [message.content for message in cleared_follow_up.follow_up] == ["follow one"]
            assert follow_up_state.follow_up == ()
            cleared_all, final_state = agent.clear_queue()
            assert [message.content for message in cleared_all.steering] == ["steer two"]
            assert cleared_all.follow_up == ()
            assert final_state.steering == ()
            assert final_state.follow_up == ()
            assert final_state.steering_mode == "all"
            assert final_state.follow_up_mode == "all"

        event_bus.on("agent.started", exercise_queue_facade)
        _events = [event async for event in agent.run("initial")]

    anyio.run(run_agent)


def test_queue_facade_rejects_invalid_kind_and_mode(
    tmp_path: Path,
) -> None:
    async def run_agent() -> None:
        provider = ScriptedProvider(
            [[ProviderResponseStarted(model="test"), ProviderResponseCompleted(content="done")]]
        )
        event_bus = EventBus()
        agent = CodingSession(
            provider=provider,
            sessions=JsonlSessionStore(tmp_path),
            events=event_bus,
        )

        def exercise_invalid_inputs(event: WispEvent) -> None:
            if event.type != "agent.started":
                return
            with pytest.raises(ValueError, match="Unsupported queue kind"):
                agent.set_queue_mode(cast(QueueKind, "unknown"), "all")
            with pytest.raises(ValueError, match="Unsupported queue kind"):
                agent.pop_queue(cast(QueueKind, "unknown"))
            with pytest.raises(ValueError, match="Unsupported queue kind"):
                agent.clear_queue(cast(QueueKind, "unknown"))
            with pytest.raises(ValueError, match="Unsupported queue mode"):
                agent.set_queue_mode("steering", cast(QueueMode, "invalid"))

        event_bus.on("agent.started", exercise_invalid_inputs)
        _events = [event async for event in agent.run("initial")]

    anyio.run(run_agent)


def test_retains_unconsumed_queues_for_same_session_retry(
    tmp_path: Path,
) -> None:
    async def run_agent() -> tuple[list[WispEvent], tuple[Message, ...]]:
        provider = ScriptedProvider(
            [
                [ProviderResponseStarted(model="test"), RuntimeError("provider failed")],
                [
                    ProviderResponseStarted(model="test"),
                    ProviderResponseCompleted(content="other session answer"),
                ],
                [
                    ProviderResponseStarted(model="test"),
                    ProviderResponseCompleted(content="retry answer"),
                ],
                [
                    ProviderResponseStarted(model="test"),
                    ProviderResponseCompleted(content="steered answer"),
                ],
                [
                    ProviderResponseStarted(model="test"),
                    ProviderResponseCompleted(content="follow-up answer"),
                ],
            ]
        )
        store = JsonlSessionStore(tmp_path)
        session = store.create()
        event_bus = EventBus()
        agent = CodingSession(provider=provider, sessions=store, events=event_bus)
        queued = False

        async def queue_once(event: WispEvent) -> None:
            nonlocal queued
            if not queued:
                queued = True
                agent.set_queue_mode("steering", "all")
                agent.set_queue_mode("follow_up", "all")
                await agent.steer("retained steering one")
                await agent.steer("retained steering two")
                await agent.follow_up("retained follow-up one")
                await agent.follow_up("retained follow-up two")

        event_bus.on("agent.started", queue_once)
        with pytest.raises(RuntimeError, match="provider failed"):
            _failed_events = [event async for event in agent.run("first", session=session)]

        assert agent.queue_state().steering == ("retained steering one", "retained steering two")
        assert agent.queue_state().steering_mode == "all"
        assert agent.queue_state(session).follow_up == (
            "retained follow-up one",
            "retained follow-up two",
        )
        assert agent.queue_state(session).follow_up_mode == "all"
        entry_count_before_snapshot = len(session.read_entries())
        retained_snapshot = agent.state_snapshot(session)
        assert retained_snapshot.steering_mode == "all"
        assert retained_snapshot.follow_up_mode == "all"
        assert retained_snapshot.pending_steering_count == 2
        assert retained_snapshot.pending_follow_up_count == 2
        assert len(session.read_entries()) == entry_count_before_snapshot
        assert agent.queue_state(session).steering == (
            "retained steering one",
            "retained steering two",
        )
        assert agent.queue_state(session).follow_up == (
            "retained follow-up one",
            "retained follow-up two",
        )
        assert all(
            message.content
            not in {
                "retained steering one",
                "retained steering two",
                "retained follow-up one",
                "retained follow-up two",
            }
            for message in session.read_context_messages()
        )

        other_session = store.create()
        checked_other_active_state = False

        def assert_explicit_session_state_while_other_session_runs(event: WispEvent) -> None:
            nonlocal checked_other_active_state
            if not isinstance(event, AgentStarted) or event.session_id != other_session.session_id:
                return
            checked_other_active_state = True
            assert agent.queue_state().steering == ()
            assert agent.queue_state(session).steering == (
                "retained steering one",
                "retained steering two",
            )
            assert agent.queue_state(session).steering_mode == "all"
            assert agent.queue_state(session).follow_up == (
                "retained follow-up one",
                "retained follow-up two",
            )
            assert agent.queue_state(session).follow_up_mode == "all"

        event_bus.on("agent.started", assert_explicit_session_state_while_other_session_runs)
        other_events = [event async for event in agent.run("other", session=other_session)]
        assert checked_other_active_state
        assert not any(isinstance(event, QueueMessageInjected) for event in other_events)

        events = [
            event
            async for event in agent.run(
                "retry",
                session=session,
                history=session.read_context_messages(),
            )
        ]
        return events, session.read_context_messages()

    events, messages = anyio.run(run_agent)

    assert [
        (event.kind, event.content) for event in events if isinstance(event, QueueMessageInjected)
    ] == [
        ("steering", "retained steering one"),
        ("steering", "retained steering two"),
        ("follow_up", "retained follow-up one"),
        ("follow_up", "retained follow-up two"),
    ]
    conversation = [
        (message.role, message.content) for message in messages if message.role != "system"
    ]
    assert conversation[-8:] == [
        ("user", "retry"),
        ("assistant", "retry answer"),
        ("user", "retained steering one"),
        ("user", "retained steering two"),
        ("assistant", "steered answer"),
        ("user", "retained follow-up one"),
        ("user", "retained follow-up two"),
        ("assistant", "follow-up answer"),
    ]


def test_cancelled_stats_finishes_a_pending_write_once(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    async def scenario() -> None:
        store = JsonlSessionStore(tmp_path)
        session = store.create()
        session.path.touch()
        agent = CodingSession(provider=FakeProvider(), sessions=store)
        message = Message(role="assistant", content="pending reply")
        agent._queue_message(session, message)
        scope = anyio.CancelScope()
        append = session.append_entry_if_current

        async def cancel_during_append(
            entry: SessionEntry, *, expected_active_leaf_id: str | None
        ) -> SessionEntry:
            scope.cancel()
            return await append(entry, expected_active_leaf_id=expected_active_leaf_id)

        monkeypatch.setattr(session, "append_entry_if_current", cancel_during_append)
        with scope:
            await agent.get_session_stats(session)
        assert scope.cancelled_caught
        assert session.read_messages() == (message,)
        assert (await agent.get_session_stats(session)).entry_count == 1

    anyio.run(scenario)


def test_stats_can_cancel_during_context_accounting(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    async def scenario() -> None:
        agent = CodingSession(provider=FakeProvider(), sessions=JsonlSessionStore(tmp_path))
        scope = anyio.CancelScope()
        estimate = stats.estimate_context

        def cancel_during_estimate(
            messages: Sequence[Message], tools: Sequence[ToolSpec]
        ) -> ContextEstimate:
            anyio.from_thread.run_sync(scope.cancel)
            return estimate(messages, tools)

        def unexpected_breakdown(**kwargs: object) -> None:
            pytest.fail("cancelled statistics continued into the context breakdown")

        with monkeypatch.context() as patch:
            patch.setattr(stats, "estimate_context", cancel_during_estimate)
            patch.setattr(stats, "build_context_breakdown", unexpected_breakdown)
            with scope:
                await agent.get_session_stats()
                pytest.fail("returned a cancelled report")
        assert scope.cancelled_caught
        assert (await agent.get_session_stats()).entry_count == 0

    anyio.run(scenario)


@pytest.mark.skipif(sys.implementation.name != "cpython", reason="CPython reference counting")
@pytest.mark.parametrize("worker_result_local", [False, True])
def test_cancelled_stats_worker_releases_session_before_cyclic_gc(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, worker_result_local: bool
) -> None:
    if worker_result_local:
        run_sync = anyio.to_thread.run_sync

        async def run_with_local(
            func: Callable[..., object], *args: object, **kwargs: object
        ) -> object:
            def worker() -> object:
                # AnyIO 4.17 keeps the result in the worker frame on the traceback.
                result = func(*args)
                return result

            return await run_sync(worker, **kwargs)

        monkeypatch.setattr(anyio.to_thread, "run_sync", run_with_local)

    async def scenario() -> None:
        store = JsonlSessionStore(tmp_path)
        agent = CodingSession(provider=FakeProvider(), sessions=store)
        session = store.create()
        await session.append_message(Message(role="user", content="saved"))
        released = threading.Event()
        retained = weakref.ref(session, lambda _: released.set())
        scope = anyio.CancelScope()

        def cancel_in_worker(messages: Sequence[Message], **kwargs: object) -> tuple[Message, ...]:
            anyio.from_thread.run_sync(scope.cancel)
            return tuple(messages)

        monkeypatch.setattr(provider_base, "normalize_provider_history", cancel_in_worker)
        with scope:
            await agent.get_session_stats(session)
            pytest.fail("returned a cancelled report")
        assert scope.cancelled_caught
        del session
        # The worker can post its result before dropping its own references.
        assert await anyio.to_thread.run_sync(released.wait, 3)
        assert retained() is None

    enabled = gc.isenabled()
    gc.disable()
    try:
        anyio.run(scenario)
    finally:
        if enabled:
            gc.enable()


@pytest.mark.skipif(sys.implementation.name != "cpython", reason="CPython reference counting")
@pytest.mark.parametrize("worker_first", [True, False])
def test_stats_worker_releases_unclaimed_cancellation(
    monkeypatch: pytest.MonkeyPatch, worker_first: bool
) -> None:
    async def scenario() -> None:
        cancelled = anyio.get_cancelled_exc_class()
        pending: list[Callable[[], object]] = []
        retained: weakref.ReferenceType[threading.Event] | None = None

        def compute() -> Never:
            nonlocal retained
            marker = threading.Event()
            retained = weakref.ref(marker)
            raise cancelled("worker")

        async def cancel_caller(func: Callable[[], object]) -> None:
            # Native task cancellation can arrive on either side of worker completion.
            if worker_first:
                func()
            else:
                pending.append(func)
            raise cancelled("caller")

        monkeypatch.setattr(anyio.to_thread, "run_sync", cancel_caller)
        with pytest.raises(cancelled, match="caller"):
            await _run_stats_worker(compute)
        if pending:
            pending.pop()()
        assert retained is not None and retained() is None

    enabled = gc.isenabled()
    gc.disable()
    try:
        anyio.run(scenario)
    finally:
        if enabled:
            gc.enable()


def test_stats_worker_preserves_cancellation_cause(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    async def scenario() -> None:
        agent = CodingSession(provider=FakeProvider(), sessions=JsonlSessionStore(tmp_path))
        cancelled = anyio.get_cancelled_exc_class()
        cause = RuntimeError("worker stopped")
        error = cancelled("stop accounting")

        def stop(messages: Sequence[Message], tools: Sequence[ToolSpec]) -> ContextEstimate:
            raise error from cause

        monkeypatch.setattr(stats, "estimate_context", stop)
        with pytest.raises(cancelled) as caught:
            await agent.get_session_stats()
        assert caught.value is error
        assert caught.value.__cause__ is cause

    anyio.run(scenario)


def test_stats_use_one_configuration_during_history_normalization(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    async def scenario() -> None:
        agent = CodingSession(
            provider=FakeProvider(),
            sessions=JsonlSessionStore(tmp_path),
            context_reserve_tokens=128,
        )
        replacement = replace(agent.configuration, model="next", context_reserve_tokens=256)

        def reconfigure(messages: Sequence[Message], **kwargs: object) -> tuple[Message, ...]:
            anyio.from_thread.run_sync(agent.reconfigure, replacement)
            return tuple(messages)

        with monkeypatch.context() as patch:
            patch.setattr(provider_base, "normalize_provider_history", reconfigure)
            assert (await agent.get_session_stats()).context.reserve_tokens == 128
        assert (await agent.get_session_stats()).context.reserve_tokens == 256

    anyio.run(scenario)
