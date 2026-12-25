"""Pure provider and tool-call agent loop."""

from __future__ import annotations

from collections.abc import AsyncGenerator, Sequence
from dataclasses import dataclass, field

from typing_extensions import TypeAliasType

from wisp.agent.context_budget import RequestContextCache, estimate_context_budget
from wisp.agent.turn_lifecycle import TurnLifecycle
from wisp.events import (
    ContextBudget,
    ContextEstimated,
    ContextOverflow,
    ContextPressure,
    ErrorEvent,
    MessageCompleted,
    MessageDelta,
    MessageStarted,
    ProviderRetrying,
    TokenUsage,
    ToolApprovalRequested,
    ToolApprovalResolved,
    ToolApprovalReviewed,
    ToolCallRequested,
    ToolExecutionEnded,
    ToolExecutionStarted,
    ToolResultReady,
    TurnCompleted,
    TurnStarted,
    WebSearchPerformed,
)
from wisp.messages import Message
from wisp.providers.base import (
    ContextOverflowError,
    is_context_overflow_message,
)
from wisp.providers.events import ProviderFailureKind

from .boundary_transitions import decide_next_request, recover_from_overflow
from .config import AgentLoopConfig, ToolIterationLimitError
from .continuation import ContinuationState
from .model_response import (
    CancelledModelResponse,
    FailedModelResponse,
    ModelResponseStream,
    OverflowModelResponse,
)
from .provider_lifecycle import CompletedProviderResponse
from .response_projection import project_completed_response
from .stream_cleanup import closing_stream
from .tool_execution import CancelledToolBatch, ToolBatch

AgentLoopEvent = TypeAliasType(
    "AgentLoopEvent",
    TurnStarted
    | ContextEstimated
    | ProviderRetrying
    | MessageStarted
    | MessageDelta
    | WebSearchPerformed
    | MessageCompleted
    | ContextPressure
    | ContextOverflow
    | ToolCallRequested
    | ToolExecutionStarted
    | ToolApprovalRequested
    | ToolApprovalResolved
    | ToolApprovalReviewed
    | ToolExecutionEnded
    | ToolResultReady
    | TurnCompleted
    | ErrorEvent,
)


@dataclass(frozen=True, slots=True)
class _ResponseFailure:
    """Display and recovery fields for a failed or overflowed model response."""

    message: str
    kind: ProviderFailureKind
    content: str
    response_id: str | None
    started: bool
    had_streamed_delta: bool
    raise_overflow: ContextOverflowError | None


def _classify_failed_response(
    config: AgentLoopConfig,
    outcome: OverflowModelResponse | FailedModelResponse,
) -> _ResponseFailure:
    """Map a typed model-response failure onto loop recovery fields.

    Args:
        config (AgentLoopConfig): Run configuration, including the optional overflow hook.
        outcome (OverflowModelResponse | FailedModelResponse): Terminal model-response result.

    Returns:
        _ResponseFailure: Display fields and whether the original overflow must be
            re-raised after the opened message is closed. Recovery itself stays in the
            runner so ContextOverflow is published before the hook runs.
    """

    if isinstance(outcome, OverflowModelResponse):
        return _ResponseFailure(
            message=str(outcome.error),
            kind="context_overflow",
            content=outcome.content,
            response_id=outcome.started_response_id,
            started=outcome.started,
            had_streamed_delta=outcome.had_streamed_delta,
            raise_overflow=(outcome.error if config.context_overflow_hook is None else None),
        )
    failure = outcome.failed.response
    kind: ProviderFailureKind = (
        "context_overflow"
        if failure.failure_kind == "context_overflow"
        or is_context_overflow_message(failure.message)
        else failure.failure_kind
    )
    return _ResponseFailure(
        message=failure.message,
        kind=kind,
        content=outcome.failed.content,
        response_id=outcome.failed.response_id,
        started=outcome.started,
        had_streamed_delta=outcome.had_streamed_delta,
        raise_overflow=None,
    )


