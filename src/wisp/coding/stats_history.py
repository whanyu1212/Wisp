"""Incremental provider history accounting for session statistics."""

from __future__ import annotations

from collections.abc import Iterator
from dataclasses import dataclass, field

import anyio

from wisp.agent.context_budget import ContextPrefix
from wisp.coding.configuration import CodingSessionConfiguration
from wisp.coding.context_breakdown import HistoryTokenCache
from wisp.coding.stats_accounting import SessionAccounting
from wisp.events import ContextObservation
from wisp.messages import Message
from wisp.providers.base import HistoryReplayPolicy, Provider
from wisp.sessions.replay import SessionContextRow, SessionReplay

# Limit temporary portable envelopes without splitting a tool exchange.
_BATCH_ROWS = 256


def _closed_prefixes(rows: tuple[SessionContextRow, ...], start: int) -> Iterator[int]:
    """Yield raw cut points before a fresh exchange or after a user message.

    Args:
        rows (tuple[SessionContextRow, ...]): Replay in provider order, including system rows.
        start (int): Number of rows already measured.

    Yields:
        int: Exclusive row offsets that keep each call with its results. The open
        turn may extend past the last cut.
    """

    while start + _BATCH_ROWS < len(rows):
        end = start + _BATCH_ROWS
        while end < len(rows) and rows[end].message.role in ("system", "tool"):
            end += 1
        if end == len(rows):
            break
        yield end
        start = end
    # A late result can still change the last assistant's representation.
    for index in range(len(rows) - 1, start - 1, -1):
        if rows[index].message.role == "user":
            yield index + 1
            break


@dataclass(frozen=True, slots=True)
class _MeasuredHistory:
    provider: Provider
    policy: HistoryReplayPolicy
    prompt_prefix: ContextPrefix
    messages: tuple[Message, ...]
    prefix: ContextPrefix

    def matches(
        self,
        replay: SessionReplay,
        provider: Provider,
        policy: HistoryReplayPolicy,
        prompt_prefix: ContextPrefix,
        observation: ContextObservation | None,
    ) -> bool:
        # Entry IDs survive external rewrites and replay-derived messages can
        # change. Only the same read-only messages, in order, are reusable.
        end = len(self.messages)
        if len(replay.rows) < end:
            return False
        # Replay can insert a late result immediately after the last cached
        # call, preserving every cached identity but changing the exchange.
        if len(replay.rows) > end and replay.rows[end].message.role in ("system", "tool"):
            return False
        return (
            self.provider is provider
            and self.policy == policy
            and self.prompt_prefix.matches(prompt_prefix)
            and (observation is None or self.prefix.count <= observation.message_count)
            and all(
                row.message is message
                for row, message in zip(replay.rows, self.messages, strict=False)
            )
        )


@dataclass(slots=True)
class StatsHistory:
    """Cache the latest read-only replay for one session, under its operation lock."""

    accounting: SessionAccounting = field(default_factory=SessionAccounting)
    tokens: HistoryTokenCache = field(default_factory=HistoryTokenCache)
    _measured: _MeasuredHistory | None = field(default=None, repr=False)

    def prepare(
        self,
        replay: SessionReplay,
        prompt: tuple[Message, ...],
        config: CodingSessionConfiguration,
        observation: ContextObservation | None,
    ) -> tuple[ContextPrefix | None, tuple[Message, ...]]:
        """Return the measured prefix and the remaining provider-visible messages.

        Run in an AnyIO worker thread while the caller holds the session operation
        lock. The cache drops mismatched history and advances only through complete
        batches. Cancellation propagates at normalization checkpoints and may leave
        a completed prefix available for the next refresh.

        Args:
            replay (SessionReplay): Read-only active history, including nested arguments.
            prompt (tuple[Message, ...]): Current prompt replacing stored system messages.
            config (CodingSessionConfiguration): Configuration captured for this refresh.
            observation (ContextObservation | None): Request boundary the prefix must
                not cross, or None for a fully estimated context.

        Returns:
            tuple[ContextPrefix | None, tuple[Message, ...]]: The prefix includes the
            prompt when present. With no prefix, the returned messages start with
            the prompt. Count the two parts together exactly once.

        Raises:
            RuntimeError: Called outside an AnyIO worker thread.
        """

        provider = config.provider
        policy = HistoryReplayPolicy.resolve(provider, model=config.model, effort=config.effort)
        prompt_prefix = ContextPrefix().extended(prompt)
        cached = self._measured
        if cached is not None and not cached.matches(
            replay, provider, policy, prompt_prefix, observation
        ):
            self._measured = cached = None

        rows = replay.rows
        start = len(cached.messages) if cached else 0

        def normalize(begin: int, end: int) -> tuple[Message, ...]:
            messages = tuple(row.message for row in rows[begin:end] if row.message.role != "system")
            history = policy.normalize(messages, provider)
            anyio.from_thread.check_cancelled()
            return history

        prefix = cached.prefix if cached else None
        remainder: tuple[Message, ...] = ()
        tail_start = start
        for end in _closed_prefixes(rows, start):
            batch = normalize(start, end)
            count = prefix.count if prefix else len(prompt)
            if observation is not None and count + len(batch) > observation.message_count:
                # Only the budget calculation can split an observed request
                # inside a normalized batch.
                remainder = batch
                tail_start = end
                break
            prefix = (prefix or prompt_prefix).extended(batch)
            start = tail_start = end
        if prefix is not None and (cached is None or prefix is not cached.prefix):
            self._measured = _MeasuredHistory(
                provider, policy, prompt_prefix, tuple(row.message for row in rows[:start]), prefix
            )
        tail = remainder + normalize(tail_start, len(rows))
        if prefix is None:
            return None, (*prompt, *tail)
        return prefix, tail
