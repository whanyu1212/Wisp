"""Incremental lifetime and active-branch accounting for session statistics."""

from __future__ import annotations

from collections.abc import Callable, Sequence
from dataclasses import dataclass, field, replace
from operator import is_

from pydantic import ValidationError

from wisp.coding.costs import SessionCostTotals, billable_input_tokens
from wisp.events import (
    ContextObservation,
    JsonObject,
    SessionCacheSummary,
    TokenUsage,
    ToolApprovalReviewed,
    UsageCost,
)
from wisp.messages import Message
from wisp.sessions.entries import (
    CompactionSessionEntry,
    EventSessionEntry,
    MessageSessionEntry,
    SessionEntry,
)

_CANCEL_INTERVAL = 256


@dataclass(slots=True)
class _Lifetime:
    """All requests in the audit, including abandoned branches and failed compactions."""

    cost: SessionCostTotals = field(default_factory=SessionCostTotals)
    compactions: int = 0
    count: int = 0
    inputs: int = 0
    outputs: int = 0
    total: int = 0
    reasoning: int | None = None
    reads: int | None = 0
    writes: int | None = 0
    non_cached: int | None = 0

    def add_usage(self, provider: str | None, usage: TokenUsage) -> None:
        self.count += 1
        self.inputs += usage.input_tokens
        self.outputs += usage.output_tokens
        self.total += usage.total_tokens
        if usage.reasoning_output_tokens is not None:
            self.reasoning = (self.reasoning or 0) + usage.reasoning_output_tokens
        # Cache counters, unlike reasoning, require complete reporting.
        read = usage.cache_read_input_tokens
        write = usage.cache_write_input_tokens
        self.reads = self.reads + read if self.reads is not None and read is not None else None
        self.writes = self.writes + write if self.writes is not None and write is not None else None
        if self.non_cached is not None:
            normalized = (
                billable_input_tokens(provider, usage)
                if provider is not None and read is not None
                else None
            )
            if normalized is None:
                self.non_cached = None
            else:
                self.non_cached += normalized + (write or 0)

    def usage(self) -> TokenUsage:
        return TokenUsage(
            input_tokens=self.inputs,
            output_tokens=self.outputs,
            total_tokens=self.total,
            cache_read_input_tokens=self.reads if self.count else None,
            cache_write_input_tokens=self.writes if self.count else None,
            reasoning_output_tokens=self.reasoning,
        )

    def cache_summary(self) -> SessionCacheSummary | None:
        if self.reads is None or self.non_cached is None or not (self.reads or self.non_cached):
            return None
        return SessionCacheSummary(
            cache_read_tokens=self.reads, non_cached_input_tokens=self.non_cached
        )

    def add_message(self, entry: MessageSessionEntry) -> None:
        message = entry.message
        if message.role == "assistant":
            self.cost.add(message.cost)
        if message.usage is not None:
            provider = (
                message.cost.provider
                if message.cost is not None
                else message.context_observation.provider
                if message.context_observation is not None
                else message.native_output.provider
                if message.native_output is not None
                else None
            )
            self.add_usage(provider, message.usage)
        if entry.tool_result is not None:
            for response in entry.tool_result.model_usage or ():
                self.cost.add(response.cost)
                self.add_usage(
                    response.cost.provider if response.cost is not None else None, response.usage
                )

    def add_event(self, payload: JsonObject) -> None:
        if payload.get("type") == "tool.approval.reviewed":
            try:
                review = ToolApprovalReviewed.model_validate(payload)
            except ValidationError:
                return
            if review.usage is not None:
                self.add_usage(review.provider, review.usage)
            if review.provider is not None:
                self.cost.add(review.cost)
        elif payload.get("type") == "compaction.completed":
            self._add_compaction_event(payload)

    def _add_compaction_event(self, payload: JsonObject) -> None:
        raw_cost = payload.get("cost")
        raw_usage = payload.get("usage")
        if isinstance(raw_cost, dict):
            try:
                self.cost.add(UsageCost.model_validate(raw_cost))
            except ValidationError:
                self.cost.add(None)
        elif raw_usage is not None:
            self.cost.add(None)

        # Successful compactions record usage on the compaction entry itself.
        if payload.get("outcome") != "failed" or not isinstance(raw_usage, dict):
            return
        try:
            usage = TokenUsage.model_validate(raw_usage)
        except ValidationError:
            return
        provider = payload.get("provider")
        if not isinstance(provider, str) or not provider:
            provider = raw_cost.get("provider") if isinstance(raw_cost, dict) else None
        self.add_usage(provider if isinstance(provider, str) and provider else None, usage)


