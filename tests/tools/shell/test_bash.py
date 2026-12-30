from __future__ import annotations

import asyncio
import os
import shlex
import shutil
import sys
import time
from collections.abc import Callable
from functools import partial
from pathlib import Path

import anyio
import pytest
from pytest import MonkeyPatch

from tests.tools.support import run_tool
from wisp.tools.builtin import (
    BashTool,
    ProcessResult,
)
from wisp.tools.context import ToolContext
from wisp.tools.result import ToolError, ToolResult
from wisp.tools.shell import process as process_tools_module
from wisp.tools.shell import supervisor as process_manager_module
from wisp.tools.shell import tool as shell_tools_module
from wisp.tools.shell.diagnostics import command_exit_hint


def test_process_result_preserves_public_positional_stdout_count_slot() -> None:
    result = ProcessResult(0, "out", "err", False, False, 7)

    assert result.stdout_count == 7
    assert result.stdout_dropped_bytes == 0
    assert result.stderr_dropped_bytes == 0


@pytest.mark.parametrize(
    ("command", "hint"),
    [
        ("rg -n 'one|two' \"$HOME\"", True),
        ("grep needle file", True),
        ("grep needle file|other", False),
        ("grep needle file;false", False),
        ("rg needle && false", False),
        ("rg needle\nfalse", False),
        ("rg 'unterminated", False),
        ("rg " + "x" * 4096, False),
        ("npm ls absent", False),
    ],
)
def test_empty_search_notice_is_conservative(command: str, hint: bool) -> None:
    notice = command_exit_hint
    assert bool(notice(command, 1, "", "")) == hint
    assert not notice(command, 1, "", "permission denied")
    assert not notice(command, 1, "output", "")
    assert not notice(command, 2, "", "")
    assert not notice(command, 0, "", "")


@pytest.mark.process
@pytest.mark.parametrize(
    ("command", "code", "hint"),
    [
        ("grep missing /dev/null", 1, "no matches"),
        ("sh -c 'printf x; exit 141' | cat; exit ${PIPESTATUS[0]}", 141, "SIGPIPE"),
    ],
)
def test_command_hint_preserves_exit_and_streams(
    tmp_path: Path, command: str, code: int, hint: str
) -> None:
    result = run_tool(BashTool(), {"command": command}, ToolContext(cwd=tmp_path))
    assert result.data["exit_code"] == code
    assert result.data["stderr"] == ""
    assert result.data["stdout"] == ("x" if code == 141 else "")
    assert result.text.startswith(f"Command exited with code {code}\n")
    assert hint in result.text


def test_partial_output_with_head_is_not_proof_of_success() -> None:
    notice = command_exit_hint
    command = "uv run --no-sync wisp --help | head -24; exit ${PIPESTATUS[0]}"
    assert "broken pipe" in (notice(command, 1, "Usage: wisp", "") or "")
    assert not notice(command, 0, "Usage: wisp", "")
    assert not notice(command, 1, "Usage: wisp", "real diagnostic")
    assert not notice("grep missing file | head", 1, "", "")
    assert not notice("echo 'one | head'", 1, "example", "")


def test_bash_tool_schema_requires_operation_specific_arguments() -> None:
    schema = BashTool.input_schema

    assert schema["oneOf"] == [
        {
            "properties": {"operation": {"enum": ["run"]}},
            "required": ["command"],
        },
        {
            "properties": {"operation": {"enum": ["start"]}},
            "required": ["operation", "command"],
        },
        {
            "properties": {"operation": {"enum": ["poll"]}},
            "required": ["operation", "process_id"],
        },
        {
            "properties": {"operation": {"enum": ["cancel"]}},
            "required": ["operation", "process_id"],
        },
        {
            "properties": {"operation": {"enum": ["verify"]}},
            "required": ["operation", "steps"],
        },
    ]


@pytest.mark.process
@pytest.mark.parametrize(
    ("code", "exit_code", "stdout", "stderr", "text"),
    [
        pytest.param(
            "import sys; print('out'); print('err', file=sys.stderr); sys.exit(3)",
            3,
            "out\n",
            "err\n",
            "Command exited with code 3\nout\nerr",
            id="failure-with-both-streams",
        ),
        pytest.param(
            "print('verified')",
            0,
            "verified\n",
            "",
            "Command exited with code 0\nverified",
            id="success-with-output",
        ),
        pytest.param("pass", 0, "", "", "Command exited with code 0", id="success-silent"),
    ],
)
def test_bash_tool_reports_exit_code_and_output(
    tmp_path: Path, code: str, exit_code: int, stdout: str, stderr: str, text: str
) -> None:
    context = ToolContext(cwd=tmp_path)
    command = f"{shlex.quote(sys.executable)} -c {shlex.quote(code)}"

    result = run_tool(BashTool(), {"command": command}, context)

    assert result.data["exit_code"] == exit_code
    assert result.data["stdout"] == stdout
    assert result.data["stderr"] == stderr
    assert result.text == text


def _print_environment(*names: str) -> str:
    code = f"import os; print(*(os.environ.get(n, 'unset') for n in {names!r}))"
    return f"{shlex.quote(sys.executable)} -c {shlex.quote(code)}"


@pytest.mark.process
@pytest.mark.parametrize(
    ("tool", "operation"),
    [
        pytest.param(lambda: BashTool(None), "run", id="direct"),
        pytest.param(BashTool, "run", id="supervised"),
        pytest.param(BashTool, "start", id="managed"),
    ],
)
def test_bash_withholds_provider_keys(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
    tool: Callable[[], BashTool],
    operation: str,
) -> None:
    monkeypatch.setenv("ANTHROPIC_API_KEY", "sk-ant-test")
    monkeypatch.setenv("WISP_TEST_KEPT", "kept")
    command = _print_environment("ANTHROPIC_API_KEY", "WISP_TEST_KEPT")
    bash = tool()

    async def run() -> ToolResult:
        try:
            arguments: dict[str, object] = {"operation": operation, "command": command}
            if operation == "start":
                arguments["yield_seconds"] = 10
            return await bash.run(arguments, ToolContext(cwd=tmp_path))
        finally:
            await bash.aclose()

    result = anyio.run(run)

    assert result.data["stdout"] == "unset kept\n"


