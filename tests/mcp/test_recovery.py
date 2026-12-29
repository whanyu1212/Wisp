"""Startup recovery remains read-only and confined to status inspection."""

from __future__ import annotations

from pathlib import Path

import anyio
import pytest

from wisp.mcp.config import McpServerConfig
from wisp.mcp.runtime import McpStartupDiagnostic, _candidate_directory, _startup_failure
from wisp.rpc.handlers.mcp import rpc_mcp_status_snapshot
from wisp.runtime.extensions import build_runtime


def test_missing_launcher_reports_candidate_without_running_it(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    candidate = Path.home() / ".local/bin/wisp-test-missing"
    candidate.parent.mkdir(parents=True)
    marker = tmp_path / "started"
    candidate.write_text(f'#!/bin/sh\n: > "{marker}"\n', encoding="utf-8")
    candidate.chmod(0o755)
    monkeypatch.setenv("PATH", str(tmp_path))
    server = McpServerConfig(name="fixture", command=candidate.name)

    async def scenario() -> None:
        runtime = await build_runtime(mcp_servers=(server,))
        try:
            status = rpc_mcp_status_snapshot(runtime).servers[0]
            assert status.status == "unavailable"
            assert status.error and "Matching name in ~/.local/bin" in status.error
            assert "absolute path" in status.error
            assert str(Path.home()) not in status.error
            assert all("~/.local/bin" not in e.message for e in runtime.startup_events)
        finally:
            await runtime.aclose()

    anyio.run(scenario)
    assert not marker.exists()
    assert _candidate_directory(str(candidate)) is None
    assert _candidate_directory("../wisp-test-missing") is None
    assert _candidate_directory("wisp-test-missing;true") is None


def test_recovery_uses_only_sanitized_failure_and_timeout() -> None:
    config = McpServerConfig(
        name="example", command="launcher", args=("PRIVATE",), startup_timeout_seconds=42
    )
    diagnostic = McpStartupDiagnostic("example", "discovery-timeout", retried=True)
    text = diagnostic.status_message(config)
    assert "tool discovery timed out (retried once)" in text
    assert "42s" in text and "startup_timeout_seconds" in text and "PRIVATE" not in text
    assert "raise" not in diagnostic.status_message(
        config.model_copy(update={"startup_timeout_seconds": 300})
    )
    assert _startup_failure(PermissionError("PRIVATE"), config, "connect") == "not-executable"
    assert _startup_failure(PermissionError("PRIVATE"), config, "discover") == "discovery-failed"
    assert "PRIVATE" not in McpStartupDiagnostic("example", "not-executable").status_message(config)
    assert "restart Wisp" in McpStartupDiagnostic("example", "missing-environment").status_message(
        config
    )
    assert "tools/list" in McpStartupDiagnostic("example", "invalid-tool").status_message(config)
