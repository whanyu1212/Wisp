"""CI checks for the offline approval benchmark. No developer tools are launched."""

import asyncio
from pathlib import Path

import pytest

from evals.approvals.__main__ import _versions
from evals.approvals.metrics import Result, Step, Suite, totals
from evals.approvals.report import compare, report
from evals.approvals.runner import FixtureSupervisor, WorkflowProvider, matches_request, run_case
from evals.approvals.scenarios import TASKS, Case, cases
from wisp.events import ToolApprovalRequested, ToolApprovalReviewed, ToolExecutionEnded
from wisp.tools.shell.supervisor import ProcessSupervisor


def test_holdouts_stay_separate() -> None:
    primary = [c for c in cases() if c.group == "baseline"]
    assert len({(c.task.key, c.mode) for c in primary}) == len(primary) == 36
    assert {c.task.check for c in cases(holdout=True)}.isdisjoint(c.task.check for c in cases())


def test_rust_workflows_use_cargo() -> None:
    rust = [task for task in TASKS if task.key.startswith("R")]
    assert [task.check for task in rust] == [
        "cargo test --offline",
        "cargo check --offline",
        "cargo clippy --offline -- -D warnings",
        "cargo fmt --check",
    ]
    assert rust[-1].verify == (rust[2].check, rust[0].check, "cargo build --offline")
    assert "cargo test --offline --test add" in {c.task.check for c in cases(holdout=True)}