@pytest.mark.process
@pytest.mark.parametrize("operation", ["run", "start"])
@pytest.mark.parametrize("granted", [True, False], ids=["granted", "ungranted"])
def test_bash_exports_scratch_folder(
    tmp_path: Path, monkeypatch: MonkeyPatch, operation: str, granted: bool
) -> None:
    """The context's folder replaces any inherited one; without one, none is passed on."""

    monkeypatch.setenv("WISP_SCRATCH_DIR", "/inherited/from/another/session")
    scratch = tmp_path / "scratch"
    context = ToolContext(cwd=tmp_path, scratch_root=scratch if granted else None)
    bash = BashTool()

    async def run() -> ToolResult:
        try:
            command = _print_environment("WISP_SCRATCH_DIR")
            arguments: dict[str, object] = {"operation": operation, "command": command}
            if operation == "start":
                arguments["yield_seconds"] = 10
            return await bash.run(arguments, context)
        finally:
            await bash.aclose()

    result = anyio.run(run)

    assert result.data["stdout"] == (f"{scratch}\n" if granted else "unset\n")


_HEREDOC_IN_SUBSTITUTION = "body=\"$(cat <<'EOF'\nthe user's text\nEOF\n)\"\n"
_BASH_32_PARSE_ERROR = "eval: line 3: unexpected EOF while looking for matching"


@pytest.mark.process
@pytest.mark.parametrize(
    ("command", "hinted"),
    [
        pytest.param(
            f"{_HEREDOC_IN_SUBSTITUTION}echo {shlex.quote(_BASH_32_PARSE_ERROR)} >&2; exit 2",
            True,
            id="heredoc-parse-error",
        ),
        pytest.param(
            f"echo {shlex.quote(_BASH_32_PARSE_ERROR)} >&2; exit 2", False, id="no-heredoc"
        ),
        pytest.param(
            "body=\"$(cat <<'EOF'\nplain text\nEOF\n)\"\nexit 1", False, id="other-failure"
        ),
        pytest.param(
            "body=\"$(cat <<'EOF'\nplain text\nEOF\n)\"\n"
            f"echo {shlex.quote(_BASH_32_PARSE_ERROR)} >&2",
            False,
            id="succeeded",
        ),
    ],
)
def test_heredoc_parse_error_hint(tmp_path: Path, command: str, hinted: bool) -> None:
    """A heredoc inside $(...) that bash 3.2 cannot parse names the file workaround.

    The parse error is echoed so the case runs the same on every bash version.
    """

    scratch = tmp_path / "scratch"
    bare = run_tool(BashTool(), {"command": command}, ToolContext(cwd=tmp_path))
    granted = run_tool(
        BashTool(), {"command": command}, ToolContext(cwd=tmp_path, scratch_root=scratch)
    )

    assert ("gh pr create --body-file" in bare.text) is hinted
    assert "$WISP_SCRATCH_DIR" not in bare.text
    assert ("in $WISP_SCRATCH_DIR" in granted.text) is hinted


@pytest.mark.process
@pytest.mark.parametrize("operation", ["start", "poll"])
def test_bash_until_exit_waits_through_output(tmp_path: Path, operation: str) -> None:
    code = "import time\nfor i in range(5):\n    print(i, flush=True)\n    time.sleep(0.05)"
    command = f"{shlex.quote(sys.executable)} -c {shlex.quote(code)}"
    bash = BashTool()

    async def run() -> ToolResult:
        try:
            if operation == "start":
                arguments = {"operation": "start", "command": command, "yield_seconds": 10}
                return await bash.run({**arguments, "until": "exit"}, ToolContext(cwd=tmp_path))
            started = await bash.run(
                {"operation": "start", "command": command, "yield_seconds": 0},
                ToolContext(cwd=tmp_path),
            )
            arguments = {
                "operation": "poll",
                "process_id": started.data["process_id"],
                "wait_seconds": 10,
                "until": "exit",
            }
            return await bash.run(arguments, ToolContext(cwd=tmp_path))
        finally:
            await bash.aclose()

    result = anyio.run(run)

    assert result.data["process_state"] == "completed"
    assert result.data["exit_code"] == 0
    assert result.data["stdout"].endswith("3\n4\n")


@pytest.mark.process
@pytest.mark.parametrize(
    ("listening", "source", "promise"),
    [
        (True, "import time; time.sleep(30)", "You will be told when this process stops"),
        (False, "import time; time.sleep(30)", "Exit notices are not available here"),
        (True, "pass", None),
    ],
    ids=["listening", "no-listener", "already-ended"],
)
def test_notify_on_exit_promise(
    tmp_path: Path, listening: bool, source: str, promise: str | None
) -> None:
    """The start result says whether an exit notice will come, only while it runs."""

    supervisor = process_manager_module.ProcessSupervisor()
    if listening:
        supervisor.set_exit_listener(lambda _exit: None)
    bash = BashTool(supervisor)
    command = f"{shlex.quote(sys.executable)} -c {shlex.quote(source)}"

    async def run() -> ToolResult:
        try:
            arguments = {
                "operation": "start",
                "command": command,
                "notify_on_exit": True,
                "yield_seconds": 2 if source == "pass" else 0,
                "until": "exit",
            }
            return await bash.run(arguments, ToolContext(cwd=tmp_path))
        finally:
            await bash.aclose()

    result = anyio.run(run)

    notices = ("You will be told when this process stops", "Exit notices are not available here")
    if promise is None:
        assert not any(notice in result.text for notice in notices)
    else:
        assert promise in result.text


def test_bash_until_rejects_unknown(tmp_path: Path) -> None:
    with pytest.raises(ToolError, match="bash.until must be one of: output, exit"):
        run_tool(
            BashTool(),
            {"operation": "poll", "process_id": "missing", "until": "forever"},
            ToolContext(cwd=tmp_path),
        )


@pytest.mark.process
def test_bash_withholds_endpoint_key(tmp_path: Path, monkeypatch: MonkeyPatch) -> None:
    from wisp.config.runtime import WispConfig
    from wisp.openai_compatible import OpenAICompatibleSettings

    monkeypatch.setenv("ACME_API_KEY", "sk-acme-test")
    endpoint = OpenAICompatibleSettings(
        provider_name="acme", base_url="https://llm.example.com/v1", default_model="m"
    )
    config = WispConfig().model_copy(update={"openai_compatible": endpoint})

    result = run_tool(
        BashTool(),
        {"command": _print_environment("ACME_API_KEY")},
        ToolContext.from_config(config, cwd=tmp_path),
    )

    assert result.data["stdout"] == "unset\n"


