"""End-to-end verification steps through the shared executor."""

from collections.abc import Mapping
from pathlib import Path

import anyio
import pytest

from wisp.coding.tool_execution import ConfiguredToolExecutor
from wisp.events import (
    ToolApprovalRequested,
    ToolExecutionEnded,
    ToolExecutionProgress,
    ToolNestedCallEnded,
    WispEvent,
)
from wisp.providers.events import ToolCall
from wisp.runtime.registry import ToolRegistry
from wisp.tools.approval import ToolApprovalDecision, ToolApprovalPolicy
from wisp.tools.base import Tool
from wisp.tools.context import ToolContext
from wisp.tools.policy import ToolPolicy
from wisp.tools.shell.supervisor import ProcessSupervisor
from wisp.tools.shell.tool import BashTool

pytestmark = pytest.mark.process


def _call(*commands: str, **options: object) -> ToolCall:
    return ToolCall(
        call_id="check",
        name="bash",
        arguments={
            "operation": "verify",
            "steps": [{"command": cmd} for cmd in commands],
            **options,
        },
    )


async def _run(
    root: Path,
    call: ToolCall,
    approval: ToolApprovalPolicy | None = None,
    *,
    budget: int = 4096,
    stall_end: bool = False,
) -> tuple[ToolExecutionEnded, list[WispEvent]]:
    events: list[WispEvent] = []

    async def sink(event: WispEvent) -> None:
        events.append(event)
        if stall_end and isinstance(event, ToolNestedCallEnded):
            await anyio.sleep_forever()

    registry = ToolRegistry()
    shell = BashTool(ProcessSupervisor(max_processes=1))
    registry.register(shell)
    executor = ConfiguredToolExecutor(
        registry=registry,
        policy=ToolPolicy.allow_all_tools(),
        context=ToolContext(cwd=root, max_output_bytes=budget),
        approval_policy=approval or ToolApprovalPolicy.approve_all(),
        progress_sink=sink,
    )
    try:
        results = [e async for e in executor.execute(call) if isinstance(e, ToolExecutionEnded)]
        return results[0], events
    finally:
        await shell.aclose()


@pytest.mark.parametrize("stop", [True, False])
def test_preserves_first_failure_and_individual_status(tmp_path: Path, stop: bool) -> None:
    call = _call("printf first", "echo bad >&2; exit 7", "touch last", stop_on_failure=stop)
    result, _ = anyio.run(_run, tmp_path, call)
    assert not result.is_error and result.exit_code == 7
    assert result.summary == "Verification"
    assert (tmp_path / "last").exists() is not stop
    assert [c.summary for c in result.nested_calls] == (
        ["exit 0", "exit 7"] if stop else ["exit 0", "exit 7", "exit 0"]
    )
    assert "first" in result.output and "bad" in result.output
    assert all(c.duration_ms >= 0 for c in result.nested_calls)


class _FirstOnly(ToolApprovalPolicy):
    async def await_approval(
        self, tool: Tool, *, call_id: str, arguments: Mapping[str, object]
    ) -> ToolApprovalDecision:
        return ToolApprovalDecision(approved=arguments["command"] == "touch first")


def test_denial_stops_even_with_continue_enabled(tmp_path: Path) -> None:
    call = _call("touch first", "touch denied", "touch last", stop_on_failure=False)
    result, events = anyio.run(_run, tmp_path, call, _FirstOnly())
    assert result.failure_code == "approval_denied"
    assert [x.name for x in tmp_path.iterdir()] == ["first"]
    requests = [e for e in events if isinstance(e, ToolApprovalRequested)]
    assert [e.arguments["command"] for e in requests] == ["touch first", "touch denied"]
    assert [e.call_id for e in requests] == [c.call_id for c in result.nested_calls]
    assert len(set(c.call_id for c in result.nested_calls)) == 2


@pytest.mark.parametrize(
    "bad",
    [
        {},
        {"command": "x", "operation": "start"},
        {"command": "x", "timeout": False},
        {"command": "x", "cwd": "."},
        {"command": "\0"},
        {"command": "x", "timeuot": 5},
    ],
)
def test_invalid_late_step_prevents_all_execution(tmp_path: Path, bad: dict[str, object]) -> None:
    call = _call(steps=[{"command": "touch early"}, bad])
    result, events = anyio.run(_run, tmp_path, call, _FirstOnly())
    assert result.failure_code == "invalid_arguments" and not events
    assert not list(tmp_path.iterdir())


def test_total_deadline_stops_following_steps(tmp_path: Path) -> None:
    call = _call("touch first", "sleep 30", "touch late", timeout=1, stop_on_failure=False)
    result, _ = anyio.run(_run, tmp_path, call)
    assert result.failure_code == "timeout"
    assert (tmp_path / "first").exists() and not (tmp_path / "late").exists()
    assert len(result.nested_calls) == 2


