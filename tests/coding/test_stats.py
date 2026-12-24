from __future__ import annotations

import json
from collections.abc import Callable
from decimal import Decimal
from pathlib import Path

import anyio
import pytest

from tests.support.session_entries import linked_entries
from wisp.agent.context_budget import (
    build_context_budget,
    estimate_context,
    observe_context,
)
from wisp.coding import stats as stats_module
from wisp.coding import stats_accounting
from wisp.coding.compaction import should_auto_compact
from wisp.coding.costs import billable_usage
from wisp.coding.session import CodingSession
from wisp.coding.stats import RunStats, build_session_stats
from wisp.events import (
    CompactionPolicyStatus,
    ContextEstimated,
    MessageCompleted,
    MessageStarted,
    SessionBranchSummary,
    SessionStats,
    SessionStatsReported,
    TokenUsage,
    ToolCallSnapshot,
    ToolResultReady,
    UsageCost,
    UsageCostRates,
    wisp_event_from_json,
)
from wisp.messages import CompactionRecord, Message
from wisp.providers.fake import FakeProvider
from wisp.sessions import jsonl, replay
from wisp.sessions.entries import (
    ActiveLeafSessionEntry,
    CompactionSessionEntry,
    EventSessionEntry,
    MessageSessionEntry,
    PersistedEventEnvelope,
    SessionEntry,
)
from wisp.sessions.replay import replay_session_entries
from wisp.skills.models import SkillInvocationEvidence
from wisp.tools.context import ToolContext


def _snapshot(
    entries: tuple[SessionEntry, ...],
    accounting: stats_accounting.SessionAccounting | None = None,
    check_cancelled: Callable[[], None] = lambda: None,
) -> SessionStats:
    tree = replay.resolve_session_tree(entries)
    context = replay_session_entries(entries, tree=tree)
    return build_session_stats(
        session_id="s",
        entries=entries,
        tree=tree if accounting is not None else None,
        replay=context,
        provider_messages=context.messages,
        tools=(),
        context_window=None,
        reserve_tokens=16,
        accounting=accounting,
        check_cancelled=check_cancelled,
    )


def _check_incremental_accounting(entries: tuple[SessionEntry, ...]) -> None:
    cache = stats_accounting.SessionAccounting()
    for end in range(len(entries) + 1):
        prefix = entries[:end]
        assert _snapshot(prefix, cache) == _snapshot(prefix)
    # Reusing the same cache after truncation must drop the old suffix.
    assert _snapshot(entries[:1], cache) == _snapshot(entries[:1])