@pytest.mark.process
def test_bash_tool_starts_polls_and_completes_resumable_process(tmp_path: Path) -> None:
    async def run() -> None:
        context = ToolContext(cwd=tmp_path)
        tool = BashTool()
        python = shlex.quote(sys.executable)
        code = (
            "import time; print('first', flush=True); time.sleep(0.2); print('second', flush=True)"
        )
        command = f"{python} -u -c {shlex.quote(code)}"

        try:
            start = await tool.run(
                {
                    "operation": "start",
                    "command": command,
                    "yield_seconds": 0,
                    "lifetime_seconds": 5,
                },
                context,
            )
            process_id = str(start.data["process_id"])
            chunks = [str(start.data["stdout"])]
            final: ToolResult | None = start if start.data["process_state"] == "completed" else None

            for _ in range(20):
                if final is not None:
                    break
                poll = await tool.run(
                    {
                        "operation": "poll",
                        "process_id": process_id,
                        "wait_seconds": 0.2,
                    },
                    context,
                )
                chunks.append(str(poll.data["stdout"]))
                if poll.data["process_state"] == "completed":
                    final = poll

            assert final is not None
            assert final.text.startswith(f"Process {process_id} completed with exit code 0")
            assert final.data["process_id"] == process_id
            assert final.data["process_state"] == "completed"
            assert final.data["exit_code"] == 0
            assert final.data["output_has_exit_status"] is False
            assert final.data["stdout_truncated"] is False
            assert final.data["stderr_truncated"] is False
            combined = "".join(chunks)
            assert combined.count("first\n") == 1
            assert combined.count("second\n") == 1
        finally:
            await tool.aclose()

    anyio.run(run)


def test_bash_managed_update_preserves_retained_stdout_after_label(tmp_path: Path) -> None:
    context = ToolContext(cwd=tmp_path, max_output_bytes=5, max_output_lines=1)
    update = process_manager_module.ProcessUpdate(
        process_id="p123",
        state="running",
        stdout="tail\n",
    )

    result = anyio.run(partial(shell_tools_module._managed_update_result, update, context=context))

    assert result.text == "Process p123 is still running\nstdout:\ntail\n"
    assert result.data["stdout"] == "tail\n"
    assert result.truncated is False


def test_bash_managed_update_adds_poll_time_dropped_bytes(tmp_path: Path) -> None:
    context = ToolContext(cwd=tmp_path, max_output_bytes=20, max_output_lines=100)
    update = process_manager_module.ProcessUpdate(
        process_id="p123",
        state="running",
        stdout="x" * 100,
        stdout_dropped_bytes=3,
    )

    result = anyio.run(partial(shell_tools_module._managed_update_result, update, context=context))
    stdout = str(result.data["stdout"])

    assert result.data["stdout_truncated"] is True
    retained_tail_bytes = len(stdout.removeprefix("[truncated] ").encode("utf-8"))
    assert (
        result.data["stdout_dropped_bytes"]
        == 3 + len(update.stdout.encode("utf-8")) - retained_tail_bytes
    )
    assert result.truncated is True


def test_bash_managed_update_counts_marker_only_output_as_dropped_bytes(
    tmp_path: Path,
) -> None:
    context = ToolContext(cwd=tmp_path, max_output_bytes=5, max_output_lines=0)
    update = process_manager_module.ProcessUpdate(
        process_id="p123",
        state="running",
        stdout="abcde",
    )

    result = anyio.run(partial(shell_tools_module._managed_update_result, update, context=context))

    assert result.data["stdout"] == "[trun"
    assert result.data["stdout_truncated"] is True
    assert result.data["stdout_dropped_bytes"] == len(update.stdout.encode("utf-8"))
    assert result.truncated is True


@pytest.mark.process
def test_bash_tool_cancels_resumable_process(tmp_path: Path) -> None:
    async def run() -> None:
        context = ToolContext(cwd=tmp_path)
        tool = BashTool()
        python = shlex.quote(sys.executable)
        command = f'{python} -c "import time; time.sleep(30)"'

        try:
            start = await tool.run(
                {
                    "operation": "start",
                    "command": command,
                    "yield_seconds": 0,
                    "lifetime_seconds": 30,
                },
                context,
            )
            process_id = str(start.data["process_id"])

            cancelled = await tool.run(
                {"operation": "cancel", "process_id": process_id},
                context,
            )

            # Cancelling sends SIGTERM. The shell running the command traps it so it
            # can record background jobs, so it may outlive the killed child long
            # enough to report the signal on stderr ("Terminated: 15"), depending
            # on timing. Only the header, state, and silent stdout are fixed.
            assert cancelled.text.splitlines()[0] == f"Process {process_id} cancelled"
            assert cancelled.data["stdout"] == ""
            assert cancelled.data["process_id"] == process_id
            assert cancelled.data["process_state"] == "cancelled"
            assert "exit_code" not in cancelled.data
        finally:
            await tool.aclose()

    anyio.run(run)


@pytest.mark.process
def test_poll_names_user_stop(tmp_path: Path) -> None:
    """A poll after the user stopped a process says the user stopped it."""

    async def run() -> None:
        context = ToolContext(cwd=tmp_path)
        tool = BashTool()
        python = shlex.quote(sys.executable)
        command = f'{python} -c "import time; time.sleep(30)"'

        try:
            start = await tool.run(
                {
                    "operation": "start",
                    "command": command,
                    "yield_seconds": 0,
                    "lifetime_seconds": 30,
                },
                context,
            )
            process_id = str(start.data["process_id"])
            supervisor = tool._process_supervisor  # noqa: SLF001
            assert supervisor is not None
            # The path `/kill` and the TUI's stop take.
            assert await supervisor.stop(process_id) == "cancelled"

            polled = await tool.run({"operation": "poll", "process_id": process_id}, context)

            assert polled.text.splitlines()[0] == f"Process {process_id} stopped by the user"
            assert polled.data["process_state"] == "cancelled"
        finally:
            await tool.aclose()

    anyio.run(run)


@pytest.mark.process
def test_bash_tool_cancels_started_process_when_initial_poll_is_cancelled(
    tmp_path: Path,
) -> None:
    async def run() -> None:
        context = ToolContext(cwd=tmp_path)
        tool = BashTool()
        python = shlex.quote(sys.executable)
        command = f'{python} -c "import time; time.sleep(30)"'

        try:
            start_task = asyncio.create_task(
                tool.run(
                    {
                        "operation": "start",
                        "command": command,
                        "yield_seconds": 30,
                        "lifetime_seconds": 60,
                    },
                    context,
                )
            )
            supervisor = tool._process_supervisor  # noqa: SLF001
            assert supervisor is not None
            with anyio.fail_after(5):
                while not supervisor._managed:  # noqa: SLF001
                    await asyncio.sleep(0.01)
            process_id = next(iter(supervisor._managed))  # noqa: SLF001

            start_task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await start_task

            update = await supervisor.poll(process_id)
            assert update.state == "cancelled"
        finally:
            await tool.aclose()

    anyio.run(run)