def test_bounded_output_includes_all_step_statuses(tmp_path: Path) -> None:
    call = _call("printf '%01000d' 0", "grep absent /dev/null")
    result, _ = anyio.run(lambda: _run(tmp_path, call, budget=160))
    assert result.truncated and len(result.output.encode()) <= 160
    assert "exit 0" in result.output and "exit 1" in result.output
    assert result.summary == "No matches"
    assert result.nested_calls[-1].summary == "exit 1 · No matches"


def test_cancelling_during_approval_preserves_audit_without_running(tmp_path: Path) -> None:
    async def run() -> None:
        registry = ToolRegistry()
        shell = BashTool()
        registry.register(shell)
        with anyio.CancelScope() as cancellation:

            async def sink(event: WispEvent) -> None:
                if isinstance(event, ToolApprovalRequested):
                    cancellation.cancel()
                    await anyio.lowlevel.checkpoint()

            executor = ConfiguredToolExecutor(
                registry=registry,
                policy=ToolPolicy.allow_all_tools(),
                context=ToolContext(cwd=tmp_path),
                approval_policy=_FirstOnly(),
                progress_sink=sink,
            )
            async for _ in executor.execute(_call("touch first", "touch late")):
                pytest.fail("Cancelled plan returned a terminal event")
        await shell.aclose()
        assert cancellation.cancelled_caught
        audit = executor.unsaved_nested_calls("check", forget=True)
        assert len(audit.calls) == 1 and audit.calls[0].is_error

    anyio.run(run)
    assert not list(tmp_path.iterdir())


def test_individual_timeout_always_stops_execution(tmp_path: Path) -> None:
    call = _call(
        steps=[{"command": "sleep 30", "timeout": 1}, {"command": "touch late"}],
        timeout=10,
        stop_on_failure=False,
    )
    result, _ = anyio.run(_run, tmp_path, call)
    assert result.failure_code == "timeout" and len(result.nested_calls) == 1
    assert not (tmp_path / "late").exists()


def test_late_failure_reported_before_clipped_successes(tmp_path: Path) -> None:
    call = _call(*(["true"] * 7), "exit 7")
    result, _ = anyio.run(lambda: _run(tmp_path, call, budget=80))
    assert "exit 7" in result.output and result.truncated


@pytest.mark.parametrize("stall", [False, True])
def test_later_timeout_keeps_completed_failure(tmp_path: Path, stall: bool) -> None:
    call = _call("exit 7", "sleep 30", timeout=1, stop_on_failure=False)
    result, _ = anyio.run(lambda: _run(tmp_path, call, stall_end=stall))
    assert result.summary is None
    assert result.failure_code == "timeout" and result.exit_code == 7
    assert "exit 7" in result.output and "timeout" in result.output
    assert result.nested_calls[0].is_error


def test_status_metadata_survives_one_byte_budget(tmp_path: Path) -> None:
    result, _ = anyio.run(lambda: _run(tmp_path, _call("true", "exit 7"), budget=1))
    assert "exit 7" in result.output and result.truncated


def test_live_progress_belongs_to_parent_across_steps(tmp_path: Path) -> None:
    call = _call("true", "printf start; printf working >&2; sleep 30", timeout=2)
    result, events = anyio.run(_run, tmp_path, call)
    progress = [e for e in events if isinstance(e, ToolExecutionProgress)]
    assert progress and all(e.call_id == call.call_id and e.name == "bash" for e in progress)
    assert progress[-1].stdout_tail == "start" and progress[-1].stderr_tail == "working"
    assert (progress[-1].stdout_bytes, progress[-1].stderr_bytes) == (5, 7)
    assert result.failure_code == "timeout"


def test_bad_edit_chain_in_late_step_never_starts_plan(tmp_path: Path) -> None:
    command = "python3 - <<'PY'\nassert False\np.write_text(text)\nPY\npytest --version"
    result, events = anyio.run(_run, tmp_path, _call("touch first", command), _FirstOnly())
    assert result.failure_code == "invalid_arguments"
    assert not events and not list(tmp_path.iterdir())


def test_verification_retains_first_setup_failure(tmp_path: Path) -> None:
    call = _call("wisp_missing_executable_fixture", "false", stop_on_failure=False)
    result, _ = anyio.run(_run, tmp_path, call)
    assert result.exit_code == 127 and result.summary == "Environment"
    assert result.nested_calls[0].summary == "exit 127 · Environment"
    assert result.nested_calls[-1].summary == "exit 1"
