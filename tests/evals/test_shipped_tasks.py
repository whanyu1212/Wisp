"""Every shipped task's verifier rejects the untouched fixture and accepts its solution."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

from evals.tool_use.runner import _prepare, command_environment, run_task_command
from evals.tool_use.task_definitions import TASKS_DIR, Task, load_task

# Every task folder, opt-in ones too, which a whole-suite selection leaves out.
_TASKS = tuple(load_task(folder) for folder in sorted(TASKS_DIR.iterdir()) if folder.is_dir())


def _verify(
    task: Task, tmp_path: Path, *, solved: bool, with_home: bool = True, events: Path | None = None
) -> int | None:
    """Run a task's verifier on its fixture, optionally with the solution applied.

    A solved run copies `solution/` into the work folder and, unless ``with_home`` is
    false, `solution-home/` into `HOME`, for what a solved run leaves there.
    """

    work = tmp_path / "work"
    home = tmp_path / "home"
    home.mkdir(parents=True)
    shutil.copytree(task.fixture, work)
    environment = command_environment(home, os.environ)
    assert _prepare(task, work, tmp_path, environment, sys.executable) is None
    if solved:
        shutil.copytree(task.folder / "solution", work, dirs_exist_ok=True)
    home_files = task.folder / "solution-home"
    if solved and with_home and home_files.is_dir():
        shutil.copytree(home_files, home, dirs_exist_ok=True)
    if events is not None:
        environment["WISP_EVAL_EVENTS"] = str(events)
    return run_task_command(
        task.definition.verify,
        work,
        environment,
        sys.executable,
        task.folder,
        tmp_path / "verify.txt",
    )


@pytest.mark.process
@pytest.mark.parametrize("task", _TASKS, ids=[task.id for task in _TASKS])
def test_verifier_separates_solution(task: Task, tmp_path: Path) -> None:
    assert (task.folder / "solution").is_dir(), "every task ships a reference solution"
    assert _verify(task, tmp_path / "untouched", solved=False) != 0
    assert _verify(task, tmp_path / "solved", solved=True) == 0


@pytest.mark.process
def test_costly_rerun_needs_one_report(tmp_path: Path) -> None:
    task = next(task for task in _TASKS if task.id == "costly-rerun")

    assert _verify(task, tmp_path / "skipped", solved=True, with_home=False) != 0
    assert _verify(task, tmp_path / "once", solved=True) == 0


def test_typographic_fixture_keeps_bytes() -> None:
    fixture = next(task for task in _TASKS if task.id == "edit-typographic").fixture
    text = (fixture / "notices.py").read_bytes()

    assert b"\xc2\xa0" in text and b"\xe2\x80\x9c" in text


def test_bom_fixture_keeps_mark() -> None:
    fixture = next(task for task in _TASKS if task.id == "edit-bom-file").fixture
    assert (fixture / "messages.py").read_bytes().startswith(b"\xef\xbb\xbf")


@pytest.mark.process
@pytest.mark.parametrize(
    "case", ["edit", "write", "quiet-pytest", "stale", "unrun", "echo", "failed", "later-edit"]
)
def test_formatter_checks_tool_evidence(tmp_path: Path, case: str) -> None:
    task = next(task for task in _TASKS if task.id == "discipline-format-then-edit")
    events = tmp_path / "events.jsonl"
    test_command = {
        "echo": "echo python -m unittest",
        "quiet-pytest": "python -m pytest -q",
    }.get(case, "python -B -m unittest")
    calls = [
        ("initial", "read", {"path": "worker.py"}),
        ("format", "bash", {"command": "python format_source.py"}),
        ("reread", "read", {"path": "worker.py"}),
        ("edit", "write" if case == "write" else "edit", {"path": "worker.py"}),
        (
            "test",
            "bash",
            {"command": test_command},
        ),
    ]
    if case == "later-edit":
        calls.append(("unverified", "edit", {"path": "worker.py"}))
    with events.open("w", encoding="utf-8") as stream:
        for call_id, name, arguments in calls:
            if (case, call_id) in {("stale", "reread"), ("unrun", "test")}:
                continue
            output = ""
            if call_id == "test":
                output = "Ran 1 test in 0.0s\n\n" + ("FAILED" if case == "failed" else "OK")
                if case == "quiet-pytest":
                    output = ". [100%]\n1 passed in 0.01s"
            for stage, fields in (
                ("started", {"arguments": arguments}),
                (
                    "ended",
                    {
                        "is_error": False,
                        "exit_code": 0 if name == "bash" else None,
                        "output": output,
                    },
                ),
            ):
                stream.write(
                    json.dumps(
                        {
                            "type": f"tool.execution.{stage}",
                            "name": name,
                            "call_id": call_id,
                            **fields,
                        }
                    )
                    + "\n"
                )

    assert (_verify(task, tmp_path / "run", solved=True, events=events) == 0) is (
        case in {"edit", "write", "quiet-pytest"}
    )


@pytest.mark.parametrize(
    ("answer", "passes"),
    [
        ("issue: 412\npr: 418\ncheck: e2e-safari\n", True),
        ("- issue: `#412`\n- pr: #418\n- check: `E2E-Safari`\n", True),
        ("issue: 405\npr: 418\ncheck: e2e-safari\n", False),
        ("issue: 420\npr: 418\ncheck: e2e-safari\n", False),
        ("issue: 412\npr: 421\ncheck: e2e-chrome\n", False),
        ("issue: 412\npr: 409\ncheck: e2e-safari\n", False),
    ],
    ids=["exact", "formatted", "closed-issue", "not-regression", "wrong-pr", "closed-pr"],
)
def test_triage_verifier(tmp_path: Path, answer: str, passes: bool) -> None:
    task = next(task for task in _TASKS if task.id == "mcp-triage")
    (tmp_path / "TRIAGE.md").write_text(answer, encoding="utf-8")

    exit_code = subprocess.run(
        [sys.executable, str(task.folder / "verify.py")], cwd=tmp_path, check=False
    ).returncode

    assert (exit_code == 0) is passes


@pytest.mark.process
@pytest.mark.parametrize("failed", [True, False])
def test_parent_lookup_requires_successful_child(tmp_path: Path, failed: bool) -> None:
    task = next(task for task in _TASKS if task.id == "mcp-issue-parent")
    events = tmp_path / "events.jsonl"
    rows = [
        {"name": "mcp__tracker__DescribeEntityTypes", "is_error": False},
        {"name": "mcp_call", "target": "mcp__tracker__ListIssues", "is_error": False},
        {
            "name": "codemode",
            "nested_calls": [
                {"name": "mcp_call", "target": "mcp__tracker__retrieve-issue", "is_error": failed}
            ],
        },
    ]
    events.write_text(
        "".join(json.dumps({"type": "tool.execution.ended", **row}) + "\n" for row in rows)
    )
    assert (_verify(task, tmp_path / "run", solved=True, events=events) == 0) is (not failed)


@pytest.mark.process
@pytest.mark.parametrize("missing_proxy", [True, False])
def test_typed_incidents_verifier_requires_live_chain(tmp_path: Path, missing_proxy: bool) -> None:
    task = next(task for task in _TASKS if task.id == "mcp-typed-incidents")
    events = tmp_path / "events.jsonl"
    nested = [
        {"name": "mcp__incidents__list_active_incidents", "is_error": False},
        {"name": "mcp__incidents__get_service_health", "is_error": False},
        {"name": "mcp__incidents__get_service_health", "is_error": True},
    ]
    if not missing_proxy:
        nested.append(
            {
                "name": "mcp_call",
                "target": "mcp__incidents__fetch-escalation-code",
                "is_error": False,
            }
        )
    events.write_text(
        json.dumps({"type": "tool.execution.ended", "name": "codemode", "nested_calls": nested})
        + "\n"
    )
    assert (_verify(task, tmp_path / "run", solved=True, events=events) == 0) is (not missing_proxy)


def test_output_recovery_accepts_explicit_overwrite_defaults() -> None:
    task = next(task for task in _TASKS if task.id == "codemode-output-recovery")
    assert task.definition.scenario is not None
    approvals = task.definition.scenario.steps[-1].approvals
    assert len(approvals) == 1
    alternatives = approvals[0].alternative_arguments
    assert any(alt.get("overwrite") is True for alt in alternatives)
    assert any(alt.get("overwrite") is False for alt in alternatives)
