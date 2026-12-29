"""Shell arguments are checked before approval and at direct invocation."""

from __future__ import annotations

import asyncio
from pathlib import Path

import pytest

from wisp.coding.tool_execution import ConfiguredToolExecutor
from wisp.events import ToolApprovalRequested, ToolApprovalReviewed, ToolExecutionEnded
from wisp.providers.events import ToolCall
from wisp.runtime.registry import ToolRegistry
from wisp.tools.approval import ToolApprovalPolicy
from wisp.tools.context import ToolContext
from wisp.tools.policy import ToolPolicy
from wisp.tools.result import ToolArgumentError
from wisp.tools.shell.tool import BashTool


@pytest.mark.parametrize(
    ("arguments", "correction"),
    [
        ({"timeuot": 10}, "timeout"),
        ({"lifetime_seconds": 3}, "timeout"),
        ({"notify_on_exit": True}, "run"),
        ({"yield_seconds": 10}, "run"),
        ({"timeout": None}, "timeout"),
        ({"process_id": "private"}, "run"),
        ({"operation": "start", "timeout": 5}, "lifetime_seconds"),
        ({"operation": "poll", "process_id": "private"}, "wait_seconds"),
        ({"operation": "cancel", "process_id": "private"}, "cancel"),
    ],
)
def test_mismatched_options_never_reach_approval_or_execution(
    tmp_path: Path, arguments: dict[str, object], correction: str
) -> None:
    arguments = {"command": "echo private > marker", **arguments}
    tool = BashTool()
    registry = ToolRegistry()
    registry.register(tool)
    context = ToolContext(cwd=tmp_path)
    executor = ConfiguredToolExecutor(
        registry=registry,
        context=context,
        policy=ToolPolicy.allow_all_tools(),
        approval_policy=ToolApprovalPolicy.require_approval(),
    )

    async def run() -> None:
        try:
            call = ToolCall(call_id="bad", name="bash", arguments=arguments)
            events = [event async for event in executor.execute(call)]
            assert not any(
                isinstance(e, ToolApprovalRequested | ToolApprovalReviewed) for e in events
            )
            ended = next(e for e in events if isinstance(e, ToolExecutionEnded))
            assert ended.failure_code == "invalid_arguments" and ended.retryable
            assert correction in ended.output and "private" not in ended.output
            with pytest.raises(ToolArgumentError):
                await tool.run(arguments, context)
            assert not (tmp_path / "marker").exists()
        finally:
            await tool.aclose()

    asyncio.run(run())


@pytest.mark.parametrize(
    "arguments",
    [
        {"command": "echo", "timeout": False},
        {"command": "echo", "operation": "start", "yield_seconds": 10**400},
        {"command": "echo", "operation": "start", "lifetime_seconds": float("nan")},
        {"operation": "cancel", "process_id": "  "},
        {"operation": "poll", "process_id": "id", "until": "never"},
        {"command": "echo", "private": "private"},
        {"command": "echo\x00private"},
    ],
)
def test_argument_errors_do_not_echo_untrusted_input(arguments: dict[str, object]) -> None:
    problem = BashTool().check_arguments(arguments)
    assert problem and "private" not in problem
