"""Derived lifetime and active-context session statistics."""

from __future__ import annotations

import time
from collections.abc import Callable, Sequence
from dataclasses import dataclass, field

from wisp.agent.context_budget import (
    ContextPrefix,
    build_context_budget,
    estimate_context,
    estimate_context_budget,
)
from wisp.coding.compaction import NothingToCompactError, plan_manual_compaction
from wisp.coding.context_breakdown import HistoryTokenCache, build_context_breakdown
from wisp.coding.prompt import PromptPart
from wisp.coding.stats_accounting import SessionAccounting
from wisp.events import (
    AgentCompleted,
    AgentMode,
    CompactionPolicyStatus,
    ContextBudget,
    ContextObservation,
    MessageCompleted,
    MessageStarted,
    RunOutcome,
    SessionBranchSummary,
    SessionStats,
    ToolApprovalReviewed,
    ToolResultReady,
    WispEvent,
)
from wisp.messages import Message
from wisp.providers.base import ToolSpec
from wisp.sessions.entries import MessageSessionEntry, SessionEntry
from wisp.sessions.replay import SessionReplay, SessionTreeState, resolve_session_tree


@dataclass(slots=True)
class RunStats:
    """Totals for one run, reported on the `AgentCompleted` that ends it.

    The run observes each event it publishes; the clock starts when the tracker is
    created.
    """

    started: float = field(default_factory=time.monotonic)
    tool_calls: int = 0
    output_tokens: int | None = None
    model_seconds: float | None = None
    _response_started: float | None = None

    def observe(self, event: WispEvent) -> None:
        """Count a published tool result, a response's output tokens, and its time.

        A response is timed from its `MessageStarted` to its `MessageCompleted`. Only
        responses that report usage count, so time spent on a failed or partial response
        does not dilute throughput; one that never completes adds nothing.

        Args:
            event (WispEvent): Event the run just published.
        """
        if isinstance(event, ToolResultReady):
            self.tool_calls += 1
        elif isinstance(event, ToolApprovalReviewed):
            if event.usage is not None:
                self.output_tokens = (self.output_tokens or 0) + event.usage.output_tokens
                if event.model_ms is not None:
                    self.model_seconds = (self.model_seconds or 0.0) + event.model_ms / 1_000
        elif isinstance(event, MessageStarted):
            self._response_started = time.monotonic()
        elif isinstance(event, MessageCompleted):
            started, self._response_started = self._response_started, None
            if event.usage is not None:
                self.output_tokens = (self.output_tokens or 0) + event.usage.output_tokens
                if started is not None:
                    elapsed = time.monotonic() - started
                    self.model_seconds = (self.model_seconds or 0.0) + elapsed

    def completed(
        self,
        *,
        session_id: str,
        turns: int,
        outcome: RunOutcome,
        mode: AgentMode | None = None,
        model: str | None = None,
        effort: str | None = None,
    ) -> AgentCompleted:
        """Build the run's terminal event with its totals.

        Args:
            session_id (str): Session the run belongs to.
            turns (int): Turns the run completed.
            outcome (RunOutcome): How the run ended.
            mode (AgentMode | None): Mode the run ended in.
            model (str | None): Model the run ended with.
            effort (str | None): Reasoning effort the run ended with.

        Returns:
            AgentCompleted: Terminal event carrying the run's duration, tool count,
                output tokens, model streaming time, and the mode, model, and effort
                it ended with.
        """
        return AgentCompleted(
            session_id=session_id,
            turns=turns,
            outcome=outcome,
            mode=mode,
            model=model,
            effort=effort,
            duration_ms=max(0, round((time.monotonic() - self.started) * 1000)),
            tool_calls=self.tool_calls,
            output_tokens=self.output_tokens,
            model_ms=(
                None if self.model_seconds is None else max(0, round(self.model_seconds * 1000))
            ),
        )