@pytest.mark.process
def test_bash_tool_shields_initial_poll_cleanup_under_anyio_cancellation(
    tmp_path: Path,
) -> None:
    async def run() -> None:
        context = ToolContext(cwd=tmp_path)
        tool = BashTool()
        python = shlex.quote(sys.executable)
        command = f'{python} -c "import time; time.sleep(30)"'

        try:
            supervisor = tool._process_supervisor  # noqa: SLF001
            assert supervisor is not None

            async def start() -> None:
                await tool.run(
                    {
                        "operation": "start",
                        "command": command,
                        "yield_seconds": 30,
                        "lifetime_seconds": 60,
                    },
                    context,
                )

            async with anyio.create_task_group() as task_group:
                task_group.start_soon(start)
                with anyio.fail_after(5):
                    while not supervisor._managed:  # noqa: SLF001
                        await anyio.sleep(0.01)
                process_id = next(iter(supervisor._managed))  # noqa: SLF001
                task_group.cancel_scope.cancel()

            update = await supervisor.poll(process_id)
            assert update.state == "cancelled"
        finally:
            await tool.aclose()

    anyio.run(run)


@pytest.mark.process
def test_bash_tool_reports_resumable_timeout_as_terminal_state(tmp_path: Path) -> None:
    async def run() -> None:
        context = ToolContext(cwd=tmp_path)
        tool = BashTool()
        python = shlex.quote(sys.executable)
        command = f'{python} -c "import time; time.sleep(5)"'

        try:
            result = await tool.run(
                {
                    "operation": "start",
                    "command": command,
                    "yield_seconds": 1,
                    "lifetime_seconds": 0.1,
                },
                context,
            )
            process_id = str(result.data["process_id"])
            for _ in range(20):
                if result.data["process_state"] == "timed_out":
                    break
                result = await tool.run(
                    {
                        "operation": "poll",
                        "process_id": process_id,
                        "wait_seconds": 0.1,
                    },
                    context,
                )

            assert result.text.startswith(f"Process {process_id} timed out")
            assert "inconclusive" in result.text
            assert "lifetime_seconds" in result.text
            assert result.data["process_state"] == "timed_out"
            assert result.data["output_has_exit_status"] is False
            assert "exit_code" not in result.data
        finally:
            await tool.aclose()

    anyio.run(run)


def test_bash_tool_requires_supervisor_for_resumable_operations(tmp_path: Path) -> None:
    context = ToolContext(cwd=tmp_path)

    with pytest.raises(ToolError, match="bash.operation=poll requires a process supervisor"):
        run_tool(BashTool(None), {"operation": "poll", "process_id": "p1"}, context)


@pytest.mark.parametrize(
    ("arguments", "message"),
    [
        ({"operation": "bogus"}, "bash.operation must be one of"),
        (
            {"operation": "start", "command": "pwd", "yield_seconds": -1},
            "bash.yield_seconds must be from 0 to 600",
        ),
        (
            {"operation": "poll", "process_id": "p1", "wait_seconds": float("inf")},
            "bash.wait_seconds must be finite",
        ),
        ({"command": "pwd", "timeout": 3_601}, "bash.timeout must be from 1 to 3600 seconds"),
        ({"command": "pwd", "timeout": 10**309}, "bash.timeout must be from 1 to 3600 seconds"),
        (
            {"operation": "start", "command": "pwd", "lifetime_seconds": 86_401},
            "bash.lifetime_seconds must be greater than zero and at most 86400",
        ),
        (
            {"operation": "poll", "process_id": "p1", "wait_seconds": 601},
            "bash.wait_seconds must be from 0 to 600",
        ),
    ],
)
def test_bash_tool_validates_resumable_arguments(
    tmp_path: Path,
    arguments: dict[str, object],
    message: str,
) -> None:
    context = ToolContext(cwd=tmp_path)

    with pytest.raises(ToolError, match=message):
        run_tool(BashTool(), arguments, context)


@pytest.mark.process
@pytest.mark.skipif(os.name != "posix", reason="POSIX shell signal assertion")
@pytest.mark.parametrize(("signal_name", "exit_code"), [("HUP", 129), ("INT", 130), ("TERM", 143)])
def test_bash_tool_preserves_posix_shell_signal_exit(
    tmp_path: Path,
    signal_name: str,
    exit_code: int,
) -> None:
    context = ToolContext(cwd=tmp_path)

    result = run_tool(
        BashTool(),
        {"command": f"kill -{signal_name} $$; echo survived"},
        context,
    )

    assert result.data["exit_code"] == exit_code
    assert result.data["stdout"] == ""


