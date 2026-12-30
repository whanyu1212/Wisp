"""Offline evidence from dependency and executable failures."""

from pathlib import Path

import anyio
import pytest

from wisp.tools.context import ToolContext
from wisp.tools.shell.diagnostics import command_exit_hint, has_setup_failure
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
    assert not has_setup_failure(command, 1, stdout, stderr)
    assert hint and advice in hint and "interpreter" not in hint