def build_session_stats(
    *,
    session_id: str | None,
    entries: Sequence[SessionEntry],
    replay: SessionReplay,
    tree: SessionTreeState | None = None,
    provider_messages: Sequence[Message],
    tools: Sequence[ToolSpec],
    context_window: int | None,
    reserve_tokens: int,
    provider: str | None = None,
    model: str | None = None,
    observed_tokens: int | None = None,
    auto_compaction_enabled: bool = True,
    prompt_parts: Sequence[Sequence[PromptPart]] | None = None,
    accounting: SessionAccounting | None = None,
    history_cache: HistoryTokenCache | None = None,
    prepare_history: Callable[
        [ContextObservation | None], tuple[ContextPrefix | None, tuple[Message, ...]]
    ]
    | None = None,
    check_cancelled: Callable[[], None] = lambda: None,
) -> SessionStats:
    """Derive one consistent statistics snapshot from durable session state.

    Context accounting starts from the latest provider observation persisted on the
    active path after the last compaction. Without one, the budget is estimated and
    ``observed_tokens`` (the session's in-memory observation, if any) is reported as
    stale because it no longer describes the active context.

    Args:
        session_id (str | None): Saved session identifier, if any.
        entries (Sequence[SessionEntry]): Full audit for lifetime usage and costs.
        replay (SessionReplay): Active context from the same audit.
        tree (SessionTreeState | None): Already resolved tree for this replay, if available.
        provider_messages (Sequence[Message]): Normalized request, or just the prompt
            when ``prepare_history`` supplies the request for accounting.
        tools (Sequence[ToolSpec]): Current tool schemas.
        context_window (int | None): Model window when known.
        reserve_tokens (int): Tokens held back from the window.
        provider (str | None): Provider to match against the durable observation.
        model (str | None): Selected model for the provider.
        observed_tokens (int | None): Last in-memory usage if the durable observation is absent.
        auto_compaction_enabled (bool): Whether to check automatic compaction eligibility.
        prompt_parts (Sequence[Sequence[PromptPart]] | None): Source labels for the
            leading prompt messages, or None to omit the breakdown.
        accounting (SessionAccounting | None): Running totals for read-only entries
            from the same session, serialized by its operation lock.
        history_cache (HistoryTokenCache | None): Raw message estimates to reuse and refresh.
        prepare_history (Callable | None): Given the durable observation, return a measured
            prefix and the remaining normalized messages, including the prompt exactly once.
        check_cancelled (Callable): Cancellation checkpoint between passes. Exceptions propagate.

    Returns:
        SessionStats: Lifetime totals and the active branch's context and policy status.

    Raises:
        ValueError: The reserve is negative or the prefix extends past the observation.
    """

    if tree is None:
        entries_by_id = {entry.id: entry for entry in entries}
        active_entries = tuple(entries_by_id[entry_id] for entry_id in replay.path_entry_ids)
    else:
        active_entries = tree.active_path
        # A validated path visiting every audit entry is the audit in append
        # order. Share its stable tuple for both measurements on linear sessions.
        if len(active_entries) == len(entries):
            entries = active_entries
    lifetime, branch = (accounting or SessionAccounting()).measure(
        entries, active_entries, check_cancelled
    )
    durable_observation = branch.observation
    prefix = None
    messages = provider_messages
    if prepare_history is not None:
        prefix, messages = prepare_history(durable_observation)
        check_cancelled()
    if durable_observation is not None:
        context = estimate_context_budget(
            messages,
            tools,
            context_window=context_window,
            reserve_tokens=reserve_tokens,
            observation=durable_observation,
            provider=provider if provider is not None else durable_observation.provider,
            model=model if provider is not None else durable_observation.model,
            prefix=prefix,
        )
    else:
        estimate = (
            estimate_context(messages, tools)
            if prefix is None
            else prefix.estimate(messages, tools)
        )
        context = build_context_budget(
            estimate,
            context_window=context_window,
            reserve_tokens=reserve_tokens,
            observed_tokens=observed_tokens,
            observed_is_current=False,
        )
    check_cancelled()
    breakdown = (
        build_context_breakdown(
            prompt_messages=provider_messages[: len(prompt_parts)],
            prompt_parts=prompt_parts,
            tools=tools,
            replay=replay,
            entries=entries,
            active_entries=active_entries,
            effective_tokens=context.effective_tokens or 0,
            scaled=context.accounting_method != "fully_estimated",
            history_cache=history_cache,
            check_cancelled=check_cancelled,
        )
        if prompt_parts is not None
        else None
    )
    check_cancelled()
    return SessionStats(
        session_id=session_id,
        entry_count=len(entries),
        active_message_count=len(replay.rows),
        compaction_count=lifetime.compactions,
        usage_record_count=lifetime.count,
        usage=lifetime.usage(),
        cost=lifetime.cost.summary(),
        context=context,
        compaction=_compaction_policy_status(
            replay,
            context=context,
            auto_compaction_enabled=auto_compaction_enabled,
        ),
        cache_summary=lifetime.cache_summary(),
        context_breakdown=breakdown,
        branch=session_branch_summary(entries, tree=tree),
        used_skill_names=tuple(branch.used),
    )


