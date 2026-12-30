"""Managed and foreground commands share bounded exit diagnostics."""

from __future__ import annotations

import asyncio
import os
from pathlib import Path

import pytest

from wisp.tools.context import ToolContext
from wisp.tools.shell.diagnostics import ExitHint, ShellOutcome, command_exit_hint, shell_outcome
from wisp.tools.shell.tool import BashTool

pytestmark = pytest.mark.process


@pytest.mark.parametrize("wait", [0, 5], ids=["poll", "start"])
@pytest.mark.parametrize(
    ("command", "code", "hint"),
    [
        ("grep needle /dev/null", 1, "no matches"),
        ("wisp_missing_command_example", 127, "PATH"),
        ("sh -c 'printf x; exit 141' | cat; exit ${PIPESTATUS[0]}", 141, "SIGPIPE"),
        ("cat missing.txt", 1, "working directory"),
        ("if ; then", 2, "syntax"),
    ],
)
def test_same_exit_hint(tmp_path: Path, command: str, code: int, hint: str, wait: int) -> None:
    async def run() -> None:
        bash = BashTool()
        context = ToolContext(cwd=tmp_path)
        try:
            direct = await bash.run({"command": command}, context)
            result = await bash.run(
                {"operation": "start", "command": command, "yield_seconds": wait, "until": "exit"},
                context,
            )
            poll = {
                "operation": "poll",
                "process_id": result.data["process_id"],
                "until": "exit",
                "wait_seconds": 5,
            }
            if result.data["process_state"] == "running":
                assert hint not in result.text
                result = await bash.run(poll, context)
            assert result.data["exit_code"] == direct.data["exit_code"] == code
            assert hint in direct.text and hint in result.text
            assert result.text.splitlines()[-1] == direct.text.splitlines()[-1]
            assert hint not in str(result.data["stdout"])
            assert hint not in (await bash.run(poll, context)).text
        finally:
            await bash.aclose()

    asyncio.run(run())


