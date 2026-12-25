"""Coordinate request boundaries and transcript transitions within one harness run."""

from __future__ import annotations

from collections.abc import Callable, Sequence
from copy import deepcopy
from dataclasses import dataclass
from typing import Protocol

from wisp.agent.request_boundary import (
    ContextOverflowFailure,
    ContextOverflowHook,
    ContextOverflowSnapshot,
    RequestBoundaryDecision,
    RequestBoundarySnapshot,
)
from wisp.messages import Message
from wisp.messages.snapshots import detached_message
from wisp.providers.base import Provider, prepare_provider_history


@dataclass(frozen=True, slots=True)
class HarnessBoundaryContext:
    """Harness state available to session-owned request-boundary preparation."""

    snapshot: RequestBoundarySnapshot
    messages: tuple[Message, ...]
    active_from: int
    injected_messages: tuple[Message, ...]
    stop_by_default: bool


class HarnessBoundaryPreparer(Protocol):
    """Prepare compaction/rebase decisions without owning queues or the loop.

    Preparers that never override a default stop can set `prepare_on_stop = False`
    to avoid building the final transcript snapshot.
    """

    async def prepare_boundary(
        self, *, context: HarnessBoundaryContext
    ) -> RequestBoundaryDecision | None:
        """Prepare a session-owned decision before the next provider request.

        Args:
            context (HarnessBoundaryContext): Transcript snapshot and queue
                effects associated with the completed turn.

        Returns:
            RequestBoundaryDecision | None: A complete decision, or None to use
            the harness's normal append, replacement, or stop behavior.
        """
        ...


@dataclass(frozen=True, slots=True)
class _ArmedRequestBoundary:
    """Queue effects exposed before the loop invokes its boundary hook."""

    turn: int
    had_tool_calls: bool
    injected_messages: tuple[Message, ...]
    stop_by_default: bool


@dataclass(slots=True)
class _HarnessBoundaryCoordinator:
    """Coordinate one run's request decisions and delayed transcript updates.

    The runner supplies read-only rows. Detach them before handing them to callbacks.
    It arms this coordinator after emitting queue effects, then consumes the
    prepared replacement when the loop starts the next turn.
    """

    get_messages: Callable[[], tuple[Message, ...]]
    provider: Provider
    effort: str | None
    active_from: int
    boundary_preparer: HarnessBoundaryPreparer | None
    context_overflow_hook: ContextOverflowHook | None
    armed_boundary: _ArmedRequestBoundary | None = None
    pending_transcript_replacement: tuple[Message, ...] | None = None
    # The model requests go to; None is the provider's default. A provider that
    # replays single saved tool exchanges decides with it.
    model: str | None = None

    def provider_history(self) -> tuple[Message, ...]:
        """Normalize the current transcript for a fresh provider request.

        Returns:
            tuple[Message, ...]: Provider-ready history. Rows before `active_from` are
                durable; only the live tail after it may keep native replay data.
        """
        return prepare_provider_history(
            self.get_messages(),
            provider=self.provider,
            effort=self.effort,
            active_from=self.active_from,
            model=self.model,
            detach=True,
        )

    def arm(
        self,
        *,
        turn: int,
        had_tool_calls: bool,
        injected_messages: Sequence[Message],
        stop_by_default: bool,
    ) -> None:
        """Record the completed turn's queue effects for the next boundary call.

        Args:
            turn (int): Completed turn the boundary follows.
            had_tool_calls (bool): Whether that turn ran a tool batch.
            injected_messages (Sequence[Message]): Queued user messages already added
                to the transcript at this boundary.
            stop_by_default (bool): Whether the run stops when no policy decides.
        """
        self.armed_boundary = _ArmedRequestBoundary(
            turn=turn,
            had_tool_calls=had_tool_calls,
            injected_messages=tuple(injected_messages),
            stop_by_default=stop_by_default,
        )

    async def before_next_request(
        self, *, snapshot: RequestBoundarySnapshot
    ) -> RequestBoundaryDecision:
        """Decide the next request after the armed turn, consuming the armed state.

        A session preparer's decision wins. Otherwise injected messages are appended to
        the live continuation when the provider allows it, or sent as a fresh replacement
        built from the whole transcript; with nothing injected, the armed default decides
        whether the run stops.

        Args:
            snapshot (RequestBoundarySnapshot): Loop state after the completed turn.

        Returns:
            RequestBoundaryDecision: Decision for the loop. A preparer's replacement is
                also kept for the runner to apply when the next turn starts.

        Raises:
            RuntimeError: The boundary was not armed or does not match the armed turn.
        """
        boundary = self.armed_boundary
        if boundary is None:
            raise RuntimeError("AgentHarness received an unarmed request boundary")
        if snapshot.turn != boundary.turn or snapshot.had_tool_calls != boundary.had_tool_calls:
            raise RuntimeError("AgentHarness request boundary did not match its completed turn")
        self.armed_boundary = None

        if self.boundary_preparer is not None and (
            not boundary.stop_by_default
            or getattr(self.boundary_preparer, "prepare_on_stop", True) is not False
        ):
            decision = await self.boundary_preparer.prepare_boundary(
                context=HarnessBoundaryContext(
                    snapshot=deepcopy(snapshot),
                    messages=tuple(detached_message(row) for row in self.get_messages()),
                    active_from=self.active_from,
                    injected_messages=tuple(
                        message.model_copy(deep=True) for message in boundary.injected_messages
                    ),
                    stop_by_default=boundary.stop_by_default,
                )
            )
            if decision is not None:
                decision = deepcopy(decision)
                self.pending_transcript_replacement = decision.transcript_replacement(
                    snapshot.continuation_messages
                )
                return decision

        if boundary.injected_messages:
            if snapshot.can_append_user_messages:
                return RequestBoundaryDecision(
                    extra_messages=tuple(
                        message.model_copy(deep=True) for message in boundary.injected_messages
                    )
                )
            # Cursor-less structured history cannot be flattened into
            # extras. Replace from the complete normalized transcript,
            # retaining assistant/tool pairs atomically.
            return RequestBoundaryDecision(messages=self.provider_history())
        return RequestBoundaryDecision(stop=boundary.stop_by_default)

    async def recover_context_overflow(
        self, *, snapshot: ContextOverflowSnapshot
    ) -> RequestBoundaryDecision | ContextOverflowFailure | None:
        """Forward a rejected request to the session's overflow hook.

        Args:
            snapshot (ContextOverflowSnapshot): State of the rejected request.

        Returns:
            RequestBoundaryDecision | ContextOverflowFailure | None: The hook's answer.
                A retry decision's replacement is kept for the runner to apply when the
                next turn starts.

        Raises:
            RuntimeError: No overflow hook was configured.
        """
        if self.context_overflow_hook is None:
            raise RuntimeError("AgentHarness received context overflow without a recovery hook")
        decision = await self.context_overflow_hook.recover_context_overflow(
            snapshot=deepcopy(snapshot)
        )
        if isinstance(decision, RequestBoundaryDecision):
            decision = deepcopy(decision)
            self.pending_transcript_replacement = decision.transcript_replacement(
                snapshot.continuation_messages
            )
        return decision

    def take_transcript_replacement(self) -> tuple[Message, ...] | None:
        """Consume the accepted decision's replacement without changing the transcript.

        Returns:
            tuple[Message, ...] | None: Replacement rows for the runner to apply,
            or None if no replacement is pending or the decision stopped the run.
            An empty tuple is a valid replacement that clears the transcript.
        """
        replacement = self.pending_transcript_replacement
        self.pending_transcript_replacement = None
        return replacement