def test_stats_reuse_warm_replay_and_tree(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    store = jsonl.JsonlSessionStore(tmp_path / "sessions")
    session = store.create()
    agent = CodingSession(
        provider=FakeProvider(),
        sessions=store,
        tool_context=ToolContext(cwd=tmp_path),
        trusted=True,
    )

    def unexpected_rebuild(*args: object, **kwargs: object) -> None:
        pytest.fail("statistics rebuilt a warm session replay or tree")

    async def scenario() -> None:
        await session.append_message(Message(role="user", content="one"))
        session.read_existing_run_snapshot()
        for module in (jsonl, replay, stats_module):
            monkeypatch.setattr(module, "resolve_session_tree", unexpected_rebuild)
        monkeypatch.setattr(jsonl, "replay_session_entries", unexpected_rebuild)
        first = await agent.get_session_stats(session)
        assert first.active_message_count == 1
        assert await agent.get_session_stats(session) == first

    anyio.run(scenario)


def test_stats_follow_other_writer_and_branch_navigation(tmp_path: Path) -> None:
    store = jsonl.JsonlSessionStore(tmp_path)
    session = store.create()
    agent = CodingSession(provider=FakeProvider(), sessions=store, prompt_messages=())

    async def scenario() -> None:
        user = await session.append_message(Message(role="user", content="one"))
        assert (await agent.get_session_stats(session)).active_message_count == 1
        other = store.load(session.session_id)
        answer = await other.append_message(Message(role="assistant", content="answer"))
        original = await agent.get_session_stats(session)
        assert original.active_message_count == original.entry_count == 2

        await session.navigate_tree(user.id, expected_active_leaf_id=answer.id)
        assert (await agent.get_session_stats(session)).active_message_count == 0
        alternate = await session.append_message(Message(role="user", content="new question"))
        branched = await agent.get_session_stats(session)
        assert branched.entry_count == 4
        assert branched.active_message_count == 1
        assert branched.branch == SessionBranchSummary(branched_from_turn=0, siblings=1)

        await other.navigate_tree(answer.id, expected_active_leaf_id=alternate.id)
        restored = await agent.get_session_stats(session)
        assert restored.entry_count == 5
        assert restored.branch == SessionBranchSummary(branches=1)
        assert restored.context_breakdown == original.context_breakdown

    anyio.run(scenario)


def test_used_skills_follow_successful_loads_and_the_active_branch_through_compaction() -> None:
    def entry(identifier: str, message: Message) -> MessageSessionEntry:
        return MessageSessionEntry(id=identifier, session_id="s", message=message)

    def invocation(name: str) -> Message:
        return Message(
            role="user",
            content="expanded instructions",
            skill_invocation=SkillInvocationEvidence(
                name=name,
                original_content=f"/skill:{name} help",
                request="help",
                content_sha256="a" * 64,
            ),
        )

    def call(identifier: str, name: str) -> ToolCallSnapshot:
        return ToolCallSnapshot(call_id=identifier, name="skill", arguments={"name": name})

    entries: tuple[SessionEntry, ...] = linked_entries(
        (
            entry("explicit", invocation("review")),
            entry(
                "calls",
                Message(
                    role="assistant",
                    content="",
                    tool_calls=(
                        call("ok", "build"),
                        call("failed", "broken"),
                        call("pending", "waiting"),
                        call("duplicate", "review"),
                        call("cancelled", "cancelled"),
                    ),
                ),
            ),
            entry(
                "success",
                Message(
                    role="tool",
                    content="instructions",
                    tool_name="skill",
                    tool_call_id="ok",
                    is_error=False,
                ),
            ),
            entry(
                "error",
                Message(
                    role="tool",
                    content="missing",
                    tool_name="skill",
                    tool_call_id="failed",
                    is_error=True,
                ),
            ),
            entry(
                "duplicate",
                Message(
                    role="tool",
                    content="instructions",
                    tool_name="skill",
                    tool_call_id="duplicate",
                    is_error=False,
                ),
            ),
            entry(
                "cancelled",
                Message(
                    role="tool", content="cancelled", tool_name="skill", tool_call_id="cancelled"
                ),
            ),
            entry("later", Message(role="user", content="continue")),
            entry("answer", Message(role="assistant", content="done", finish_reason="stop")),
            CompactionSessionEntry(
                id="compact",
                session_id="s",
                compaction=CompactionRecord(
                    summary="Previous work",
                    replaced_entry_ids=(
                        "explicit",
                        "calls",
                        "success",
                        "error",
                        "duplicate",
                        "cancelled",
                    ),
                    provider="test",
                ),
            ),
            entry("sibling", invocation("sibling-only")),
        )
    )
    entries += (
        ActiveLeafSessionEntry(
            id="switch", session_id="s", previous_leaf_id="sibling", active_leaf_id="compact"
        ),
    )
    replay = replay_session_entries(entries)
    assert all(message.skill_invocation is None for message in replay.messages)
    stats = build_session_stats(
        session_id="s",
        entries=entries,
        replay=replay,
        provider_messages=replay.messages,
        tools=(),
        context_window=10000,
        reserve_tokens=100,
    )
    assert stats.used_skill_names == ("review", "build")
    _check_incremental_accounting(entries)
    # Reading again after serialization models resume, including branch selection.
    restored = tuple(type(item).model_validate_json(item.model_dump_json()) for item in entries)
    replay = replay_session_entries(restored)
    assert build_session_stats(
        session_id="s",
        entries=restored,
        replay=replay,
        provider_messages=replay.messages,
        tools=(),
        context_window=10000,
        reserve_tokens=100,
    ).used_skill_names == ("review", "build")


def _usage(
    input_tokens: int,
    output_tokens: int,
    total_tokens: int,
    *,
    cache_read: int | None = None,
    cache_write: int | None = None,
    reasoning: int | None = None,
) -> TokenUsage:
    return TokenUsage(
        input_tokens=input_tokens,
        output_tokens=output_tokens,
        total_tokens=total_tokens,
        cache_read_input_tokens=cache_read,
        cache_write_input_tokens=cache_write,
        reasoning_output_tokens=reasoning,
    )


@pytest.mark.parametrize(
    ("enabled", "window", "observed", "current", "estimated", "expected"),
    [
        (True, 100, 79, True, 1_000, False),
        (True, 100, 80, True, 1_000, False),
        (True, 100, 81, True, 1, True),
        (False, 100, 81, True, 1_000, False),
        (True, None, None, False, 1_000_000, False),
        (True, 100, None, False, 81, True),
        (True, 100, 79, False, 81, True),
    ],
)
def test_auto_compaction_uses_strict_threshold_and_latest_count(
    enabled: bool,
    window: int | None,
    observed: int | None,
    current: bool,
    estimated: int,
    expected: bool,
) -> None:
    estimate = estimate_context((Message(role="user", content="x" * (estimated * 4)),))
    estimate = estimate.model_copy(update={"total_tokens": estimated})
    budget = build_context_budget(
        estimate,
        context_window=window,
        reserve_tokens=20,
        observed_tokens=observed,
        observed_is_current=current,
    )

    assert should_auto_compact(budget, enabled=enabled) is expected


@pytest.mark.parametrize("reserve", [100, 101, 16_384])
def test_auto_compaction_skips_when_reserve_fills_window(reserve: int) -> None:
    estimate = estimate_context((Message(role="user", content="hello"),))
    budget = build_context_budget(
        estimate,
        context_window=100,
        reserve_tokens=reserve,
    )

    assert should_auto_compact(budget, enabled=True) is False


def test_stats_ignore_saved_count_after_provider_change() -> None:
    prefix = (Message(role="user", content="hello"),)
    observation = observe_context(prefix, provider="old", model="model", input_tokens=12)
    entries: tuple[SessionEntry, ...] = (
        MessageSessionEntry(id="user", session_id="s", message=prefix[0]),
        MessageSessionEntry(
            id="assistant",
            session_id="s",
            message=Message(
                role="assistant",
                content="answer",
                finish_reason="stop",
                context_observation=observation,
            ),
        ),
    )
    entries = linked_entries(entries)
    replay = replay_session_entries(entries)

    stats = build_session_stats(
        session_id="s",
        entries=entries,
        replay=replay,
        provider_messages=replay.messages,
        tools=(),
        context_window=100,
        reserve_tokens=10,
        provider="new",
        model="model",
    )

    assert stats.context.observed_is_current is False
    assert stats.context.accounting_method == "fully_estimated"


def test_stats_report_threshold_policy_eligibility() -> None:
    entries: tuple[SessionEntry, ...] = (
        MessageSessionEntry(
            id="user-1", session_id="s", message=Message(role="user", content="one")
        ),
        MessageSessionEntry(
            id="assistant-1",
            session_id="s",
            message=Message(role="assistant", content="one answer", finish_reason="stop"),
        ),
        MessageSessionEntry(
            id="user-2", session_id="s", message=Message(role="user", content="two")
        ),
        MessageSessionEntry(
            id="assistant-2",
            session_id="s",
            message=Message(role="assistant", content="two answer", finish_reason="stop"),
        ),
    )
    entries = linked_entries(entries)
    replay = replay_session_entries(entries)

    stats = build_session_stats(
        session_id="s",
        entries=entries,
        replay=replay,
        provider_messages=replay.messages,
        tools=(),
        context_window=1_000,
        reserve_tokens=100,
    )

    assert stats.compaction == CompactionPolicyStatus(
        auto_compaction_enabled=True,
        threshold_eligible=True,
        threshold_ineligible_reason=None,
        overflow_recovery_enabled=True,
    )
    unknown_window_stats = build_session_stats(
        session_id="s",
        entries=entries,
        replay=replay,
        provider_messages=replay.messages,
        tools=(),
        context_window=None,
        reserve_tokens=100,
    )
    assert unknown_window_stats.compaction == CompactionPolicyStatus(
        threshold_ineligible_reason="model context window is unknown",
    )


@pytest.mark.parametrize(
    ("context_window", "reserve_tokens", "enabled", "reason", "overflow_enabled"),
    [
        (None, 100, True, "model context window is unknown", False),
        (100, 100, True, "reserve consumes the model window", False),
        (100, 10, True, "no compactable context prefix", False),
        (100, 10, False, "automatic compaction is disabled", False),
    ],
)
def test_stats_explain_unavailable_threshold_policy(
    context_window: int | None,
    reserve_tokens: int,
    enabled: bool,
    reason: str,
    overflow_enabled: bool,
) -> None:
    stats = build_session_stats(
        session_id=None,
        entries=(),
        replay=replay_session_entries(()),
        provider_messages=(),
        tools=(),
        context_window=context_window,
        reserve_tokens=reserve_tokens,
        auto_compaction_enabled=enabled,
    )

    assert stats.compaction.threshold_eligible is False
    assert stats.compaction.threshold_ineligible_reason == reason
    assert stats.compaction.overflow_recovery_enabled is overflow_enabled


def test_stats_events_round_trip_without_policy() -> None:
    estimate = estimate_context((Message(role="user", content="hello"),))
    budget = build_context_budget(estimate, context_window=1_000, reserve_tokens=100)
    estimated = ContextEstimated(turn=1, provider="test", model="model", budget=budget)
    stats = build_session_stats(
        session_id=None,
        entries=(),
        replay=replay_session_entries(()),
        provider_messages=(),
        tools=(),
        context_window=None,
        reserve_tokens=100,
    )
    reported = SessionStatsReported(command_id="stats-1", stats=stats)

    assert wisp_event_from_json(estimated.model_dump_json()) == estimated
    assert wisp_event_from_json(reported.model_dump_json()) == reported
    # Older writers omitted the compaction policy block; absence reads as "unknown".
    without_policy = json.loads(reported.model_dump_json())
    del without_policy["stats"]["compaction"]
    restored = wisp_event_from_json(json.dumps(without_policy))
    assert isinstance(restored, SessionStatsReported)
    assert restored.stats.compaction is None


def test_stats_sum_reported_usage_and_drop_pre_compaction_count() -> None:
    old_user = MessageSessionEntry(
        id="old-user", session_id="s", message=Message(role="user", content="a")
    )
    old_assistant = MessageSessionEntry(
        id="old-assistant",
        session_id="s",
        message=Message(
            role="assistant",
            content="b",
            finish_reason="stop",
            usage=_usage(40, 10, 75, cache_read=10, cache_write=5, reasoning=2),
        ),
    )
    retained_user = MessageSessionEntry(
        id="retained-user", session_id="s", message=Message(role="user", content="c")
    )
    retained_assistant = MessageSessionEntry(
        id="retained-assistant",
        session_id="s",
        message=Message(
            role="assistant",
            content="d",
            finish_reason="stop",
            usage=_usage(20, 5, 40, cache_read=4),
        ),
    )
    compaction = CompactionSessionEntry(
        id="compact",
        session_id="s",
        compaction=CompactionRecord(
            summary="Earlier work",
            replaced_entry_ids=("old-user", "old-assistant"),
            provider="test",
            usage=_usage(10, 5, 30, cache_write=3),
        ),
    )
    entries = (old_user, old_assistant, retained_user, retained_assistant, compaction)
    entries = linked_entries(entries)
    replay = replay_session_entries(entries)

    stats = build_session_stats(
        session_id="s",
        entries=entries,
        replay=replay,
        provider_messages=replay.messages,
        tools=(),
        context_window=1_000,
        reserve_tokens=100,
    )

    assert stats.usage_record_count == 3
    assert stats.usage.input_tokens == 70
    assert stats.usage.output_tokens == 20
    assert stats.usage.total_tokens == 145
    assert stats.usage.cache_read_input_tokens is None
    assert stats.usage.cache_write_input_tokens is None
    assert stats.usage.reasoning_output_tokens == 2
    assert stats.compaction_count == 1
    assert stats.active_message_count == 3
    assert stats.context.observed_tokens is None
    assert stats.context.observed_is_current is False


def test_stats_sum_cache_usage_only_when_always_reported() -> None:
    first = MessageSessionEntry(
        id="assistant-1",
        session_id="s",
        message=Message(
            role="assistant",
            content="one",
            finish_reason="stop",
            usage=_usage(40, 10, 50, cache_read=10, cache_write=5),
        ),
    )
    second = MessageSessionEntry(
        id="assistant-2",
        session_id="s",
        message=Message(
            role="assistant",
            content="two",
            finish_reason="stop",
            usage=_usage(20, 5, 25, cache_read=4, cache_write=3),
        ),
    )
    entries: tuple[SessionEntry, ...] = (first, second)
    entries = linked_entries(entries)
    replay = replay_session_entries(entries)

    stats = build_session_stats(
        session_id="s",
        entries=entries,
        replay=replay,
        provider_messages=replay.messages,
        tools=(),
        context_window=1_000,
        reserve_tokens=100,
    )

    assert stats.usage.cache_read_input_tokens == 14
    assert stats.usage.cache_write_input_tokens == 8


def test_stats_use_latest_count_after_compaction() -> None:
    def assistant(entry_id: str, content: str, observed: int | None = None) -> MessageSessionEntry:
        observation = (
            observe_context((), provider="test", model="model", input_tokens=observed)
            if observed is not None
            else None
        )
        return MessageSessionEntry(
            id=entry_id,
            session_id="s",
            message=Message(
                role="assistant",
                content=content,
                finish_reason="stop",
                context_observation=observation,
            ),
        )

    def user(entry_id: str, content: str) -> MessageSessionEntry:
        return MessageSessionEntry(
            id=entry_id, session_id="s", message=Message(role="user", content=content)
        )

    compaction = CompactionSessionEntry(
        id="compact",
        session_id="s",
        compaction=CompactionRecord(
            summary="Earlier work",
            replaced_entry_ids=("user", "assistant"),
            provider="test",
        ),
    )
    # The retained assistant alone is invalid replay, so retain a complete second turn.
    # Its observation predates the compaction and must not describe the active context.
    entries = linked_entries(
        (
            user("user", "a"),
            assistant("assistant", "b"),
            user("retained-user", "c"),
            assistant("retained-assistant", "d", observed=99),
            compaction,
            user("post-user", "e"),
            assistant("post-assistant", "f"),
        )
    )
    request = replay_session_entries(entries).messages[:-1]
    observed = observe_context(request, provider="test", model="model", input_tokens=21)
    post_assistant = entries[-1]
    assert isinstance(post_assistant, MessageSessionEntry)
    entries = (
        *entries[:-1],
        post_assistant.model_copy(
            update={
                "message": post_assistant.message.model_copy(
                    update={"context_observation": observed}
                )
            }
        ),
    )
    replay = replay_session_entries(entries)

    stats = build_session_stats(
        session_id="s",
        entries=entries,
        replay=replay,
        provider_messages=replay.messages,
        tools=(),
        context_window=None,
        reserve_tokens=16,
    )

    _check_incremental_accounting(entries)
    assert stats.context.observed_tokens == 21
    assert stats.context.observed_is_current is True


def test_stats_use_branch_count_but_lifetime_usage() -> None:
    root = MessageSessionEntry(
        id="root",
        session_id="s",
        parent_id=None,
        message=Message(role="user", content="question"),
    )
    abandoned = MessageSessionEntry(
        id="abandoned",
        session_id="s",
        parent_id="root",
        message=Message(
            role="assistant",
            content="old answer",
            finish_reason="stop",
            usage=_usage(40, 10, 75),
            context_observation=observe_context(
                (Message(role="user", content="question"),),
                provider="test",
                model="model",
                input_tokens=40,
            ),
        ),
    )
    selection = ActiveLeafSessionEntry(
        id="selection",
        session_id="s",
        previous_leaf_id="abandoned",
        active_leaf_id="root",
    )
    current = MessageSessionEntry(
        id="current",
        session_id="s",
        parent_id="root",
        message=Message(
            role="assistant",
            content="new answer",
            finish_reason="stop",
            usage=_usage(12, 3, 21),
            context_observation=observe_context(
                (Message(role="user", content="question"),),
                provider="test",
                model="model",
                input_tokens=21,
            ),
        ),
    )
    entries: tuple[SessionEntry, ...] = (root, abandoned, selection, current)
    replay = replay_session_entries(entries)

    stats = build_session_stats(
        session_id="s",
        entries=entries,
        replay=replay,
        provider_messages=replay.messages,
        tools=(),
        context_window=None,
        reserve_tokens=16,
    )

    assert stats.usage.total_tokens == 96
    _check_incremental_accounting(entries)
    assert stats.context.observed_tokens == 21
    assert stats.context.observed_is_current is True


def test_run_stats_totals() -> None:
    stats = RunStats()
    usage = TokenUsage(input_tokens=5, output_tokens=7, total_tokens=12)
    stats.observe(MessageStarted(turn=1))
    stats.observe(MessageCompleted(turn=1, content="a", finish_reason="tool_calls", usage=usage))
    stats.observe(ToolResultReady(call_id="c", name="read", output="x", is_error=False))
    stats.observe(MessageCompleted(turn=2, content="b", finish_reason="stop"))
    stats.observe(
        MessageCompleted(
            turn=2,
            content="c",
            finish_reason="stop",
            usage=usage.model_copy(update={"output_tokens": 3}),
        )
    )

    completed = stats.completed(session_id="s", turns=2, outcome="completed")

    assert (completed.tool_calls, completed.output_tokens) == (1, 10)
    assert completed.duration_ms is not None
    assert completed.duration_ms >= 0
    # Only the response that started was timed.
    assert completed.model_ms is not None
    assert 0 <= completed.model_ms <= completed.duration_ms


def test_run_stats_times_responses(monkeypatch: pytest.MonkeyPatch) -> None:
    clock = iter([10.0, 12.5, 20.0, 21.0, 22.0, 30.0])
    monkeypatch.setattr("wisp.coding.stats.time.monotonic", lambda: next(clock))
    usage = TokenUsage(input_tokens=1, output_tokens=1, total_tokens=2)
    stats = RunStats(started=0.0)
    stats.observe(MessageStarted(turn=1))
    stats.observe(MessageCompleted(turn=1, content="a", finish_reason="tool_calls", usage=usage))
    # Tool time between responses is left out.
    stats.observe(MessageStarted(turn=2))
    stats.observe(MessageCompleted(turn=2, content="b", finish_reason="stop", usage=usage))
    # A failed response reports no usage, so its time is left out too.
    stats.observe(MessageStarted(turn=3))
    stats.observe(MessageCompleted(turn=3, content="", finish_reason="error"))

    completed = stats.completed(session_id="s", turns=3, outcome="completed")

    assert (completed.model_ms, completed.duration_ms) == (3500, 30000)


def test_run_stats_without_usage() -> None:
    completed = RunStats().completed(session_id="s", turns=0, outcome="failed")

    assert (completed.tool_calls, completed.output_tokens, completed.model_ms) == (0, None, None)


def test_branch_summary_places_path(tmp_path) -> None:  # type: ignore[no-untyped-def]
    from wisp.coding.stats import session_branch_summary

    session = jsonl.JsonlSessionStore(tmp_path).create()

    async def turn(prompt: str) -> tuple[str, str]:
        user = await session.append_message(Message(role="user", content=prompt))
        answer = await session.append_message(Message(role="assistant", content="ok"))
        return user.id, answer.id

    async def navigate(entry_id: str) -> None:
        await session.navigate_tree(entry_id, expected_active_leaf_id=session.read_active_leaf_id())

    def summary() -> SessionBranchSummary:
        return session_branch_summary(session.read_entries())

    async def scenario() -> None:
        await turn("one")
        await turn("two")
        third, original_leaf = await turn("three")
        assert summary() == SessionBranchSummary()
        # Re-asking turn three branches after turn two.
        await navigate(third)
        await turn("three again")
        assert summary() == SessionBranchSummary(branched_from_turn=2, siblings=1)
        await navigate(third)
        await turn("three once more")
        assert summary() == SessionBranchSummary(branched_from_turn=2, siblings=2)
        # Back on the original line, the branches split off it.
        await navigate(original_leaf)
        assert summary() == SessionBranchSummary(branches=2)

    anyio.run(scenario)


def test_build_session_stats_normalizes_cache_summary_across_mixed_providers() -> None:
    from wisp.events import SessionCacheSummary

    def priced(provider: str, model: str) -> UsageCost:
        return UsageCost(
            provider=provider,
            model=model,
            rates=UsageCostRates(
                input_usd_per_million=Decimal("3"),
                output_usd_per_million=Decimal("15"),
            ),
            unavailable_reason="usage_incomplete",
        )

    # Turn 1: OpenAI inclusive input (1000 total = 600 cached + 400 new).
    openai_msg = MessageSessionEntry(
        id="m1",
        session_id="s",
        message=Message(
            role="assistant",
            content="first",
            usage=TokenUsage(
                input_tokens=1000,
                output_tokens=50,
                total_tokens=1050,
                cache_read_input_tokens=600,
                cache_write_input_tokens=0,
            ),
            cost=priced("openai-codex", "gpt-5"),
        ),
    )
    # Turn 2: switched mid-session to Anthropic exclusive input
    # (100 uncached + 200 cache_write + 400 cache_read -> 700 total, 300 non-cached).
    anthropic_msg = MessageSessionEntry(
        id="m2",
        session_id="s",
        parent_id="m1",
        message=Message(
            role="assistant",
            content="second",
            usage=TokenUsage(
                input_tokens=100,
                output_tokens=40,
                total_tokens=140,
                cache_read_input_tokens=400,
                cache_write_input_tokens=200,
            ),
            cost=priced("anthropic", "claude-sonnet"),
        ),
    )
    entries: tuple[SessionEntry, ...] = (openai_msg, anthropic_msg)
    replay = replay_session_entries(entries)
    stats = build_session_stats(
        session_id="s",
        entries=entries,
        replay=replay,
        provider_messages=replay.messages,
        tools=(),
        context_window=None,
        reserve_tokens=16,
    )
    assert stats.cache_summary == SessionCacheSummary(
        cache_read_tokens=1000,
        non_cached_input_tokens=700,
    )

    # Reverse switch (Anthropic first, OpenAI second) produces identical normalized totals.
    reversed_entries: tuple[SessionEntry, ...] = (
        anthropic_msg.model_copy(update={"parent_id": None}),
        openai_msg.model_copy(update={"parent_id": "m2"}),
    )
    reversed_replay = replay_session_entries(reversed_entries)
    reversed_stats = build_session_stats(
        session_id="s",
        entries=reversed_entries,
        replay=reversed_replay,
        provider_messages=reversed_replay.messages,
        tools=(),
        context_window=None,
        reserve_tokens=16,
    )
    assert reversed_stats.cache_summary == stats.cache_summary


def test_build_session_stats_omits_cache_summary_without_provenance_or_cache_reads() -> None:
    missing_provider = MessageSessionEntry(
        id="m1",
        session_id="s",
        message=Message(
            role="assistant",
            content="ok",
            usage=TokenUsage(
                input_tokens=500,
                output_tokens=20,
                total_tokens=520,
                cache_read_input_tokens=300,
            ),
        ),
    )
    replay_missing_provider = replay_session_entries((missing_provider,))
    stats_no_provider = build_session_stats(
        session_id="s",
        entries=(missing_provider,),
        replay=replay_missing_provider,
        provider_messages=replay_missing_provider.messages,
        tools=(),
        context_window=None,
        reserve_tokens=16,
    )
    assert stats_no_provider.cache_summary is None

    no_cache_reads = MessageSessionEntry(
        id="m2",
        session_id="s",
        message=Message(
            role="assistant",
            content="ok",
            usage=TokenUsage(input_tokens=500, output_tokens=20, total_tokens=520),
            context_observation=observe_context(
                (Message(role="user", content="hi"),),
                provider="openai-codex",
                model="gpt-5",
                input_tokens=500,
            ),
        ),
    )
    replay_no_reads = replay_session_entries((no_cache_reads,))
    stats_no_reads = build_session_stats(
        session_id="s",
        entries=(no_cache_reads,),
        replay=replay_no_reads,
        provider_messages=replay_no_reads.messages,
        tools=(),
        context_window=None,
        reserve_tokens=16,
    )
    assert stats_no_reads.cache_summary is None


def test_stats_account_for_each_new_request_once(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    store = jsonl.JsonlSessionStore(tmp_path)
    session = store.create()
    agent = CodingSession(provider=FakeProvider(), sessions=store, prompt_messages=())
    measured: list[int] = []
    normalize = stats_accounting.billable_input_tokens

    def track(provider: str, usage: TokenUsage) -> int | None:
        measured.append(usage.input_tokens)
        return normalize(provider, usage)

    monkeypatch.setattr(stats_accounting, "billable_input_tokens", track)

    async def scenario() -> None:
        for size, searches in ((100, 1), (200, None)):
            usage = _usage(size, 1, size + 1, cache_read=10)
            cost = UsageCost(
                provider="openai",
                billable=billable_usage("openai", usage),
                rates=UsageCostRates(
                    input_usd_per_million=Decimal("1"),
                    cache_read_usd_per_million=Decimal("0.5"),
                    output_usd_per_million=Decimal("5"),
                ),
                estimated_usd=Decimal(size) / 1_000_000,
                web_searches=searches,
            )
            await session.append_message(
                Message(role="assistant", content="reply", usage=usage, cost=cost)
            )
            stats = await agent.get_session_stats(session)
            assert await agent.get_session_stats(session) == stats
        assert stats.usage.input_tokens == 300
        assert stats.cache_summary is not None
        assert stats.cache_summary.non_cached_input_tokens == 280
        assert stats.cost.known_usd == Decimal("0.0003")
        assert stats.cost.priced_record_count == 2
        assert not stats.cost.complete  # The first request has unpriced search fees.

    anyio.run(scenario)
    assert measured == [100, 200]


def test_rewritten_entry_with_same_id_invalidates_accounting() -> None:
    cache = stats_accounting.SessionAccounting()
    entry = MessageSessionEntry(
        session_id="s",
        message=Message(
            role="assistant",
            content="reply",
            usage=_usage(10, 2, 12),
            context_observation=observe_context((), provider="test", model=None, input_tokens=10),
        ),
    )
    assert _snapshot((entry,), cache).context.observed_tokens == 10
    replacement = entry.model_copy(
        update={"message": Message(role="assistant", content="reply", usage=_usage(50, 4, 54))}
    )
    updated = _snapshot((replacement,), cache)
    assert updated == _snapshot((replacement,))
    assert updated.usage.total_tokens == 54
    assert updated.context.observed_tokens is None


def test_cancelled_append_preserves_totals_and_pending_skill() -> None:
    call = ToolCallSnapshot(name="skill", call_id="skill-1", arguments={"name": "build"})
    entries = linked_entries(
        (
            MessageSessionEntry(
                session_id="s",
                message=Message(role="assistant", content="", tool_calls=(call,)),
            ),
            MessageSessionEntry(
                session_id="s",
                message=Message(
                    role="tool",
                    content="ok",
                    tool_call_id=call.call_id,
                    tool_name="skill",
                    is_error=False,
                ),
            ),
            MessageSessionEntry(
                session_id="s",
                message=Message(role="assistant", content="done", usage=_usage(10, 2, 12)),
            ),
        )
    )
    cache = stats_accounting.SessionAccounting()
    first = _snapshot(entries[:1], cache)

    def cancel() -> None:
        raise InterruptedError("cancelled")

    with pytest.raises(InterruptedError, match="cancelled"):
        _snapshot(entries, cache, cancel)
    assert _snapshot(entries[:1], cache) == first
    retried = _snapshot(entries, cache)
    assert retried == _snapshot(entries)
    assert retried.used_skill_names == ("build",)
    assert retried.cost.unpriced_record_count == 2


def test_failed_compaction_keeps_valid_usage_when_price_is_malformed() -> None:
    usage = _usage(100, 20, 120, cache_read=30, cache_write=5)
    failed = EventSessionEntry(
        session_id="s",
        event=PersistedEventEnvelope(
            payload={
                "type": "compaction.completed",
                "outcome": "failed",
                "usage": usage.model_dump(mode="json"),
                "cost": {"provider": "openai", "estimated_usd": "invalid"},
            }
        ),
    )
    entries = linked_entries(
        (
            failed,
            MessageSessionEntry(
                session_id="s",
                message=Message(role="assistant", content="later", usage=_usage(20, 2, 22)),
            ),
        )
    )
    cache = stats_accounting.SessionAccounting()
    partial = _snapshot(entries[:1], cache)
    assert partial.usage == usage
    assert partial.cache_summary is not None
    assert partial.cache_summary.non_cached_input_tokens == 70
    assert partial.cost.unpriced_record_count == 1
    assert partial.compaction_count == 0

    updated = _snapshot(entries, cache)
    assert updated.usage.total_tokens == 142
    assert updated.usage.cache_read_input_tokens is None
    assert updated.cache_summary is None
    assert updated.cost.unpriced_record_count == 2
