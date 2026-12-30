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


_EDIT = "python3 - <<'PY'\nassert old in text\np.write_text(text)\nPY\n"


@pytest.mark.parametrize("operation", ["run", "start"])
@pytest.mark.parametrize(
    "check",
    [
        "cargo fmt --all && cargo test",
        "cargo fmt\ncargo test",
        "set -o pipefail; timeout 180 cargo test -q",
        "uv run --no-sync pytest",
    ],
)
def test_edit_requires_success_before_checks(operation: str, check: str) -> None:
    problem = BashTool().check_arguments({"operation": operation, "command": _EDIT + check})
    assert problem and "operation=verify" in problem
    assert "old in text" not in problem
    nested = BashTool().check_arguments(
        {"operation": operation, "command": _EDIT + check}, script=True
    )
    assert nested and "separate" in nested and "verify" not in nested
    assert "old in text" not in nested


@pytest.mark.parametrize(
    "command",
    [
        "set -e\n" + _EDIT + "cargo test",
        _EDIT + "rc=$?; test $rc -eq 0 && cargo test",
        _EDIT.replace("<<'PY'", "<<'PY' && cargo test"),
        _EDIT.replace("p.write_text(text)", "print(text)") + "cargo test",
        _EDIT + "echo status",
        _EDIT + "cargo testing",
    ],
)
def test_keep_explicit_status_handling_and_unrelated_scripts(command: str) -> None:
    assert BashTool().check_arguments({"command": command}) is None


def test_python_error_hints_require_matching_command_and_traceback() -> None:
    trace = 'Traceback (most recent call last):\n  File "<stdin>", line 1\n'
    error = trace + "AssertionError: private"
    hint = command_exit_hint(_EDIT + "cargo test", 101, "", error)
    assert hint and "edit" in hint and "private" not in hint
    assert command_exit_hint("cargo test", 101, "", error) is None
    native = (
        trace + "TypeError: module, class, method, function, traceback, frame, "
        "or code object was expected, got builtin_function_or_method"
    )
    source = "python3 -c 'import inspect; inspect.getsource(len)'"
    hint = command_exit_hint(source, 1, "", native)
    assert hint and "getdoc" in hint and "signature" in hint
    assert command_exit_hint(source, 1, "", native[len(trace) :]) is None
    assert command_exit_hint("echo inspect", 1, "", native) is None
    assert command_exit_hint(source, 0, "", native) is None


@pytest.mark.process
def test_standalone_edit_failure_reports_partial_write_risk(tmp_path: Path) -> None:
    async def run() -> None:
        shell = BashTool()
        try:
            command = _EDIT.replace("assert old in text", "assert False")
            result = await shell.run({"command": command}, ToolContext(cwd=tmp_path))
            assert result.data["exit_code"] == 1
            assert "partial writes" in result.text
            assert "AssertionError" in str(result.data["stderr"])
        finally:
            await shell.aclose()

    asyncio.run(run())
