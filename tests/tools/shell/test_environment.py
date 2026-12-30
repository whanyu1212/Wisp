"""Offline evidence from dependency and executable failures."""

from pathlib import Path

import anyio
import pytest

from wisp.tools.context import ToolContext
from wisp.tools.shell.diagnostics import SETUP_HINTS, command_exit_hint
from wisp.tools.shell.tool import BashTool


@pytest.mark.parametrize(
    ("command", "diagnostic", "advice"),
    [
        ("crapper --changed", "ImportError: cannot import name 'download' from 'pack'", "version"),
        ("dryer src", "ImportError: cannot import name 'download' from 'pack'", "version"),
        ("pytest", "ModuleNotFoundError: No module named 'sample'", "interpreter"),
        ("node main.js", "Error: Cannot find module 'sample'", "lockfile"),
        ("npm test", "Error [ERR_MODULE_NOT_FOUND]: Cannot find package 'sample'", "lockfile"),
        (
            "npm run test:browser",
            "Error: browserType.launch: Executable doesn't exist at /private/example",
            "PLAYWRIGHT_BROWSERS_PATH",
        ),
        (
            "uv pip install --offline -e project",
            "Failed to resolve requirements from `build-system.requires`\n"
            "Because setuptools was not found in the cache and you require setuptools>=68",
            "offline",
        ),
    ],
)
def test_environment_advice_is_fixed(command: str, diagnostic: str, advice: str) -> None:
    for streams in [(diagnostic, ""), ("", diagnostic)]:
        hint = command_exit_hint(command, 1, *streams)
        assert hint and advice in hint
        assert "/private/" not in hint and "sample" not in hint
        assert command_exit_hint(command, 0, *streams) is None


@pytest.mark.parametrize("text", ["ImportError", "not found in the cache", "Executable missing"])
def test_vague_diagnostic_is_not_a_setup_failure(text: str) -> None:
    assert command_exit_hint("false", 1, "", text) is None


@pytest.mark.process
def test_setup_advice_reaches_managed_results(tmp_path: Path) -> None:
    async def run() -> None:
        tool = BashTool()
        try:
            result = await tool.run(
                {
                    "operation": "start",
                    "command": "echo 'ImportError: cannot import name x from y' >&2; exit 1",
                    "until": "exit",
                    "yield_seconds": 5,
                },
                ToolContext(cwd=tmp_path),
            )
            assert result.data["exit_code"] == 1
            assert "version" in result.text
            assert "version" not in str(result.data["stderr"])
        finally:
            await tool.aclose()

    anyio.run(run)


@pytest.mark.parametrize(
    ("command", "stderr", "advice"),
    [
        ("cat previous.log; grep absent /dev/null", "", "no matches"),
        ("cat previous.log; cat absent", "cat: absent: No such file or directory", "path"),
    ],
)
def test_final_diagnostic_outranks_previous_log(command: str, stderr: str, advice: str) -> None:
    stdout = "ModuleNotFoundError: No module named 'sample'"
    hint = command_exit_hint(command, 1, stdout, stderr)
    assert hint not in SETUP_HINTS
    assert hint and advice in hint and "interpreter" not in hint


@pytest.mark.parametrize("package", ["widget", "@scope/widget"])
def test_empty_npm_probe_is_advisory(package: str) -> None:
    from wisp.tools.shell.diagnostics import ShellOutcome, shell_outcome

    command = f"npm ls {package} --depth=0"
    output = "demo@1.2.0 /work/demo\n└── (empty)\n\n"
    hint = command_exit_hint(command, 1, output, "")
    assert hint and "top-level" in hint and hint not in SETUP_HINTS
    assert shell_outcome(hint, 1) == ShellOutcome.EMPTY
    assert command_exit_hint(command, 1, output, "", incomplete=True) is None
    for cmd, status, out, err in [
        (command, 0, output, ""),
        (command, 2, output, ""),
        (command, 1, output, "npm error code ELSPROBLEMS"),
        (command, 1, output + "npm error invalid", ""),
        (command + "; false", 1, output, ""),
        ("npm test", 1, output, ""),
        ("npm ls --global --depth=0", 1, output, ""),
    ]:
        assert command_exit_hint(cmd, status, out, err) is None


