"""Managed and foreground commands share bounded exit diagnostics."""

from __future__ import annotations

import asyncio
import os
from pathlib import Path

import pytest

from wisp.tools.context import ToolContext
from wisp.tools.shell.diagnostics import command_exit_hint
from wisp.tools.shell.tool import BashTool

pytestmark = pytest.mark.process


@pytest.mark.parametrize("wait", [0, 5], ids=["poll", "start"])
@pytest.mark.parametrize(
    ("command", "code", "hint"),
    [
        ("grep needle /dev/null", 1, "no matches"),
        ("wisp_missing_command_example", 127, "PATH"),
        ("printf x | cat; exit 141", 141, "SIGPIPE"),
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
