"""Pipeline status guidance is advisory and cannot alter an approved command."""

from __future__ import annotations

import asyncio
from pathlib import Path

import pytest

from wisp.tools.context import ToolContext
from wisp.tools.shell.diagnostics import command_exit_hint
from wisp.tools.shell.tool import BashTool


@pytest.mark.process
@pytest.mark.parametrize("command", ["ls missing; printf ok", "ls missing | head -1"])
@pytest.mark.parametrize("operation", ["run", "start"])
def test_missing_path_in_successful_chain_keeps_actual_status(
    tmp_path: Path, command: str, operation: str
) -> None:
    async def run() -> None:
        shell = BashTool()
        options: dict[str, object] = {"operation": operation, "command": command}
        if operation == "start":
            options.update(until="exit", yield_seconds=5)
        try:
            result = await shell.run(options, ToolContext(cwd=tmp_path))
            assert result.data["exit_code"] == 0
            assert result.data["stdout"] == ("ok" if ";" in command else "")
            assert "missing" in str(result.data["stderr"])
            assert "earlier step" in result.text
            assert "earlier step" not in str(result.data["stderr"])
        finally:
            await shell.aclose()

    asyncio.run(run())


@pytest.mark.parametrize(
    "command",
    [
        "pytest -q | tail -20",
        "uv run --no-sync pytest | head",
        "cargo test 2>&1 | tail",
        "python -m pytest | sed -n '1,40p'",
        "npm test | tee output.log",
        "ruff check .; echo done",
    ],
)
def test_check_status_may_be_hidden(command: str) -> None:
    hint = command_exit_hint(command, 0, "passed", "")
    assert hint and "check" in hint


@pytest.mark.parametrize(
    "command",
    [
        "pytest -q",
        "set -o pipefail; pytest | tail",
        "pytest && echo done",
        "pytest | tail; exit ${PIPESTATUS[0]}",
        "pytest -k 'a | tail'",
        "pytest -k '|' tail",
        "npm test -- --testNamePattern='setup | tail call'",
        "echo 'pytest | head'",
        "rg pattern | head",
        "cat file | wc -l",
        "pytest # | tail",
    ],
)
def test_no_spurious_warning(command: str) -> None:
    assert command_exit_hint(command, 0, "", "") is None


def test_path_warning_with_quoted_pattern_and_multiple_lookups() -> None:
    command = "rg '(a|b)' missing; ls other; echo done"
    hint = command_exit_hint(
        command, 0, "done", "rg: missing: No such file or directory (os error 2)"
    )
    assert hint and "earlier step" in hint
    assert command_exit_hint(command, 0, "done", "example: No such file or directory") is None