def _context_overflow_event(config: AgentLoopConfig, *, turn: int, message: str) -> ContextOverflow:
    """Build the public overflow event for the active turn.

    Args:
        config (AgentLoopConfig): Provider identity and configured context window.
        turn (int): Number of the rejected turn.
        message (str): Provider or raised overflow description.

    Returns:
        ContextOverflow: Event using the configured provider, model, and window.
    """

    return ContextOverflow(
        turn=turn,
        provider=config.provider.name,
        model=config.selected_model,
        context_window=config.context_window,
        message=message,
    )


def _estimate_request_context(
    config: AgentLoopConfig, request_messages: Sequence[Message], cache: RequestContextCache
) -> ContextBudget:
    """Estimate the next request's context use from its messages and tool schemas.

    Args:
        config (AgentLoopConfig): Provider identity, tools, and context limits.
        request_messages (Sequence[Message]): Base history followed by the continuation.
        cache (RequestContextCache): Measurements retained across this loop’s requests.

    Returns:
        ContextBudget: Estimate calibrated by the latest provider-observed usage, if any.
    """

    previous_observation = next(
        (
            message.context_observation
            for message in reversed(request_messages)
            if message.context_observation is not None
        ),
        None,
    )
    return estimate_context_budget(
        request_messages,
        config.tools,
        context_window=config.context_window,
        reserve_tokens=config.context_reserve_tokens,
        observation=previous_observation,
        cache=cache,
        provider=config.provider.name,
        model=config.selected_model,
    )


def _context_pressure_event(
    config: AgentLoopConfig, *, turn: int, usage: TokenUsage | None
) -> ContextPressure | None:
    """Build a pressure event when observed input usage crosses the configured threshold.

    Args:
        config (AgentLoopConfig): Provider identity, context window, and threshold.
        turn (int): Number of the completed turn.
        usage (TokenUsage | None): Usage reported for the completed response.

    Returns:
        ContextPressure | None: Event for the turn, or None when usage or the window is
            unknown, or the threshold has not been reached.
    """

    if usage is None or config.context_window is None:
        return None
    pressure_ratio = usage.input_tokens / config.context_window
    if pressure_ratio < config.context_pressure_threshold:
        return None
    return ContextPressure(
        turn=turn,
        provider=config.provider.name,
        model=config.selected_model,
        context_window=config.context_window,
        observed_tokens=usage.input_tokens,
        remaining_tokens=max(0, config.context_window - usage.input_tokens),
        pressure_ratio=pressure_ratio,
    )


@dataclass(slots=True)
class _AgentLoopState:
    """Turn counters plus the extracted continuation cursor/transcript."""

    turn: int
    tool_iterations: int
    continuation: ContinuationState = field(default_factory=ContinuationState)

    def begin_turn(self) -> int:
        """Advance the provider-request counter.

        Returns:
            int: Number assigned to the new turn.
        """
        self.turn += 1
        return self.turn

    def begin_tool_round(self, maximum: int | None) -> None:
        """Reserve one tool iteration before executing a batch.

        Args:
            maximum (int | None): Total allowed batches, or None for no limit.

        Raises:
            ToolIterationLimitError: The existing count has already reached the limit.
        """
        if maximum is not None and self.tool_iterations >= maximum:
            raise ToolIterationLimitError(f"Maximum tool iterations exceeded: {maximum}")
        self.tool_iterations += 1