def test_missing_subprocess_executable_requires_stack_and_bare_name() -> None:
    trace = "lib/python3.12/subprocess.py:1955: in _execute_child\n"
    error = "E   FileNotFoundError: [Errno 2] No such file or directory: 'helper-tool'"
    for out, err in [(trace + error, ""), ("", trace + error)]:
        hint = command_exit_hint("pytest", 1, out, err)
        assert hint in SETUP_HINTS and hint and "shutil.which" in hint and "helper-tool" not in hint
    for text in [
        error,
        trace + error.replace("helper-tool", "folder/file"),
        trace + "FileNotFoundError",
    ]:
        assert command_exit_hint("pytest", 1, "", text) not in SETUP_HINTS


def test_browser_tail_identifies_stage_only() -> None:
    command = "set -o pipefail; timeout 360 npm run verify:browser 2>&1 | tail -18"
    rows = "    [mobile] › tests/browser/page.spec.ts:21:3 › example\n" * 2
    hint = command_exit_hint(command, 1, rows, "")
    assert hint and "Playwright" in hint and "unknown" in hint and hint not in SETUP_HINTS
    assert command_exit_hint(command, 0, rows, "") is None
    assert command_exit_hint("cat saved.log; false", 1, rows, "") is None
    direct = "Error: browserType.launch: Executable doesn't exist"
    assert command_exit_hint(command, 1, rows, direct) in SETUP_HINTS


_UV_LOCK = (
    "Because example==1 needs to be downloaded from a registry and only\n"
    "hint: Packages were unavailable because the network was disabled."
)
_UV_SYNC = (
    "  × Failed to download `example==1`\n"
    "  ╰─▶ Network connectivity is disabled, but the\n"
    "      requested data wasn't found in the cache for:\n      `private`"
)


@pytest.mark.parametrize(
    ("command", "stderr", "advice"),
    [
        ("uv lock --offline --python 3.11", _UV_LOCK, "offline"),
        (
            'UV_PROJECT_ENVIRONMENT="$WISP_SCRATCH_DIR/env" UV_PYTHON=3.11 '
            "uv sync --locked --offline && uv pip check",
            _UV_SYNC,
            "offline",
        ),
        ("pytest", "E   ImportError: dlopen(/private/module.so, 0x0002): tried: ...", "native"),
    ],
)
def test_setup_failures(command: str, stderr: str, advice: str) -> None:
    hint = command_exit_hint(command, 1, "", stderr)
    assert hint and hint in SETUP_HINTS and advice in hint
    assert "private" not in hint
    assert command_exit_hint(command, 0, "", stderr) is None


@pytest.mark.parametrize(
    ("command", "stderr"),
    [
        ("cat log", _UV_LOCK),
        ("uv lock --offline", "No solution found when resolving dependencies"),
        ("uv lock --offline", _UV_LOCK.splitlines()[-1]),
        ("uv sync --offline", "Failed to download package"),
        ("uv sync", _UV_SYNC),
        ("uv lock --offline; false", _UV_LOCK),
        ("uv lock --offline && cat old.log", _UV_LOCK),
        ("uv lock --offline", _UV_LOCK + "x" * 17000),
        ("pytest", "ImportError: dlopen"),
        ("cat saved.log; pytest", "E   ImportError: dlopen(/private/module.so, 0x0002):"),
        ("cat saved.log; false", "ImportError: dlopen(/private/module.so, 0x0002):"),
    ],
)
def test_setup_requires_evidence(command: str, stderr: str) -> None:
    assert command_exit_hint(command, 1, "", stderr) is None


def test_native_import_requires_a_matching_runner_and_error_stream() -> None:
    error = "E   ImportError: dlopen(/private/module.so, 0x0002):"
    command = '"$WISP_SCRATCH_DIR/dev/bin/python" -m pytest -q'
    assert command_exit_hint(command, 4, "", error) in SETUP_HINTS
    assert command_exit_hint(command, 4, error, "") is None
    assert command_exit_hint(command, 124, "", error) is None
