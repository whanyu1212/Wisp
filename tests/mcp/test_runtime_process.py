"""Process-backed integration tests for MCP stdio runtime support."""

from __future__ import annotations

import json
import logging
import sys
from pathlib import Path

import anyio
import pytest
from pytest import MonkeyPatch

from tests.support.paths import FIXTURES_DIR
from wisp.mcp.config import McpServerConfig
from wisp.mcp.transport import MAX_MCP_FRAME_BYTES
from wisp.runtime.extensions import build_runtime
from wisp.tools.context import ToolContext

pytestmark = pytest.mark.process


def _fixture_server(
    tmp_path: Path,
    *,
    name: str = "fixture",
    env: dict[str, str] | None = None,
    env_from: tuple[str, ...] = (),
    fixture_args: tuple[str, ...] = (),
) -> McpServerConfig:
    fixture = FIXTURES_DIR / "mcp_stdio_server.py"
    return McpServerConfig(
        name=name,
        command=sys.executable,
        args=("-u", str(fixture), *fixture_args),
        env={
            "WISP_MCP_TEST_CLOSED_FILE": str(tmp_path / f"{name}-closed"),
            **(env or {}),
        },
        env_from=env_from,
    )


def test_official_stdio_discovery_environment_invocation_and_cleanup(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
    capfd: pytest.CaptureFixture[str],
) -> None:
    project = tmp_path / "project"
    project.mkdir()
    monkeypatch.chdir(project)
    monkeypatch.setenv("WISP_MCP_TEST_FORWARDED", "forwarded-value")
    monkeypatch.setenv("WISP_MCP_TEST_TRAP", "must-not-leak")
    server = _fixture_server(
        tmp_path,
        env={
            "WISP_MCP_TEST_LITERAL": "literal-value",
            "WISP_MCP_TEST_STDERR": "secret-stderr",
        },
        env_from=("WISP_MCP_TEST_FORWARDED",),
    )

    async def scenario() -> tuple[str, dict[str, object], tuple[str, ...]]:
        runtime = await build_runtime(mcp_servers=(server,))
        try:
            echo = runtime.tools.get("mcp__fixture__echo")
            environment = runtime.tools.get("mcp__fixture__runtime_environment")
            echo_result = await echo.run({"value": "hello"}, ToolContext(cwd=project))
            environment_result = await environment.run({}, ToolContext(cwd=project))
            return echo_result.text, json.loads(environment_result.text), runtime.tools.names()
        finally:
            await runtime.aclose()

    echo_text, environment, names = anyio.run(scenario)

    assert echo_text == "echo=hello"
    assert environment == {
        "cwd": str(Path.home().resolve()),
        "forwarded": "forwarded-value",
        "literal": "literal-value",
        "trap": None,
    }
    assert "mcp__fixture__echo" in names
    assert (tmp_path / "fixture-closed").read_text(encoding="utf-8") == "closed"
    captured = capfd.readouterr()
    assert "secret-stderr" not in captured.out
    assert "secret-stderr" not in captured.err


def test_unavailable_server_is_isolated_and_diagnostic_is_redacted(tmp_path: Path) -> None:
    secret = "credential-that-must-not-appear"
    healthy = _fixture_server(tmp_path, name="healthy")
    unavailable = McpServerConfig(
        name="broken",
        command=str(tmp_path / secret),
        env={"TOKEN": secret},
    )

    async def scenario() -> tuple[tuple[str, ...], tuple[str, ...]]:
        runtime = await build_runtime(mcp_servers=(unavailable, healthy))
        try:
            return (
                runtime.tools.names(),
                tuple(event.message for event in runtime.startup_events),
            )
        finally:
            await runtime.aclose()

    names, messages = anyio.run(scenario)

    assert "mcp__healthy__echo" in names
    assert messages == (
        "MCP server broken is unavailable: executable not found, check command and PATH",
    )
    assert secret not in "\n".join(messages)


def test_invalid_protocol_frame_is_rejected_without_logging_payload(
    tmp_path: Path,
    caplog: pytest.LogCaptureFixture,
    capfd: pytest.CaptureFixture[str],
) -> None:
    secret = "credential-from-server-stdout"
    caplog.set_level(logging.DEBUG)
    server = _fixture_server(
        tmp_path,
        env={"WISP_MCP_TEST_FRAME_SECRET": secret},
        fixture_args=("invalid-frame",),
    )

    async def scenario() -> tuple[str, ...]:
        runtime = await build_runtime(mcp_servers=(server,))
        try:
            return tuple(event.message for event in runtime.startup_events)
        finally:
            await runtime.aclose()

    messages = anyio.run(scenario)
    captured = capfd.readouterr()

    assert messages == ("MCP server fixture is unavailable: connection or initialization failed",)
    assert secret not in caplog.text
    assert secret not in captured.out
    assert secret not in captured.err
    assert secret not in "\n".join(messages)


def test_oversized_protocol_frame_is_rejected_before_sdk_parsing(tmp_path: Path) -> None:
    server = _fixture_server(
        tmp_path,
        env={"WISP_MCP_TEST_FRAME_BYTES": str(MAX_MCP_FRAME_BYTES + 65_536)},
        fixture_args=("oversized-frame",),
    )

    async def scenario() -> tuple[str, ...]:
        runtime = await build_runtime(mcp_servers=(server,))
        try:
            return tuple(event.message for event in runtime.startup_events)
        finally:
            await runtime.aclose()

    messages = anyio.run(scenario)

    assert messages == ("MCP server fixture is unavailable: connection or initialization failed",)


def test_stalled_stdio_process_closes_before_retry(tmp_path: Path) -> None:
    log = tmp_path / "attempts"
    script = """
import sys
with open(sys.argv[1], "a", encoding="utf-8") as log:
    print("started", file=log, flush=True)
    sys.stdin.read()
    print("closed", file=log)
"""
    server = McpServerConfig(
        name="slow",
        command=sys.executable,
        args=("-c", script, str(log)),
        startup_timeout_seconds=1,
    )

    async def scenario() -> None:
        with anyio.fail_after(8):
            runtime = await build_runtime(mcp_servers=(server,))
            try:
                assert tuple(event.message for event in runtime.startup_events) == (
                    "MCP server slow is unavailable: connection or initialization timed out "
                    "(retried once)",
                )
                assert log.read_text().splitlines() == ["started", "closed"] * 2
            finally:
                await runtime.aclose()

    anyio.run(scenario)
