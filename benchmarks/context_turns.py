"""Profile five consecutive requests in one agent loop using only local fixtures."""

from __future__ import annotations

import json
from collections.abc import AsyncIterator
from dataclasses import asdict, dataclass
from hashlib import sha256
from statistics import median
from time import perf_counter_ns

import anyio

from benchmarks.context_estimation import benchmark_tools
from wisp.agent.loop import AgentLoopConfig, run_agent_loop
from wisp.events import (
    ContextBudget,
    ContextEstimated,
    MessageCompleted,
    ToolCallSnapshot,
    ToolExecutionEnded,
    TurnStarted,
)
from wisp.messages import Message
from wisp.providers.events import (
    ProviderEvent,
    ProviderResponseCompleted,
    ProviderResponseStarted,
    ProviderToolCallCompleted,
    ProviderUsage,
    ToolCall,
)
from wisp.providers.fake import ScriptedProvider


@dataclass(frozen=True)
class TurnSample:
    first_ms: float
    subsequent_ms: float
    result_digest: str


@dataclass(frozen=True)
class _Reader:
    output: str

    async def execute(self, tool_call: ToolCall) -> AsyncIterator[ToolExecutionEnded]:
        yield ToolExecutionEnded(
            call_id=tool_call.call_id, name=tool_call.name, output=self.output, is_error=False
        )


def _history(count: int, output: str) -> tuple[Message, ...]:
    if count < 4 or count % 4:
        raise ValueError("History must contain complete four-message exchanges")
    messages: list[Message] = []
    for index in range(count // 4):
        call = ToolCallSnapshot(
            call_id=str(index), name="read", arguments={"path": f"src/{index}.txt"}
        )
        messages.extend(
            (
                Message(role="user", content=f"read file {index}"),
                Message(role="assistant", content="reading", tool_calls=(call,)),
                Message(role="tool", content=output, tool_call_id=call.call_id, tool_name="read"),
                Message(role="assistant", content="done"),
            )
        )
    return tuple(messages)


def _provider() -> ScriptedProvider:
    streams: list[list[ProviderEvent]] = []
    for index in range(5):
        call = ToolCall(call_id=f"c{index}", name="read", arguments={"path": "doc"})
        last = index == 4
        streams.append(
            [
                ProviderResponseStarted(model="scripted"),
                *([] if last else [ProviderToolCallCompleted(tool_call=call)]),
                ProviderResponseCompleted(
                    content="ok",
                    tool_calls=() if last else (call,),
                    response_id=f"r{index}",
                    usage=ProviderUsage(
                        input_tokens=23 + index, output_tokens=3, total_tokens=26 + index
                    ),
                    finish_reason="stop" if last else "tool_calls",
                ),
            ]
        )
    return ScriptedProvider(streams)


async def measure_turns(history: tuple[Message, ...], output: str) -> TurnSample:
    """Time request preparation through completion, excluding tool execution."""
    config = AgentLoopConfig(
        provider=_provider(), tool_executor=_Reader(output), tools=benchmark_tools(20)
    )
    elapsed: list[float] = []
    budgets: list[ContextBudget] = []
    fingerprints: list[str] = []
    async for event in run_agent_loop(config, messages=history):
        if isinstance(event, TurnStarted):
            start = perf_counter_ns()
        elif isinstance(event, ContextEstimated):
            budgets.append(event.budget)
        elif isinstance(event, MessageCompleted):
            elapsed.append((perf_counter_ns() - start) / 1e6)
            assert event.context_observation is not None
            fingerprints.append(event.context_observation.context_fingerprint)
    assert len(elapsed) == len(budgets) == 5
    assert all(budget.observed_is_current for budget in budgets[1:])
    results = [[budget.model_dump(mode="json") for budget in budgets], fingerprints]
    digest = sha256(json.dumps(results, sort_keys=True).encode()).hexdigest()
    return TurnSample(elapsed[0], median(elapsed[1:]), digest)


async def main() -> None:
    for count, size in ((1000, 16384), (5000, 16384), (50000, 256)):
        output = "x" * size
        history = _history(count, output)
        samples = [await measure_turns(history, output) for _ in range(5)]
        assert len({sample.result_digest for sample in samples}) == 1
        print(
            json.dumps(
                {
                    "messages": count,
                    "tool_bytes": size,
                    "runs": [asdict(sample) for sample in samples],
                }
            )
        )


if __name__ == "__main__":
    anyio.run(main)