def test_bash_tool_preserves_exit_code_outside_tiny_body_budget(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    async def fake_run_shell(*args: object, **kwargs: object) -> process_tools_module.ProcessResult:
        return process_tools_module.ProcessResult(exit_code=7, stdout="", stderr="")

    monkeypatch.setattr(shell_tools_module, "_run_shell", fake_run_shell)
    context = ToolContext(cwd=tmp_path, max_output_bytes=1, max_output_lines=0)

    result = run_tool(BashTool(None), {"command": "ignored"}, context)

    assert result.text == "Command exited with code 7"
    assert result.data["output_has_exit_status"] is True
    assert result.truncated is False


@pytest.mark.process
def test_bash_tool_does_not_add_separator_for_newline_only_output(tmp_path: Path) -> None:
    context = ToolContext(cwd=tmp_path)
    python = shlex.quote(sys.executable)
    command = f'{python} -c "print()"'

    result = run_tool(BashTool(), {"command": command}, context)

    assert result.text == "Command exited with code 0"
    assert result.data["stdout"] == "\n"


@pytest.mark.process
def test_bash_tool_retruncates_combined_stdout_and_stderr(tmp_path: Path) -> None:
    context = ToolContext(cwd=tmp_path, max_output_bytes=40, max_output_lines=100)
    python = shlex.quote(sys.executable)
    code = "import sys; sys.stdout.write('o' * 100); sys.stderr.write('e' * 100)"
    command = f"{python} -c {shlex.quote(code)}"

    result = run_tool(BashTool(), {"command": command}, context)

    status_overhead = len(f"Command exited with code {result.data['exit_code']}\n".encode())
    assert len(result.text.encode("utf-8")) <= context.max_output_bytes + status_overhead
    assert result.text.startswith(f"Command exited with code {result.data['exit_code']}\n")
    assert result.truncated is True


def test_bash_tool_reserves_status_space_without_losing_diagnostic_tail(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    async def fake_run_shell(*args: object, **kwargs: object) -> process_tools_module.ProcessResult:
        return process_tools_module.ProcessResult(
            exit_code=2,
            stdout="setup output " * 8,
            stderr="traceback final diagnostic 尾",
            stdout_truncated=True,
        )

    monkeypatch.setattr(shell_tools_module, "_run_shell", fake_run_shell)
    context = ToolContext(cwd=tmp_path, max_output_bytes=80, max_output_lines=100)

    result = run_tool(BashTool(None), {"command": "ignored"}, context)

    status_overhead = len(b"Command exited with code 2\n")
    assert len(result.text.encode("utf-8")) <= context.max_output_bytes + status_overhead
    assert result.text.startswith("Command exited with code 2\n[truncated] ")
    assert result.text.endswith("traceback final diagnostic 尾")
    assert "\ufffd" not in result.text
    assert result.truncated is True


@pytest.mark.process
def test_bash_tool_bounds_output_before_buffering(tmp_path: Path) -> None:
    context = ToolContext(cwd=tmp_path, max_output_bytes=80, max_output_lines=1000)
    python = shlex.quote(sys.executable)
    code = (
        "import sys; "
        "\nfor _ in range(10000): "
        "\n    sys.stdout.write('x' * 1000 + '\\n'); sys.stdout.flush()"
    )
    command = f"{python} -u -c {shlex.quote(code)}"

    result = run_tool(BashTool(), {"command": command, "timeout": 5}, context)

    assert len(str(result.data["stdout"]).encode("utf-8")) <= context.max_output_bytes
    assert result.truncated is True


def test_bash_tool_counts_marker_only_output_as_dropped_bytes(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    async def fake_run_shell(*args: object, **kwargs: object) -> process_tools_module.ProcessResult:
        return process_tools_module.ProcessResult(exit_code=0, stdout="abcde", stderr="")

    monkeypatch.setattr(shell_tools_module, "_run_shell", fake_run_shell)
    context = ToolContext(cwd=tmp_path, max_output_bytes=5, max_output_lines=0)

    result = run_tool(BashTool(None), {"command": "ignored"}, context)

    assert result.data["stdout"] == "[trun"
    assert result.data["stdout_truncated"] is True
    assert result.data["stdout_dropped_bytes"] == 5
    assert result.truncated is True


@pytest.mark.process
def test_bash_tool_counts_source_bytes_when_utf8_clip_decodes_replacement(
    tmp_path: Path,
) -> None:
    context = ToolContext(cwd=tmp_path, max_output_bytes=1, max_output_lines=100)
    python = shlex.quote(sys.executable)
    code = "import sys; sys.stdout.buffer.write(bytes([0xc3, 0xa9]))"
    command = f"{python} -c {shlex.quote(code)}"

    result = run_tool(BashTool(), {"command": command, "timeout": 5}, context)

    assert result.data["stdout"] == "["
    assert result.data["stdout_truncated"] is True
    assert result.data["stdout_dropped_bytes"] == 2
    assert result.truncated is True


@pytest.mark.process
def test_bash_tool_counts_retruncated_replacement_source_bytes(
    tmp_path: Path,
) -> None:
    context = ToolContext(cwd=tmp_path, max_output_bytes=15, max_output_lines=100)
    python = shlex.quote(sys.executable)
    code = "import sys; sys.stdout.buffer.write(bytes([0xff] * 15))"
    command = f"{python} -c {shlex.quote(code)}"

    result = run_tool(BashTool(), {"command": command, "timeout": 5}, context)

    assert result.data["stdout"] == "[truncated] \ufffd"
    assert result.data["stdout_truncated"] is True
    assert result.data["stdout_dropped_bytes"] == 14
    assert result.truncated is True


@pytest.mark.process
def test_bash_tool_counts_managed_source_bytes_when_utf8_clip_decodes_replacement(
    tmp_path: Path,
) -> None:
    async def run() -> tuple[str, int, bool]:
        context = ToolContext(cwd=tmp_path, max_output_bytes=1, max_output_lines=100)
        tool = BashTool()
        python = shlex.quote(sys.executable)
        code = "import sys; sys.stdout.buffer.write(bytes([0xff, 0x61])); sys.stdout.flush()"
        command = f"{python} -c {shlex.quote(code)}"
        try:
            result = await tool.run(
                {
                    "operation": "start",
                    "command": command,
                    "yield_seconds": 0.2,
                    "lifetime_seconds": 5,
                },
                context,
            )
            process_id = str(result.data["process_id"])
            results = [result]
            for _ in range(20):
                if result.data["process_state"] == "completed":
                    break
                result = await tool.run(
                    {
                        "operation": "poll",
                        "process_id": process_id,
                        "wait_seconds": 0.2,
                    },
                    context,
                )
                results.append(result)
            return (
                "".join(str(item.data["stdout"]) for item in results),
                sum(int(item.data["stdout_dropped_bytes"]) for item in results),
                any(item.truncated for item in results),
            )
        finally:
            await tool.aclose()

    stdout, stdout_dropped_bytes, truncated = anyio.run(run)

    assert stdout == "a"
    assert stdout_dropped_bytes == 1
    assert truncated is True


@pytest.mark.process
def test_bash_tool_drains_output_past_capture_limit_and_allows_completion(
    tmp_path: Path,
) -> None:
    context = ToolContext(cwd=tmp_path, max_output_bytes=80, max_output_lines=100)
    python = shlex.quote(sys.executable)
    marker = tmp_path / "finished-after-truncation.txt"
    output_bytes = 10_000
    code = (
        "import pathlib, sys; "
        f"sys.stdout.write('x' * {output_bytes}); sys.stdout.flush(); "
        f"pathlib.Path({str(marker)!r}).write_text('ok')"
    )
    command = f"{python} -u -c {shlex.quote(code)}"

    result = run_tool(BashTool(), {"command": command, "timeout": 5}, context)

    assert result.data["exit_code"] == 0
    assert result.text == "Command exited with code 0\n[truncated] " + "x" * 68
    assert result.data["stdout_truncated"] is True
    assert result.data["stderr_truncated"] is False
    retained_bytes = str(result.data["stdout"]).count("x")
    assert result.data["stdout_dropped_bytes"] == output_bytes - retained_bytes
    assert result.data["stderr_dropped_bytes"] == 0
    assert result.truncated is True
    assert marker.read_text(encoding="utf-8") == "ok"


@pytest.mark.process
@pytest.mark.skipif(os.name != "posix", reason="replaces the POSIX stdin descriptor")
def test_bash_ignores_parent_stdin(tmp_path: Path) -> None:
    read_fd, write_fd = os.pipe()
    os.write(write_fd, b"frame-from-parent-stdin\n")
    os.close(write_fd)
    saved_stdin = os.dup(0)
    os.dup2(read_fd, 0)
    os.close(read_fd)
    try:
        result = run_tool(BashTool(), {"command": "cat", "timeout": 5}, ToolContext(cwd=tmp_path))
    finally:
        os.dup2(saved_stdin, 0)
        os.close(saved_stdin)

    assert result.text == "Command exited with code 0"


@pytest.mark.process
def test_stderr_survives_noisy_stdout(tmp_path: Path) -> None:
    context = ToolContext(cwd=tmp_path, max_output_bytes=200, max_output_lines=10)
    python = shlex.quote(sys.executable)
    code = "import sys; print('\\n'.join(map(str, range(5000)))); sys.exit('final failure')"
    command = f"{python} -c {shlex.quote(code)}"

    result = run_tool(BashTool(), {"command": command, "timeout": 5}, context)

    assert result.text.startswith("Command exited with code 1\n[truncated] ")
    body, notice = result.text.rsplit("\n", 1)
    assert body.endswith("4998\n4999\nfinal failure")
    assert notice.startswith("[Full output saved: stdout output_id=")
    assert result.data["stderr"] == "final failure\n"
    assert result.truncated is True


@pytest.mark.process
def test_bash_tool_does_not_kill_process_at_exact_output_limit(tmp_path: Path) -> None:
    context = ToolContext(cwd=tmp_path, max_output_bytes=100, max_output_lines=1)
    python = shlex.quote(sys.executable)
    marker = tmp_path / "finished.txt"
    code = (
        "import pathlib, time; "
        "print('done'); time.sleep(0.2); "
        f"pathlib.Path({str(marker)!r}).write_text('ok')"
    )
    command = f"{python} -c {shlex.quote(code)}"

    result = run_tool(BashTool(), {"command": command, "timeout": 5}, context)

    assert result.data["stdout"] == "done\n"
    assert result.truncated is False
    assert marker.read_text(encoding="utf-8") == "ok"


@pytest.mark.process
def test_bash_tool_reports_timeout_and_kills_child_processes(tmp_path: Path) -> None:
    context = ToolContext(cwd=tmp_path)
    python = shlex.quote(sys.executable)
    marker = tmp_path / "child-survived.txt"
    child_code = (
        f"import pathlib, time; time.sleep(1.5); pathlib.Path({str(marker)!r}).write_text('alive')"
    )
    parent_code = (
        "import subprocess, sys, time; "
        f"subprocess.Popen([sys.executable, '-c', {child_code!r}]); "
        "time.sleep(5)"
    )
    command = f"{python} -c {shlex.quote(parent_code)}"

    with pytest.raises(ToolError, match="timed out"):
        run_tool(BashTool(), {"command": command, "timeout": 1}, context)
    time.sleep(1.0)

    assert not marker.exists()


@pytest.mark.process
@pytest.mark.skipif(os.name != "posix", reason="POSIX process-group assertion")
def test_bash_completion_kills_background_child_with_redirected_output(tmp_path: Path) -> None:
    context = ToolContext(cwd=tmp_path)
    child_pid_path = tmp_path / "background.pid"
    command = f"sleep 30 >/dev/null 2>&1 & echo $! > {shlex.quote(str(child_pid_path))}"

    result = run_tool(BashTool(), {"command": command, "timeout": 5}, context)
    child_pid = int(child_pid_path.read_text())

    deadline = time.monotonic() + 3
    while time.monotonic() < deadline:
        try:
            os.kill(child_pid, 0)
        except ProcessLookupError:
            break
        time.sleep(0.01)
    else:
        pytest.fail("background child remained alive after bash completion")

    assert result.data["exit_code"] == 0


@pytest.mark.process
def test_bash_tool_reports_process_tree_cleanup_failure(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    original_terminate = process_manager_module._terminate_process_tree  # type: ignore[attr-defined]
    cleanup_attempts = 0

    async def fail_terminate(process: asyncio.subprocess.Process) -> bool:
        nonlocal cleanup_attempts
        cleanup_attempts += 1
        await original_terminate(process)
        return cleanup_attempts > 1

    monkeypatch.setattr(process_manager_module, "_terminate_process_tree", fail_terminate)

    context = ToolContext(cwd=tmp_path)
    source = "print('done')"
    command = f"{shlex.quote(sys.executable)} -c {shlex.quote(source)}"
    tool = BashTool()

    # Run and close on one event loop, as a session does: before Python 3.12, gathering a
    # finished task from a closed loop raises, so closing on a second loop would fail.
    async def run_then_close() -> None:
        with pytest.raises(ToolError, match="Failed to terminate process tree"):
            await tool.run({"command": command, "timeout": 5}, context)
        supervisor = tool._process_supervisor  # noqa: SLF001
        assert supervisor is not None
        assert len(supervisor._one_shot) == 1  # noqa: SLF001
        await tool.aclose()
        assert len(supervisor._one_shot) == 0  # noqa: SLF001

    anyio.run(run_then_close)
    assert cleanup_attempts == 2


@pytest.mark.process
@pytest.mark.skipif(os.name != "posix", reason="POSIX process-group assertion")
def test_background_pipe_holder_is_killed(tmp_path: Path) -> None:
    context = ToolContext(cwd=tmp_path)
    marker = tmp_path / "background-child-survived.txt"
    command = f"(sleep 3; echo alive > {shlex.quote(str(marker))}) & echo started"

    started = time.monotonic()
    result = run_tool(BashTool(), {"command": command, "timeout": 30}, context)
    elapsed = time.monotonic() - started
    time.sleep(max(0.0, 3.5 - elapsed))

    assert result.text == (
        "Command exited with code 0\nstarted\n"
        "[Processes the command left running were stopped when it exited. "
        "To keep a process running, use operation=start and run it in the foreground.]"
    )
    # Returning before the child's 3 s sleep ends proves the call did not wait for it.
    assert elapsed < 2.5

    assert not marker.exists()


_DAEMON = (
    "import os, pathlib, sys, time\n"
    "if os.fork():\n"
    "    os._exit(0)\n"
    "os.setsid()\n"
    "if os.fork():\n"
    "    os._exit(0)\n"
    "null = os.open(os.devnull, os.O_RDWR)\n"
    "for fd in (0, 1, 2):\n"
    "    os.dup2(null, fd)\n"
    "os.closerange(3, 4096)\n"
    "pathlib.Path(sys.argv[1]).write_text(str(os.getpid()))\n"
    "time.sleep(30)\n"
)


def _daemon_command(pid_path: Path) -> str:
    quoted_pid = shlex.quote(str(pid_path))
    return (
        f"{shlex.quote(sys.executable)} -c {shlex.quote(_DAEMON)} {quoted_pid}; "
        f"while [ ! -s {quoted_pid} ]; do sleep 0.01; done; echo started"
    )


@pytest.mark.process
@pytest.mark.skipif(os.name != "posix", reason="POSIX daemonization")
def test_stopped_daemon_gets_notice(tmp_path: Path) -> None:
    command = _daemon_command(tmp_path / "daemon.pid")

    result = run_tool(BashTool(), {"command": command, "timeout": 30}, ToolContext(cwd=tmp_path))

    assert result.text == (
        "Command exited with code 0\nstarted\n"
        "[Processes the command left running were stopped when it exited. "
        "To keep a process running, use operation=start and run it in the foreground.]"
    )


@pytest.mark.process
@pytest.mark.skipif(os.name != "posix", reason="POSIX daemonization")
def test_managed_stopped_daemon_gets_notice(tmp_path: Path) -> None:
    command = _daemon_command(tmp_path / "daemon.pid")
    tool = BashTool()

    async def run() -> ToolResult:
        try:
            result = await tool.run(
                {"operation": "start", "command": command, "yield_seconds": 0},
                ToolContext(cwd=tmp_path),
            )
            process_id = result.data["process_id"]
            with anyio.fail_after(10):
                while result.data["process_state"] == "running":
                    result = await tool.run(
                        {"operation": "poll", "process_id": process_id, "wait_seconds": 0.5},
                        ToolContext(cwd=tmp_path),
                    )
            return result
        finally:
            await tool.aclose()

    result = anyio.run(run)

    assert result.data["process_state"] == "completed"
    assert result.text.endswith(
        "[Processes the command left running were stopped when it exited. "
        "To keep a process running, use operation=start and run it in the foreground.]"
    )


@pytest.mark.process
@pytest.mark.skipif(os.name != "posix", reason="POSIX background job")
def test_redirected_job_has_no_notice(tmp_path: Path) -> None:
    command = "sleep 5 >/dev/null 2>&1 & echo started"

    result = run_tool(BashTool(), {"command": command, "timeout": 10}, ToolContext(cwd=tmp_path))

    assert result.text == "Command exited with code 0\nstarted"


def test_notice_fits_output_budget() -> None:
    notice = "[stopped]"

    output = process_tools_module._format_process_output_bounded(  # noqa: SLF001
        0, "a\nb\nc\n", "", max_bytes=25, max_lines=3, notice=notice
    )

    assert output.text == "Command exited with code 0\n[truncated] b\nc\n[stopped]"
    assert output.truncated is True


def test_notice_dropped_when_budget_tiny() -> None:
    output = process_tools_module._format_process_output_bounded(  # noqa: SLF001
        0, "", "", max_bytes=5, max_lines=3, notice="[stopped]"
    )

    assert output.text == "Command exited with code 0"


@pytest.mark.process
def test_bash_tool_cancellation_kills_child_processes(tmp_path: Path) -> None:
    if os.name != "posix":
        pytest.skip("POSIX process-group cancellation regression")
    context = ToolContext(cwd=tmp_path)
    python = shlex.quote(sys.executable)
    ready = tmp_path / "parent-ready.txt"
    marker = tmp_path / "child-survived.txt"
    child_code = (
        f"import pathlib, time; time.sleep(1.0); pathlib.Path({str(marker)!r}).write_text('alive')"
    )
    parent_code = (
        "import pathlib, subprocess, sys, time; "
        f"subprocess.Popen([sys.executable, '-c', {child_code!r}]); "
        f"pathlib.Path({str(ready)!r}).write_text('ready'); "
        "time.sleep(5)"
    )
    command = f"{python} -c {shlex.quote(parent_code)}"

    async def run_and_cancel() -> None:
        async def run_bash() -> None:
            try:
                await BashTool().run({"command": command, "timeout": 10}, context)
            except anyio.get_cancelled_exc_class():
                pass

        async with anyio.create_task_group() as task_group:
            task_group.start_soon(run_bash)
            with anyio.fail_after(2):
                while not ready.exists():
                    await anyio.sleep(0.05)
            task_group.cancel_scope.cancel()

    anyio.run(run_and_cancel)
    time.sleep(1.3)

    assert not marker.exists()


def test_direct_bash_cancellation_surfaces_cleanup_failure(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    class DummyProcess:
        pass

    process = DummyProcess()

    async def create_process(_command: str, *, cwd: Path, env: object) -> DummyProcess:
        assert cwd == tmp_path
        return process

    async def fail_cleanup(captured_process: object) -> bool:
        assert captured_process is process
        return False

    monkeypatch.setattr(process_tools_module, "_create_shell_process", create_process)
    monkeypatch.setattr(process_tools_module, "_kill_process_tree_and_wait", fail_cleanup)

    async def run_and_cancel() -> None:
        collect_started = asyncio.Event()

        async def collect_output(*_args: object, **_kwargs: object) -> tuple[bytes, bytes]:
            collect_started.set()
            await asyncio.Event().wait()
            raise AssertionError("unreachable")

        monkeypatch.setattr(process_tools_module, "_collect_limited_output", collect_output)
        task = asyncio.create_task(
            process_tools_module._run_shell(  # noqa: SLF001
                "ignored",
                cwd=tmp_path,
                timeout=10,
                max_output_bytes=100,
            )
        )
        await collect_started.wait()
        task.cancel()
        with pytest.raises(ToolError, match="Failed to terminate process tree"):
            await task

    anyio.run(run_and_cancel)


@pytest.mark.process
def test_direct_bash_cleanup_finishes_before_raw_task_cancellation(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    context = ToolContext(cwd=tmp_path)
    python = shlex.quote(sys.executable)
    cleanup_started = asyncio.Event()
    allow_cleanup = asyncio.Event()
    cleanup_finished = False
    original_terminate = process_tools_module._terminate_process_tree  # type: ignore[attr-defined]

    async def delayed_terminate(
        process: asyncio.subprocess.Process,
        *,
        force: bool = False,
    ) -> bool:
        nonlocal cleanup_finished
        cleanup_started.set()
        await allow_cleanup.wait()
        cleanup_succeeded = await original_terminate(process, force=force)
        cleanup_finished = True
        return cleanup_succeeded

    monkeypatch.setattr(process_tools_module, "_terminate_process_tree", delayed_terminate)

    async def run_and_cancel() -> None:
        script = shlex.quote("print('done')")
        task = asyncio.create_task(
            BashTool(None).run(
                {"command": f"{python} -c {script}", "timeout": 10},
                context,
            )
        )
        await cleanup_started.wait()
        task.cancel()
        await anyio.sleep(0)
        assert task.done() is False

        allow_cleanup.set()
        with pytest.raises(asyncio.CancelledError):
            await task

    anyio.run(run_and_cancel)

    assert cleanup_finished is True


def test_direct_bash_cleans_process_after_capture_failure(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    class DummyStream:
        def at_eof(self) -> bool:
            return True

    class DummyProcess:
        returncode: int | None = None
        stdout = DummyStream()
        stderr = DummyStream()
        wait_count = 0

        async def wait(self) -> None:
            self.wait_count += 1
            self.returncode = -15

    process = DummyProcess()
    cleanup_calls = 0

    async def create_process(_command: str, *, cwd: Path, env: object) -> DummyProcess:
        assert cwd == tmp_path
        return process

    async def fail_collect(*_args: object, **_kwargs: object) -> tuple[bytes, bytes]:
        raise ToolError("capture failed")

    async def terminate_process(
        captured_process: object,
        *,
        force: bool = False,
    ) -> bool:
        nonlocal cleanup_calls
        assert captured_process is process
        assert force is False
        cleanup_calls += 1
        return True

    monkeypatch.setattr(process_tools_module, "_create_shell_process", create_process)
    monkeypatch.setattr(process_tools_module, "_collect_limited_output", fail_collect)
    monkeypatch.setattr(process_tools_module, "_terminate_process_tree", terminate_process)

    async def run() -> None:
        await process_tools_module._run_shell(  # noqa: SLF001
            "ignored",
            cwd=tmp_path,
            timeout=5,
            max_output_bytes=100,
        )

    with pytest.raises(ToolError, match="capture failed"):
        anyio.run(run)
    assert cleanup_calls == 1
    assert process.wait_count == 1


@pytest.mark.process
@pytest.mark.skipif(shutil.which("bash") is None, reason="needs bash")
def test_bash_syntax_works(tmp_path: Path) -> None:
    command = "[[ a == a ]] && echo match; items=(x y); echo ${items[1]}; set -o pipefail"

    result = run_tool(BashTool(), {"command": command, "timeout": 5}, ToolContext(cwd=tmp_path))

    assert result.text == "Command exited with code 0\nmatch\ny"


@pytest.mark.parametrize(
    ("installed", "on_path", "expected"),
    [
        pytest.param(
            {"/opt/homebrew/bin/bash", "/usr/local/bin/bash", "/bin/bash"},
            "/bin/bash",
            "/opt/homebrew/bin/bash",
            id="apple-silicon-homebrew",
        ),
        pytest.param(
            {"/usr/local/bin/bash", "/bin/bash"},
            "/bin/bash",
            "/usr/local/bin/bash",
            id="intel-homebrew",
        ),
        pytest.param({"/bin/bash"}, "/opt/other/bash", "/bin/bash", id="system-bash"),
        pytest.param(set(), "/opt/other/bash", "/opt/other/bash", id="bash-on-path"),
        pytest.param(set(), None, "/bin/sh", id="no-bash"),
    ],
)
def test_command_shell_choice(
    monkeypatch: MonkeyPatch, installed: set[str], on_path: str | None, expected: str
) -> None:
    """A Homebrew bash wins over /bin/bash, which wins over PATH, then /bin/sh."""

    monkeypatch.setattr(process_tools_module.os, "access", lambda path, _mode: path in installed)
    monkeypatch.setattr(process_tools_module.shutil, "which", lambda _name: on_path)
    process_tools_module._command_shell.cache_clear()  # noqa: SLF001
    try:
        assert process_tools_module._command_shell() == expected  # noqa: SLF001
    finally:
        process_tools_module._command_shell.cache_clear()  # noqa: SLF001


@pytest.mark.process
def test_direct_bash_timeout_includes_partial_output(tmp_path: Path) -> None:
    bash = BashTool(None)
    command = (
        f"{shlex.quote(sys.executable)} -c "
        "'import time; print(\"direct-partial-line\", flush=True); time.sleep(10)'"
    )

    async def run() -> str:
        with pytest.raises(ToolError) as caught:
            await bash.run({"command": command, "timeout": 1}, ToolContext(cwd=tmp_path))
        assert caught.value.failure_code == "timeout"
        return str(caught.value)

    message = anyio.run(run)
    assert "Command timed out after 1 seconds" in message
    assert "Last output:\ndirect-partial-line" in message


@pytest.mark.parametrize(
    ("wait_seconds", "state", "stdout", "stderr", "expect_notice"),
    [
        pytest.param(0.1, "running", "", "", True, id="short-poll-100ms"),
        pytest.param(1.0, "running", "", "", True, id="short-poll-1s"),
        pytest.param(2.0, "running", "", "", True, id="short-poll-2s-boundary"),
        pytest.param(0.0, "running", "", "", False, id="zero-wait-instant-check"),
        pytest.param(30.0, "running", "", "", False, id="long-poll"),
        pytest.param(1.0, "running", "progress\n", "", False, id="short-poll-with-stdout"),
        pytest.param(1.0, "running", "", "warn\n", False, id="short-poll-with-stderr"),
        pytest.param(1.0, "completed", "", "", False, id="short-poll-completed"),
    ],
)
def test_bash_poll_short_wait_nudge(
    tmp_path: Path,
    wait_seconds: float,
    state: str,
    stdout: str,
    stderr: str,
    expect_notice: bool,
) -> None:
    """Short silent running polls nudge toward wait_seconds=30-120 with until=exit."""

    class _StubSupervisor:
        has_exit_listener = False

        async def poll(
            self,
            process_id: str,
            *,
            wait_seconds: float,
            until: str,
        ) -> process_manager_module.ProcessUpdate:
            del wait_seconds, until
            return process_manager_module.ProcessUpdate(
                process_id=process_id,
                state=state,  # type: ignore[arg-type]
                stdout=stdout,
                stderr=stderr,
                exit_code=0 if state == "completed" else None,
            )

    tool = BashTool(_StubSupervisor())  # type: ignore[arg-type]
    result = run_tool(
        tool,
        {"operation": "poll", "process_id": "p1", "wait_seconds": wait_seconds},
        ToolContext(cwd=tmp_path),
    )

    assert (shell_tools_module._SHORT_POLL_NOTICE in result.text) is expect_notice  # noqa: SLF001