@dataclass(slots=True)
class _Branch:
    """Compaction resets the observation but preserves evidence of loaded skills."""

    observation: ContextObservation | None = None
    pending: dict[str, str] = field(default_factory=dict)
    used: dict[str, None] = field(default_factory=dict)

    def add_message(self, message: Message) -> None:
        role = message.role
        if role != "system" and message.context_observation is not None:
            self.observation = message.context_observation
        if role == "user":
            invocation = message.skill_invocation
            if invocation is not None and invocation.original_content.startswith("/skill:"):
                self.used.setdefault(invocation.name, None)
        elif role == "assistant":
            for call in message.tool_calls or ():
                # A reused call ID supersedes any unanswered skill call.
                self.pending.pop(call.call_id, None)
                if call.name == "skill":
                    argument = call.arguments.get("name")
                    if isinstance(argument, str) and argument:
                        self.pending[call.call_id] = argument
        elif role == "tool" and self.pending and message.tool_call_id is not None:
            name = self.pending.pop(message.tool_call_id, None)
            if name is not None and message.tool_name == "skill" and message.is_error is False:
                self.used.setdefault(name, None)


def _prefix_length(current: tuple[SessionEntry, ...], previous: tuple[SessionEntry, ...]) -> int:
    # IDs may survive an external rewrite. Only shared read-only entries prove reuse.
    if current is previous or (len(current) >= len(previous) and all(map(is_, current, previous))):
        return len(previous)
    return 0


@dataclass(slots=True, repr=False)
class SessionAccounting:
    """Cache one read-only audit and active path under the session operation lock."""

    _entries: tuple[SessionEntry, ...] = ()
    _path: tuple[SessionEntry, ...] = ()
    _lifetime: _Lifetime = field(default_factory=_Lifetime)
    _branch: _Branch = field(default_factory=_Branch)

    def measure(
        self,
        entries: Sequence[SessionEntry],
        active_entries: tuple[SessionEntry, ...],
        check_cancelled: Callable[[], None],
    ) -> tuple[_Lifetime, _Branch]:
        """Update independent totals for the audit and the selected branch.

        Args:
            entries (Sequence[SessionEntry]): Read-only snapshots in append order.
            active_entries (tuple[SessionEntry, ...]): Current root-to-leaf path.
            check_cancelled (Callable): Raise at checkpoints to interrupt accounting.

        Returns:
            tuple[_Lifetime, _Branch]: Completed totals for read-only use. An
            interrupted scan leaves both previous measurements intact.
        """
        audit = tuple(entries)
        if audit is self._entries and active_entries is self._path:
            check_cancelled()
            return self._lifetime, self._branch

        shared = audit is active_entries and self._entries is self._path
        start = _prefix_length(audit, self._entries)
        branch_start = start if shared else _prefix_length(active_entries, self._path)

        # Stage independent copies. Navigation can invalidate the branch while
        # preserving every lifetime request, including the abandoned branch.
        lifetime = (
            replace(self._lifetime, cost=replace(self._lifetime.cost)) if start else _Lifetime()
        )
        branch = (
            replace(
                self._branch, pending=self._branch.pending.copy(), used=self._branch.used.copy()
            )
            if branch_start
            else _Branch()
        )
        _scan_audit(audit, start, lifetime, branch if shared else None, check_cancelled)
        if not shared:
            for index in range(branch_start, len(active_entries)):
                if index % _CANCEL_INTERVAL == 0:
                    check_cancelled()
                entry = active_entries[index]
                if isinstance(entry, MessageSessionEntry):
                    branch.add_message(entry.message)
                elif isinstance(entry, CompactionSessionEntry):
                    branch.observation = None

        check_cancelled()
        self._entries, self._lifetime = audit, lifetime
        self._path, self._branch = active_entries, branch
        return lifetime, branch


def _scan_audit(
    audit: tuple[SessionEntry, ...],
    start: int,
    lifetime: _Lifetime,
    branch: _Branch | None,
    check_cancelled: Callable[[], None],
) -> None:
    """Count new requests and, on a linear history, active messages together.

    Args:
        audit (tuple[SessionEntry, ...]): Read-only entries in append order.
        start (int): First unmeasured entry.
        lifetime (_Lifetime): Staged totals for the entire audit.
        branch (_Branch | None): Staged active history when it coincides with the audit.
        check_cancelled (Callable): Raise periodically to stop the scan.
    """
    for index in range(start, len(audit)):
        if index % _CANCEL_INTERVAL == 0:
            check_cancelled()
        entry = audit[index]
        if isinstance(entry, MessageSessionEntry):
            lifetime.add_message(entry)
            if branch is not None:
                branch.add_message(entry.message)
        elif isinstance(entry, CompactionSessionEntry):
            lifetime.compactions += 1
            record = entry.compaction
            lifetime.cost.add(record.cost)
            if record.usage is not None:
                lifetime.add_usage(record.provider, record.usage)
            if branch is not None:
                branch.observation = None
        elif isinstance(entry, EventSessionEntry):
            lifetime.add_event(entry.event.payload)