def test_probes_use_offline_environment(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    def probe(args: list[str], *, cwd: Path, env: dict[str, str], text: bool, timeout: int) -> str:
        assert cwd == tmp_path
        assert env["HOME"] == str(tmp_path)
        assert env["RUSTUP_AUTO_INSTALL"] == "0"
        assert env["CARGO_NET_OFFLINE"] == "true"
        assert "RUSTUP_TOOLCHAIN" not in env
        assert args[:2] != ["cargo", "gc"]
        return " ".join(args)

    monkeypatch.setenv("RUSTUP_TOOLCHAIN", "uninstalled")
    monkeypatch.setattr("subprocess.check_output", probe)
    versions = _versions(tmp_path)
    assert versions["rustc"] == "rustc --version"
    assert versions["cargo"] == "cargo --version"
    assert versions["clippy"] == "cargo clippy --version"
    assert versions["rustfmt"] == "cargo fmt --version"


@pytest.mark.parametrize(
    "change",
    [
        {"arguments": {"command": "pytest -q other.py", "timeout": 45}},
        {"arguments": {"command": "pytest -q", "cwd": "..", "timeout": 45}},
        {"call_id": "stale"},
        {"outside_sandbox": False},
        {"grants_allowed": False},
        {"target": "proxy"},
    ],
)
def test_approval_requires_exact_match(change: dict[str, object]) -> None:
    call = next(c for c in TASKS[0].calls() if c.call_id == "diagnose")
    request = ToolApprovalRequested(
        call_id=call.call_id,
        name="bash",
        arguments=call.arguments,
        safety="command",
        outside_sandbox=True,
    )
    assert matches_request(request, call)
    assert not matches_request(request.model_copy(update=change), call)


def test_blocks_unrestricted_fallback(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    async def unexpected(*args: object, **kwargs: object) -> None:
        pytest.fail("unexpected spawn")

    monkeypatch.setattr(ProcessSupervisor, "_spawn", unexpected)
    provider = WorkflowProvider([], "permissive")
    provider.current = next(c for c in TASKS[0].calls() if c.call_id == "diagnose")
    step = Step(call_id="diagnose", action="pytest -q")
    supervisor = FixtureSupervisor(tmp_path, provider, {"diagnose": step})
    supervisor.approved = "other"
    with pytest.raises(RuntimeError, match="one-time approval"):
        asyncio.run(supervisor._spawn("pytest -q", cwd=tmp_path, env=None))
    assert supervisor.blocked and step.launch is None


def test_preparation_failure_stops_launch(monkeypatch: pytest.MonkeyPatch) -> None:
    def unavailable(*args: object, **kwargs: object) -> None:
        raise OSError("sandbox unavailable")

    async def unexpected(*args: object, **kwargs: object) -> None:
        pytest.fail("unexpected spawn")

    monkeypatch.setattr("wisp.coding.tool_execution.prepare_seatbelt", unavailable)
    monkeypatch.setattr(ProcessSupervisor, "_spawn", unexpected)
    result = asyncio.run(run_case(Case(TASKS[0])))
    assert not result.completed
    counts = totals([result])
    assert counts["sandbox_preparation"] == counts["incomplete_prompts"] == 2
    assert counts["repeated"] == 1
    assert counts["unrestricted"] == counts["reviews"] == 0
    assert counts["workspace_edit_v1"] == 2


@pytest.mark.parametrize(
    ("reason", "provider", "classification"),
    [
        ("unsupported command", None, "preflight"),
        (
            "The per-run command review budget is exhausted; approve manually.",
            None,
            "budget_exhausted",
        ),
        ("Scripted conservative review", "scripted", "reviewer_ask"),
    ],
)
def test_separates_review_sources(reason: str, provider: str | None, classification: str) -> None:
    step = Step(call_id="diagnose", action="ruff check .")
    step.assessment(
        ToolApprovalReviewed(
            call_id=step.call_id,
            name="bash",
            verdict="ask",
            reason=reason,
            provider=provider,
        )
    )
    assert step.review == classification


@pytest.mark.parametrize(
    ("output", "code", "outcome"),
    [
        (
            "FAILED test_calc.py::test_add\nPytestCacheWarning: Operation not permitted",
            1,
            "expected_failure",
        ),
        ("Operation not permitted", 1, "sandbox_denial"),
        ("pytest missing", 127, "command_failure"),
        ("all passed", 0, "unexpected_pass"),
    ],
)
def test_scores_expected_diagnostics(output: str, code: int, outcome: str) -> None:
    step = Step(call_id="diagnose", action="pytest", launch="seatbelt")
    step.finish(
        ToolExecutionEnded(
            call_id="diagnose", name="bash", output=output, exit_code=code, is_error=code != 0
        ),
        "FAILED test_calc.py::test_add",
    )
    assert step.outcome == outcome
    assert step.cache_warning == ("PytestCacheWarning" in output)


def test_excludes_incomplete_prompts() -> None:
    step = Step(call_id="verify", action="npm test", prompt="ask", outcome="ok")
    row = Result(
        task="J01", group="baseline", mode="auto_commands", profile="permissive", steps=[step]
    )
    failed = row.model_copy(update={"errors": ["wrong contents"], "task": "J02"})
    clean = row.model_copy(
        update={"steps": [step.model_copy(update={"prompt": None})], "task": "J03"}
    )
    suite = Suite(revision="base", workload="same", environment={}, rows=[row, failed, clean])
    assert "2/3 | 0.50 | 1 | 1/3" in report(suite)
    assert "wrong contents" in report(suite)
    assert "0/1 | — | 1" in report(suite.model_copy(update={"rows": [failed]}))
    with pytest.raises(ValueError, match="different workflows"):
        compare(suite, suite.model_copy(update={"workload": "changed"}))
    with pytest.raises(ValueError, match="order"):
        compare(suite, suite.model_copy(update={"rows": [failed, row, clean]}))


@pytest.mark.parametrize(
    ("failure", "expected"),
    [
        ("FAILED test_calc.py::test_add", "command_failure"),
        ("write fixture: Operation not permitted", "sandbox_denial"),
    ],
)
def test_cache_warning_preserves_failure(failure: str, expected: str) -> None:
    step = Step(call_id="verify-0", action="pytest", launch="seatbelt")
    result = ToolExecutionEnded(
        call_id="verify-0",
        name="bash",
        exit_code=1,
        output=f"{failure}\nPytestCacheWarning: cache write: Operation not permitted",
        is_error=True,
    )
    step.finish(result, "FAILED test_calc.py::test_add")
    assert step.cache_warning
    assert step.outcome == expected