def session_branch_summary(
    entries: Sequence[SessionEntry], *, tree: SessionTreeState | None = None
) -> SessionBranchSummary:
    """Place the active path in the session tree for the session-tree line.

    Args:
        entries (Sequence[SessionEntry]): Every entry of the session, in append order.
        tree (SessionTreeState | None): Tree already resolved for these entries.

    Returns:
        SessionBranchSummary: The deepest branch the active path takes, or the
        branches that split off it when it follows the original line throughout.
    """
    if tree is None:
        tree = resolve_session_tree(entries)
    # If the active path visits every node, no node can have a sibling.
    if len(tree.active_path) == len(tree.nodes):
        return SessionBranchSummary()
    children: dict[str | None, list[str]] = {}
    for node in tree.nodes:
        children.setdefault(node.parent_id, []).append(node.id)
    turns = 0
    branched: SessionBranchSummary | None = None
    branches = 0
    parent_id: str | None = None
    for node in tree.active_path:
        # `turns` counts the user turns before `node`: those shared at its parent.
        alternatives = children.get(parent_id, [])
        if len(alternatives) > 1:
            branches += len(alternatives) - 1
            if alternatives[0] != node.id:
                branched = SessionBranchSummary(
                    branched_from_turn=turns, siblings=len(alternatives) - 1
                )
        if isinstance(node, MessageSessionEntry) and node.message.role == "user":
            turns += 1
        parent_id = node.id
    return branched or SessionBranchSummary(branches=branches)


def _compaction_policy_status(
    replay: SessionReplay,
    *,
    context: ContextBudget,
    auto_compaction_enabled: bool,
) -> CompactionPolicyStatus:
    if not auto_compaction_enabled:
        return CompactionPolicyStatus(
            auto_compaction_enabled=False,
            threshold_eligible=False,
            threshold_ineligible_reason="automatic compaction is disabled",
            overflow_recovery_enabled=False,
        )
    if context.context_window is not None and context.reserve_tokens >= context.context_window:
        return CompactionPolicyStatus(
            threshold_ineligible_reason="reserve consumes the model window",
            overflow_recovery_enabled=False,
        )
    try:
        plan_manual_compaction(replay)
    except NothingToCompactError:
        return CompactionPolicyStatus(
            threshold_ineligible_reason=(
                "model context window is unknown"
                if context.context_window is None
                else "no compactable context prefix"
            ),
            overflow_recovery_enabled=False,
        )
    if context.context_window is None:
        return CompactionPolicyStatus(
            threshold_ineligible_reason="model context window is unknown",
        )
    return CompactionPolicyStatus(
        threshold_eligible=True,
        threshold_ineligible_reason=None,
    )


__all__ = ["build_session_stats"]