def test_drained_search_output_prevents_empty_result_hint(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    # Synchronize the two reads with a marker, so the first poll drains stdout.
    search = tmp_path / "grep"
    search.write_text("#!/bin/sh\necho match\nwhile [ ! -f finish ]; do sleep 0.01; done\nexit 1\n")
    search.chmod(0o700)

    monkeypatch.setenv("PATH", f"{tmp_path}{os.pathsep}{os.environ['PATH']}")

    async def run() -> None:
        bash = BashTool()
        context = ToolContext(cwd=tmp_path)
        try:
            start = await bash.run(
                {
                    "operation": "start",
                    "command": "grep needle",
                    "yield_seconds": 5,
                    "lifetime_seconds": 15,
                },
                context,
            )
            assert start.data["process_state"] == "running"
            assert start.data["stdout"] == "match\n"
            (tmp_path / "finish").touch()
            end = await bash.run(
                {
                    "operation": "poll",
                    "process_id": start.data["process_id"],
                    "until": "exit",
                    "wait_seconds": 5,
                },
                context,
            )
            assert end.data["exit_code"] == 1 and not end.data["stdout"]
            assert "no matches" not in end.text
        finally:
            await bash.aclose()

    asyncio.run(run())


def test_tiny_budget_keeps_exit_status_without_optional_hint(tmp_path: Path) -> None:
    async def run() -> None:
        bash = BashTool()
        try:
            result = await bash.run(
                {
                    "operation": "start",
                    "command": "grep needle /dev/null",
                    "until": "exit",
                    "yield_seconds": 5,
                },
                ToolContext(cwd=tmp_path, max_output_bytes=5, max_output_lines=1),
            )
            assert result.text.endswith("completed with exit code 1")
            assert result.data["exit_code"] == 1 and not result.truncated
        finally:
            await bash.aclose()

    asyncio.run(run())


@pytest.mark.parametrize(
    "command",
    [
        "timeout 30 pytest",
        "timeout 1 true; timeout 2 sleep 10;",
        "gtimeout 2.5m cargo test",
        "set -o pipefail; timeout 360 uv run pytest | tail -20",
        "set -o pipefail; DIR=$HOME; timeout 120 npm ci | tail && timeout 320 npm test | tail",
    ],
)
def test_wrapper_exit_is_only_a_possible_timeout(command: str) -> None:
    hint = command_exit_hint(command, 124, "partial", "")
    assert hint and "may have timed out" in hint
    assert command_exit_hint(command, 1, "", "") is None


@pytest.mark.parametrize(
    "command",
    [
        "exit 124",
        "printf 'timeout 30 pytest'",
        "timeout 30 true; exit 124",
        "timeout 0 false",
        "timeout 2",
        "echo timeout 2 test",
        "echo ';' timeout 1 cmd",
        "echo 'x; timeout 1 cmd'",
        "timeout 1 cmd && exit 124",
        "timeout 1 true & exit 124",
        "timeout 1 cmd | exit 124",
    ],
)
def test_unrelated_status_is_not_a_timeout(command: str) -> None:
    assert command_exit_hint(command, 124, "", "") is None


@pytest.mark.parametrize(
    "command",
    [
        "printf one | head -1; grep absent /dev/null",
        "sed -n '1,4p' a; rg 'a|b' b | head; rg -n 'c|d' c",
        "printf one | head -1\ngrep absent /dev/null",
        "printf one; grep -E '(x|y)' notes; exit $?",
    ],
)
def test_final_search_after_earlier_output(command: str) -> None:
    hint = command_exit_hint(command, 1, "one", "")
    assert hint and "no matches" in hint and "SIGPIPE" not in hint


@pytest.mark.parametrize(
    ("command", "status"),
    [
        ("printf x | head; false", 1),
        ("printf x | head; exit 141", 141),
        ("printf x | head && rg absent", 1),
        ("printf x | head || false", 1),
        ("printf x | head; exit ${PIPESTATUS[1]}", 1),
        ("printf x | head", 1),
        ("set -o pipefail; printf x | head | false", 1),
        ("printf '|' head; false", 1),
        ("echo ';' grep absent", 1),
        ("false && grep absent", 1),
        ("exit 1; grep absent", 1),
        ("set -e; false; grep absent", 1),
        ("printf x; grep absent 2>/dev/null", 1),
    ],
)
def test_ambiguous_status_does_not_blame_pipeline_or_search(command: str, status: int) -> None:
    assert command_exit_hint(command, status, "x", "") is None


def test_possible_pipe_requires_evidence_of_producer_status() -> None:
    for command in ("set -o pipefail; producer | head", "producer | head; exit ${PIPESTATUS[0]}"):
        hint = command_exit_hint(command, 1, "partial", "")
        assert hint and "SIGPIPE" in hint


def test_prior_banner_cannot_establish_broken_pipe() -> None:
    command = "printf banner; grep absent /dev/null | head; exit ${PIPESTATUS[0]}"
    assert command_exit_hint(command, 1, "banner", "") is None


def test_literal_regex_backslashes_do_not_hide_search_status() -> None:
    hint = command_exit_hint(r"rg '\bneedle\b' src", 1, "", "")
    assert hint and "no matches" in hint


_FLAG_ERROR = "unknown flag: --compact\n\nUsage:  gh pr checks [<number>] [flags]\n"
_JQ_ERROR = "failed to parse jq expression (line 1, column 12)\n    {name}}"
_SPAWN_ERROR = "terminal-browser: spawn wezterm ENOENT\n"


@pytest.mark.parametrize(
    ("command", "stderr", "advice", "outcome"),
    [
        (
            'terminal-browser open "$WISP_SCRATCH_DIR/page" --split right',
            _SPAWN_ERROR,
            "PATH",
            ShellOutcome.SETUP,
        ),
        (
            "gh pr checks 42 --watch --interval 20 --compact",
            _FLAG_ERROR,
            "--help",
            None,
        ),
        ("gh pr view 42 --json name --jq '{name}'}", _JQ_ERROR, "--json", None),
        (
            "timeout 30 gh pr view 42 --json name -q '.name | select(.)}'",
            _JQ_ERROR,
            "--json",
            None,
        ),
    ],
)
def test_client_failure(
    command: str, stderr: str, advice: str, outcome: ShellOutcome | None
) -> None:
    hint = command_exit_hint(command, 1, "", stderr)
    assert isinstance(hint, ExitHint) and advice in hint
    assert shell_outcome(hint, 1) == outcome
    assert "wezterm" not in hint and "--compact" not in hint
    assert command_exit_hint(command, 0, "", stderr) is None
    assert command_exit_hint(command, 1, "", stderr, incomplete=True) is None


@pytest.mark.parametrize(
    ("command", "stderr"),
    [
        ('gh pr view "$(cat old-error >&2)" --json name --jq .name', _JQ_ERROR),
        ('gh pr checks "`cat log >&2`" --compact', _FLAG_ERROR),
        ("echo gh pr checks --compact", _FLAG_ERROR),
        ("gh pr checks --other", _FLAG_ERROR),
        ("gh pr view --compact", _FLAG_ERROR),
        ("gh pr checks --compact && false", _FLAG_ERROR),
        ("gh pr view --json name", _JQ_ERROR),
        ("gh pr view --json name --jq '.name' | cat", _JQ_ERROR),
        ("gh pr view --json name --jq '.name'", "saved log\n" + _JQ_ERROR),
        ("gh pr view --json name --jq '.name'", _JQ_ERROR.replace("line 1", "private")),
        ("terminal-browser open foo", "terminal-browser: open file ENOENT"),
        ("terminal-browser open foo", _SPAWN_ERROR + "later error"),
        ("terminal-browser open foo; false", _SPAWN_ERROR),
        ("echo foo", _SPAWN_ERROR),
    ],
)
def test_unrelated_client_output(command: str, stderr: str) -> None:
    assert command_exit_hint(command, 1, "", stderr) is None


def test_empty_search_through_print_only_sed() -> None:
    command = r"set -o pipefail; rg -n 'x\b|y' src | sed -n '1,25p'"
    assert command_exit_hint(command, 1, "", "") is ExitHint.EMPTY
    assert command_exit_hint(command, 1, "", "", incomplete=True) is None
    assert command_exit_hint(command, 1, "hit", "") is None
    assert command_exit_hint(command, 1, "", "failure") is None
    assert command_exit_hint(command, 2, "", "") is None


@pytest.mark.parametrize(
    "command",
    [
        "rg x | sed -n '1,3p'",
        "set -o pipefail; strings f | grep x | sed -n '1,3p'",
        "set -o pipefail; rg x | sed -n 'q1'",
        "set -o pipefail; rg x | sed -n '1,3p' other",
        "set -o pipefail; rg x | sed -n '1,3p'; false",
        "set -o pipefail; rg x | sed -n '1,3p' && false",
        """set -o pipefail; rg "$(false)" | sed -n '1,3p'""",
    ],
)
def test_ambiguous_search_pipeline(command: str) -> None:
    assert command_exit_hint(command, 1, "", "") is None