async def run_agent_loop(
    config: AgentLoopConfig,
    *,
    messages: Sequence[Message],
) -> AsyncGenerator[AgentLoopEvent, None]:
    """Stream model responses and tool batches until the run stops.

    Each turn contains one model response and its requested tool batch, if any.
    Without a boundary hook, a response with tools continues and a response without
    tools ends the run. Hooks can inject messages or replace/rebase context between
    requests; persistence and frontend behavior belong to the caller.

    Args:
        config (AgentLoopConfig): Provider, executor, limits, and optional policy hooks.
        messages (Sequence[Message]): Base history for the first request. Continuation
            is tracked separately; this sequence is not appended to by the loop.

    Yields:
        AgentLoopEvent: Ordered turn, context, message, tool, and error events.
            MessageCompleted precedes tool execution; TurnCompleted ends one turn,
            not necessarily the run.

    Examples:
        Collect completed messages using application-supplied configuration and history::

            from wisp.agent.loop import run_agent_loop
            from wisp.events import MessageCompleted

            async def completed_messages(config, history):
                messages = []
                async for event in run_agent_loop(config, messages=history):
                    if isinstance(event, MessageCompleted):
                        messages.append(event)
                return messages

    Raises:
        ContextOverflowError: A raised provider overflow has no recovery hook, or
            overflow handling itself raises. Deferred errors can still re-raise.
        Exception: Unexpected provider, executor, token, or hook failures propagate
            after error events. Typed provider failures normally end the stream instead.
    """

    state = _AgentLoopState(
        turn=config.turn_offset,
        tool_iterations=config.tool_iteration_offset,
    )
    # `lifecycle` -- not `state.turn > 0` -- knows whether this invocation has a
    # turn in flight, since a nonzero `turn_offset` makes the count positive
    # before any `TurnStarted`.
    lifecycle = TurnLifecycle()
    context_cache = RequestContextCache()
    consumer_closed = False
    response_cancelled = False
    response_stream: ModelResponseStream | None = None

    try:
        while True:
            if config.cancellation_requested():
                for event in lifecycle.cancelled_events():
                    yield event
                return
            turn = state.begin_turn()
            yield lifecycle.start(turn)
            if config.cancellation_requested():
                for event in lifecycle.cancelled_events():
                    yield event
                return
            request_messages = (*messages, *state.continuation.continuation_messages)
            context_budget = _estimate_request_context(config, request_messages, context_cache)
            yield ContextEstimated(
                turn=turn,
                provider=config.provider.name,
                model=config.selected_model,
                budget=context_budget,
            )

            response_stream = ModelResponseStream(
                config,
                messages=messages,
                tool_results=state.continuation.pending_tool_results,
                extra_messages=state.continuation.pending_extra_messages,
                previous_response_id=state.continuation.previous_response_id,
            )
            async with closing_stream(response_stream.events(turn=turn)) as response_events:
                try:
                    async for provider_event in response_events:
                        if response_cancelled:
                            # The turn is already terminal; never forward a later event.
                            raise RuntimeError("Model response emitted an event after cancellation")
                        if isinstance(provider_event, CancelledModelResponse):
                            # Publish cancellation terminals before model-stream cleanup,
                            # but keep public turn ownership in this runner.
                            response_cancelled = True
                            for event in lifecycle.cancelled_events():
                                yield event
                            continue
                        yield provider_event
                except GeneratorExit:
                    consumer_closed = True
                    raise
            outcome = response_stream.outcome
            if outcome is None:
                raise RuntimeError("Provider turn ended without a typed outcome")
            if isinstance(outcome, CancelledModelResponse):
                return

            if isinstance(outcome, OverflowModelResponse | FailedModelResponse):
                failure = _classify_failed_response(config, outcome)
                # Close an opened message before recovery can start another turn.
                if failure.started:
                    yield MessageCompleted(
                        turn=turn,
                        content=failure.content,
                        finish_reason="error",
                        response_id=failure.response_id,
                    )
                # Raised overflow without a hook retains its exception contract;
                # the outer handler owns its terminal events and re-raises.
                if failure.raise_overflow is not None:
                    raise failure.raise_overflow
                failure_message = failure.message
                if failure.kind == "context_overflow":
                    yield _context_overflow_event(config, turn=turn, message=failure.message)
                    recovery = await recover_from_overflow(
                        config,
                        state.continuation,
                        turn=turn,
                        tool_iterations=state.tool_iterations,
                        messages=messages,
                        context_budget=context_budget,
                        had_streamed_delta=failure.had_streamed_delta,
                        message=failure.message,
                    )
                    messages = recovery.messages
                    if recovery.retry:
                        yield lifecycle.complete("failed", "error")
                        continue
                    if recovery.failure_message is not None:
                        failure_message = recovery.failure_message
                for event in lifecycle.terminal_events(
                    failure_message,
                    outcome="cancelled" if failure.kind == "aborted" else "failed",
                ):
                    yield event
                return
            if not isinstance(outcome, CompletedProviderResponse):
                raise RuntimeError("Provider turn ended without a completed response")
            completed = outcome
            response = completed.response
            tool_calls = response.tool_calls
            projection = project_completed_response(
                config,
                completed,
                turn=turn,
                request_messages=request_messages,
                context_cache=context_cache,
            )
            yield projection.event
            state.continuation.record_response(
                projection.to_continuation_message(), response_id=completed.response_id
            )
            pressure = _context_pressure_event(config, turn=turn, usage=projection.event.usage)
            if pressure is not None:
                yield pressure

            had_tool_calls = bool(tool_calls)
            if had_tool_calls:
                if config.cancellation_requested():
                    for event in lifecycle.cancelled_events():
                        yield event
                    return
                state.begin_tool_round(config.max_tool_iterations)
                tool_batch = ToolBatch(
                    tool_executor=config.tool_executor,
                    tool_calls=tool_calls,
                    truncated=response.finish_reason == "length",
                    is_cancelled=config.cancellation_requested,
                    on_result=state.continuation.record_tool_result,
                )
                async with closing_stream(tool_batch.events()) as tool_events:
                    try:
                        async for tool_event in tool_events:
                            yield tool_event
                    except GeneratorExit:
                        consumer_closed = True
                        raise
                tool_outcome = tool_batch.outcome
                if tool_outcome is None:
                    raise RuntimeError("Tool round ended without a typed outcome")
                results = tool_outcome.results
                # A cancelled batch ends the run, so no request would carry its images.
                if (
                    config.tool_result_image_loader is not None
                    and not isinstance(tool_outcome, CancelledToolBatch)
                    and any(result.images for result in results)
                ):
                    results = await config.tool_result_image_loader(results)
                state.continuation.complete_tool_round(results)
                if isinstance(tool_outcome, CancelledToolBatch):
                    for event in lifecycle.cancelled_events():
                        yield event
                    return
            # Completing here closes the turn, so a boundary-hook failure below
            # cannot complete it a second time.
            yield lifecycle.complete("completed", response.finish_reason)
            stop = not had_tool_calls
            if not config.cancellation_requested():
                messages, stop = await decide_next_request(
                    config,
                    state.continuation,
                    turn=turn,
                    tool_iterations=state.tool_iterations,
                    messages=messages,
                    had_tool_calls=had_tool_calls,
                    stop_by_default=stop,
                )
            if stop:
                break
    except Exception as exc:
        # Cleanup cannot publish events into a closed consumer or recover a cancelled turn.
        if consumer_closed or response_cancelled:
            raise
        # A provider that raised mid-stream leaves its message open; close it with the
        # partial text, as a typed failure does, before the turn's terminal events.
        unfinished = response_stream.unfinished if response_stream is not None else None
        if unfinished is not None:
            yield MessageCompleted(
                turn=state.turn,
                content=unfinished.content,
                finish_reason="error",
                response_id=unfinished.started_response_id,
            )
        # ContextOverflow reports a provider rejecting an open turn's request. An
        # overflow raised at the request boundary, after the turn completed, sent no
        # request; it publishes only the error below.
        if isinstance(exc, ContextOverflowError) and lifecycle.open_turn is not None:
            yield _context_overflow_event(config, turn=state.turn, message=str(exc))
        for event in lifecycle.terminal_events(str(exc), outcome="failed"):
            yield event
        raise


__all__ = [
    "AgentLoopEvent",
    "run_agent_loop",
]
