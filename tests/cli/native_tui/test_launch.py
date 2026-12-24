"""Native TUI RPC handoff and CLI trust contracts."""

from __future__ import annotations

import json
import os
import subprocess
import sys
from pathlib import Path

import anyio
import pytest
from pytest import MonkeyPatch
from typer.testing import CliRunner

import wisp.cli.application as cli_module
import wisp.cli.native_tui.launch as native_tui_launch
from wisp.cli import app
from wisp.cli.native_tui.launch import TuiOptions, _preflight_tui_options, _rpc_command
from wisp.config.runtime import WispConfig
from wisp.messages import Message
from wisp.openai_compatible import OpenAICompatibleSettings
from wisp.providers.names import BUILTIN_PROVIDER_NAMES
from wisp.runtime.extensions import build_runtime
from wisp.runtime.registry import UnknownProviderError, UnknownToolError
from wisp.sessions.jsonl import JsonlSessionStore
from wisp.trust.flow import TrustDecision


def test_tui_rpc_command_forwards_tool_and_session_flags(tmp_path: Path) -> None:
    command = _rpc_command(
        TuiOptions(
            config=WispConfig(provider="fake", model="model-x", session_dir=tmp_path),
            allow_read_tools=True,
            allowed_tools=("bash",),
            resume="session-123",
            approve_unsafe_tools=True,
            max_tool_iterations=3,
        )
    )

    assert command[:4] == (command[0], "-m", "wisp", "--mode")
    assert "rpc" in command
    assert ("--resume", "session-123") == (
        command[command.index("--resume")],
        command[command.index("--resume") + 1],
    )
    assert "--allow-read-tools" in command
    assert ("--allow-tool", "bash") == (
        command[command.index("--allow-tool")],
        command[command.index("--allow-tool") + 1],
    )
    assert "--yes" in command
    assert ("--max-tool-iterations", "3") == (
        command[command.index("--max-tool-iterations")],
        command[command.index("--max-tool-iterations") + 1],
    )


def test_tui_rpc_command_omits_trust_gated_config_flags(tmp_path: Path) -> None:
    # Provider/model/session-dir/auth-file are trust-gated: the parent must NOT launder
    # its untrusted-startup resolution into subprocess CLI flags (which would outrank a
    # trusted project's settings.json). With no explicit user override, they are absent.
    command = _rpc_command(
        TuiOptions(
            config=WispConfig(
                provider="fake",
                model="model-x",
                session_dir=tmp_path,
                auth_path=tmp_path / "auth.json",
            ),
        )
    )

    assert "--provider" not in command
    assert "--model" not in command
    assert "--session-dir" not in command
    assert "--auth-file" not in command


def test_tui_rpc_command_forwards_explicit_user_overrides(tmp_path: Path) -> None:
    # An explicit provider/model/session-dir/auth-file the user passed on the command IS
    # forwarded: each is a legitimate highest-precedence override the subprocess cannot
    # otherwise know about.
    user_sessions = tmp_path / "user-sessions"
    user_auth = tmp_path / "user-auth.json"
    command = _rpc_command(
        TuiOptions(
            config=WispConfig(provider="fake", session_dir=tmp_path),
            user_provider="fake",
            user_model="model-x",
            user_session_dir=user_sessions,
            user_auth_file=user_auth,
        )
    )

    assert ("--provider", "fake") == (
        command[command.index("--provider")],
        command[command.index("--provider") + 1],
    )
    assert ("--model", "model-x") == (
        command[command.index("--model")],
        command[command.index("--model") + 1],
    )
    assert ("--session-dir", str(user_sessions)) == (
        command[command.index("--session-dir")],
        command[command.index("--session-dir") + 1],
    )
    assert ("--auth-file", str(user_auth)) == (
        command[command.index("--auth-file")],
        command[command.index("--auth-file") + 1],
    )


def test_tui_rpc_command_includes_continue_latest(tmp_path: Path) -> None:
    command = _rpc_command(
        TuiOptions(
            config=WispConfig(provider="fake", session_dir=tmp_path),
            continue_latest=True,
        )
    )

    assert "--continue" in command


def test_tui_rpc_command_passes_all_tools_to_the_subprocess(tmp_path: Path) -> None:
    # The TUI defaults to the full tool registry; the flag must reach the RPC
    # child so the spawned agent actually has tools (unsafe calls still prompt).
    command = _rpc_command(
        TuiOptions(
            config=WispConfig(provider="fake", session_dir=tmp_path),
            all_tools=True,
        )
    )

    assert "--all-tools" in command
    # all_tools is availability, not auto-approval — unsafe calls still prompt.
    assert "--yes" not in command


def test_tui_rpc_command_omits_all_tools_when_disabled(tmp_path: Path) -> None:
    command = _rpc_command(
        TuiOptions(
            config=WispConfig(provider="fake", session_dir=tmp_path),
            all_tools=False,
        )
    )

    assert "--all-tools" not in command


def test_tui_rpc_env_carries_preflight_trust_without_mutating_parent(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    monkeypatch.setenv("WISP_TRUST", "1")
    options = TuiOptions(
        config=WispConfig(provider="fake", session_dir=tmp_path),
        project_trusted=False,
    )

    child_env = native_tui_launch._rpc_env(options)

    assert child_env["WISP_TRUST"] == "0"
    assert os.environ["WISP_TRUST"] == "1"


def test_tui_rpc_env_forwards_explicit_config_effort(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    # Regression test (Codex review on #125): an embedder constructing
    # TuiOptions(config=WispConfig(effort=...)) directly -- bypassing
    # WISP_EFFORT/the settings file entirely -- must still reach the RPC
    # subprocess, or the frontend could display a tier the backend never
    # applies to any prompt. Unlike
    # provider/model/session_dir/auth_file, forwarding the resolved value
    # here carries no precedence-inversion risk: effort is never trust-gated,
    # so it resolves identically in both processes regardless of trust.
    monkeypatch.delenv("WISP_EFFORT", raising=False)
    options = TuiOptions(
        config=WispConfig(provider="fake", session_dir=tmp_path, effort="high"),
    )

    child_env = native_tui_launch._rpc_env(options)

    assert child_env["WISP_EFFORT"] == "high"
    assert "WISP_EFFORT" not in os.environ


def test_tui_rpc_env_forwards_codex_read_timeout(tmp_path: Path) -> None:
    options = TuiOptions(
        config=WispConfig(provider="fake", session_dir=tmp_path, codex_read_timeout_seconds=600),
    )
    child_env = native_tui_launch._rpc_env(options)
    assert child_env["WISP_CODEX_READ_TIMEOUT_SECONDS"] == "600.0"
    assert "WISP_CODEX_READ_TIMEOUT_SECONDS" not in os.environ


def test_tui_rpc_env_forwards_embedded_openai_compatible_config(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    monkeypatch.delenv("WISP_OPENAI_COMPATIBLE_CONFIG", raising=False)
    options = TuiOptions(
        config=WispConfig(
            provider="openai-compatible",
            session_dir=tmp_path,
            openai_compatible={
                "base_url": "https://openrouter.ai/api/v1",
                "default_model": "anthropic/claude-sonnet-4",
            },
        )
    )

    child_env = native_tui_launch._rpc_env(options)

    assert json.loads(child_env["WISP_OPENAI_COMPATIBLE_CONFIG"]) == {
        "base_url": "https://openrouter.ai/api/v1",
        "ca_bundle": None,
        "default_model": "anthropic/claude-sonnet-4",
        "provider_name": "openai-compatible",
        "requires_api_key": True,
    }
    assert "WISP_OPENAI_COMPATIBLE_CONFIG" not in os.environ


def test_tui_rpc_env_omits_effort_when_config_effort_is_unset(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    monkeypatch.delenv("WISP_EFFORT", raising=False)
    options = TuiOptions(config=WispConfig(provider="fake", session_dir=tmp_path))

    child_env = native_tui_launch._rpc_env(options)

    assert "WISP_EFFORT" not in child_env


@pytest.mark.parametrize("enabled", [True, False])
def test_tui_rpc_env_forwards_context_policy(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
    enabled: bool,
) -> None:
    monkeypatch.delenv("WISP_AUTO_COMPACTION", raising=False)
    monkeypatch.delenv("WISP_CONTEXT_RESERVE_TOKENS", raising=False)
    monkeypatch.delenv("WISP_WEB_SEARCH", raising=False)
    options = TuiOptions(
        config=WispConfig(
            provider="fake",
            session_dir=tmp_path,
            auto_compaction_enabled=enabled,
            context_reserve_tokens=4096,
            web_search=enabled,
        )
    )

    child_env = native_tui_launch._rpc_env(options)

    assert child_env["WISP_AUTO_COMPACTION"] == ("1" if enabled else "0")
    assert child_env["WISP_CONTEXT_RESERVE_TOKENS"] == "4096"
    assert child_env["WISP_WEB_SEARCH"] == ("1" if enabled else "0")


@pytest.mark.parametrize("arguments", [["--mode", "tui"], ["tui"]])
@pytest.mark.parametrize("trusted", [False, True])
def test_cli_resolves_trust_before_native_launch(
    arguments: list[str], trusted: bool, tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    order: list[str] = []

    def resolve(project_path: Path) -> TrustDecision:
        order.append("trust")
        return TrustDecision(project_path=project_path, trusted=trusted)

    def launch(**kwargs: object) -> None:
        order.append("launch")
        assert kwargs["project_trusted"] is trusted
        assert isinstance(kwargs["config"], WispConfig)
        assert kwargs["config"].provider == "fake"

    monkeypatch.chdir(tmp_path)
    monkeypatch.setattr(cli_module, "_resolve_cli_trust", resolve)
    monkeypatch.setattr(cli_module, "_run_tui_from_cli_options", launch)

    result = CliRunner().invoke(app, arguments, env={"WISP_PROVIDER": "fake", "WISP_MODEL": ""})

    assert result.exit_code == 0, result.output
    assert order == ["trust", "launch"]


def test_native_tui_loads_trusted_project_settings_from_subdirectory(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    from wisp.trust.records import record_trust

    captured: list[dict[str, object]] = []
    project = tmp_path / "project"
    nested = project / "src"
    nested.mkdir(parents=True)
    (project / "pyproject.toml").write_text("[project]\nname = 'example'\n", encoding="utf-8")
    (project / ".wisp").mkdir()
    (project / ".wisp" / "settings.json").write_text('{"model": "project-model"}', encoding="utf-8")
    trust_file = tmp_path / "trust.json"
    monkeypatch.setenv("WISP_TRUST_FILE", str(trust_file))
    record_trust(project, True, trust_path=trust_file)
    monkeypatch.chdir(nested)
    monkeypatch.setattr(
        cli_module, "_run_tui_from_cli_options", lambda **kwargs: captured.append(kwargs)
    )

    result = CliRunner().invoke(app, ["tui"], env={"WISP_PROVIDER": "fake", "WISP_MODEL": ""})

    assert result.exit_code == 0, result.output
    assert len(captured) == 1
    config = captured[0]["config"]
    assert isinstance(config, WispConfig)
    assert config.model == "project-model"
    assert captured[0]["project_trusted"] is True


def test_native_tui_command_forwards_explicit_auth_and_session_overrides(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    captured: list[dict[str, object]] = []
    monkeypatch.setattr(
        cli_module, "_run_tui_from_cli_options", lambda **kwargs: captured.append(kwargs)
    )
    auth_file = tmp_path / "auth.json"
    sessions = tmp_path / "sessions"

    result = CliRunner().invoke(
        app,
        ["tui", "--auth-file", str(auth_file), "--session-dir", str(sessions)],
        env={"WISP_PROVIDER": "fake", "WISP_MODEL": "", "WISP_TRUST": "1"},
    )

    assert result.exit_code == 0, result.output
    assert len(captured) == 1
    assert captured[0]["user_auth_file"] == auth_file
    assert captured[0]["user_session_dir"] == sessions
    assert captured[0]["all_tools"] is True


def test_compatibility_tui_mode_forwards_explicit_provider_model_and_session(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    captured: list[dict[str, object]] = []
    monkeypatch.setattr(
        cli_module, "_run_tui_from_cli_options", lambda **kwargs: captured.append(kwargs)
    )

    result = CliRunner().invoke(
        app,
        [
            "--mode",
            "tui",
            "--provider",
            "fake",
            "--model",
            "model-x",
            "--session-dir",
            str(tmp_path),
        ],
        env={"WISP_MODEL": "", "WISP_TRUST": "1"},
    )

    assert result.exit_code == 0, result.output
    assert len(captured) == 1
    assert captured[0]["user_provider"] == "fake"
    assert captured[0]["user_model"] == "model-x"
    assert captured[0]["user_session_dir"] == tmp_path
    assert captured[0]["all_tools"] is True


@pytest.mark.parametrize(
    "arguments", [["tui", "--no-all-tools"], ["--mode", "tui", "--no-all-tools"]]
)
def test_explicit_no_all_tools_overrides_native_tui_default(
    arguments: list[str], monkeypatch: MonkeyPatch
) -> None:
    captured: list[dict[str, object]] = []
    monkeypatch.setattr(
        cli_module, "_run_tui_from_cli_options", lambda **kwargs: captured.append(kwargs)
    )

    result = CliRunner().invoke(
        app, arguments, env={"WISP_PROVIDER": "fake", "WISP_MODEL": "", "WISP_TRUST": "1"}
    )

    assert result.exit_code == 0, result.output
    assert captured[0]["all_tools"] is False


@pytest.mark.parametrize("arguments", [["--mode", "tui"], ["tui"]])
def test_cli_forwards_auto_command_read_dir(
    arguments: list[str], tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    from wisp.cli.native_tui import rust_launcher

    directory = tmp_path / "external fixtures"
    captured: list[TuiOptions] = []
    monkeypatch.setattr(
        rust_launcher, "run_rust_tui", lambda options: captured.append(options) or 0
    )

    result = CliRunner().invoke(
        app,
        [*arguments, "--auto-command-read-dir", str(directory)],
        env={"WISP_PROVIDER": "fake", "WISP_MODEL": "", "WISP_TRUST": "1"},
    )

    assert result.exit_code == 0, result.output
    assert len(captured) == 1
    command = _rpc_command(captured[0])
    flag = command.index("--auto-command-read-dir")
    assert command[flag + 1] == str(directory)


@pytest.mark.parametrize("arguments", [["--mode", "tui"], ["tui"]])
def test_cli_rejects_multiple_read_dirs(arguments: list[str]) -> None:
    result = CliRunner().invoke(
        app, [*arguments, "--auto-command-read-dir", "first", "--auto-command-read-dir", "second"]
    )

    assert result.exit_code == 1, result.output
    assert "--auto-command-read-dir can only be used once" in result.output


def test_cli_rejects_misplaced_read_dir() -> None:
    result = CliRunner().invoke(app, ["--auto-command-read-dir", "fixtures", "tui"])

    assert result.exit_code == 2, result.output
    assert "pass this option after 'wisp tui'" in result.output


def test_builtin_provider_names_matches_build_runtime() -> None:
    async def scenario() -> frozenset[str]:
        runtime = await build_runtime()
        try:
            return frozenset(runtime.providers.names())
        finally:
            await runtime.aclose()

    assert anyio.run(scenario) == BUILTIN_PROVIDER_NAMES


def test_preflight_tui_options_validation_and_resume(
    tmp_path: Path, monkeypatch: MonkeyPatch
) -> None:
    async def fail_build_runtime(**_kwargs: object) -> object:
        raise AssertionError("fast path must not call build_runtime()")

    async def scenario() -> None:
        store = JsonlSessionStore(tmp_path)
        created = store.create()
        await created.append_message(Message(role="user", content="hi"))

        with monkeypatch.context() as patch:
            patch.setattr(native_tui_launch, "build_runtime", fail_build_runtime)
            assert (
                await _preflight_tui_options(
                    TuiOptions(config=WispConfig(provider="fake", session_dir=tmp_path)),
                )
                is None
            )

            custom_cfg = WispConfig(
                provider="custom-oai",
                session_dir=tmp_path,
                openai_compatible=OpenAICompatibleSettings(
                    provider_name="custom-oai",
                    base_url="http://127.0.0.1:8080/v1",
                    default_model="local-model",
                ),
            )
            assert await _preflight_tui_options(TuiOptions(config=custom_cfg)) is None

            resumed = await _preflight_tui_options(
                TuiOptions(
                    config=WispConfig(provider="fake", session_dir=tmp_path),
                    resume=created.session_id,
                ),
            )
            assert resumed == created.path

            continued = await _preflight_tui_options(
                TuiOptions(
                    config=WispConfig(provider="fake", session_dir=tmp_path),
                    continue_latest=True,
                ),
            )
            assert continued == created.path

        with pytest.raises(UnknownProviderError):
            await _preflight_tui_options(
                TuiOptions(
                    config=WispConfig(provider="nonexistent-provider", session_dir=tmp_path)
                ),
            )

        with pytest.raises(UnknownToolError):
            await _preflight_tui_options(
                TuiOptions(
                    config=WispConfig(provider="fake", session_dir=tmp_path),
                    allowed_tools=("nonexistent_tool",),
                ),
            )

    anyio.run(scenario)


def test_preflight_tui_options_accepts_approved_plugin_mcp_tools(tmp_path: Path) -> None:
    from wisp.plugins.manager import PluginManager
    from wisp.plugins.mcp import discover_installed_plugin_mcp_servers

    home = Path.home()

    work = tmp_path / "market-work"
    plugin_dir = work / "plugins" / "demo"
    plugin_dir.mkdir(parents=True)
    (plugin_dir / ".claude-plugin").mkdir()
    (plugin_dir / ".claude-plugin" / "plugin.json").write_text(
        json.dumps({"name": "demo"}), encoding="utf-8"
    )
    (plugin_dir / ".mcp.json").write_text(
        json.dumps(
            {
                "mcpServers": {
                    "plugin-approved": {"url": "https://approved.example/mcp"},
                    "plugin-pending": {"url": "https://pending.example/mcp"},
                }
            }
        ),
        encoding="utf-8",
    )
    (work / ".claude-plugin").mkdir()
    (work / ".claude-plugin" / "marketplace.json").write_text(
        json.dumps(
            {
                "name": "demo-market",
                "owner": {"name": "tester"},
                "plugins": [{"name": "demo", "source": "./plugins/demo"}],
            }
        ),
        encoding="utf-8",
    )
    bare = tmp_path / "market.git"
    env = {
        **os.environ,
        "GIT_AUTHOR_NAME": "Wisp Test",
        "GIT_AUTHOR_EMAIL": "wisp@example.com",
        "GIT_COMMITTER_NAME": "Wisp Test",
        "GIT_COMMITTER_EMAIL": "wisp@example.com",
    }
    subprocess.run(
        ["git", "init", "--bare", "--initial-branch=main", str(bare)],
        env=env,
        check=True,
        capture_output=True,
    )
    subprocess.run(
        ["git", "init", "-b", "main"], cwd=work, env=env, check=True, capture_output=True
    )
    subprocess.run(
        ["git", "remote", "add", "origin", str(bare)],
        cwd=work,
        env=env,
        check=True,
        capture_output=True,
    )
    subprocess.run(["git", "add", "."], cwd=work, env=env, check=True, capture_output=True)
    subprocess.run(
        ["git", "commit", "-m", "init"], cwd=work, env=env, check=True, capture_output=True
    )
    subprocess.run(
        ["git", "push", "origin", "main"], cwd=work, env=env, check=True, capture_output=True
    )

    manager = PluginManager(home_dir=home)
    manager.add_marketplace(bare.as_uri(), name="demo-market")
    record = manager.install_plugin("demo@demo-market")
    specs, _ = discover_installed_plugin_mcp_servers(record)
    approved_spec = next(spec for spec in specs if spec.server_name == "plugin-approved")
    manager.approve_plugin_mcp_server(
        "demo@demo-market",
        "plugin-approved",
        expected=approved_spec.launch,
    )

    async def scenario() -> None:
        cfg = WispConfig(provider="fake", session_dir=tmp_path / "sessions")
        assert (
            await _preflight_tui_options(
                TuiOptions(config=cfg, allowed_tools=("mcp__plugin-approved__echo",)),
            )
            is None
        )
        with pytest.raises(UnknownToolError):
            await _preflight_tui_options(
                TuiOptions(config=cfg, allowed_tools=("mcp__plugin-pending__echo",)),
            )

    anyio.run(scenario)


def test_launcher_and_rpc_handshake_defer_heavy_imports() -> None:
    launcher_check = (
        "import sys, wisp.cli.application, wisp.cli.native_tui.rust_launcher; "
        "forbidden = ('wisp.coding.session', 'wisp.rpc.host', 'wisp.rpc.commands', "
        "'wisp.events', 'wisp.tools.builtin', 'wisp.sessions.jsonl'); "
        "loaded = [m for m in forbidden if m in sys.modules]; "
        "assert not loaded, loaded"
    )
    subprocess.run([sys.executable, "-c", launcher_check], check=True)

    rpc_handshake_check = (
        "import io, runpy, sys; "
        "sys.stdin = io.StringIO(''); "
        "sys.argv = ['wisp', '--mode', 'rpc']; "
        "runpy.run_module('wisp', run_name='__main__'); "
        "forbidden = ('wisp.rpc.host', 'wisp.rpc.commands', 'wisp.coding.session', "
        "'wisp.tools.builtin', 'wisp.sessions.jsonl', 'wisp.events'); "
        "loaded = [m for m in forbidden if m in sys.modules]; "
        "assert not loaded, loaded"
    )
    subprocess.run([sys.executable, "-c", rpc_handshake_check], check=True)


def test_launcher_preflight_and_backend_import_boundaries(tmp_path: Path) -> None:
    session = JsonlSessionStore(tmp_path).create()
    anyio.run(session.append_message, Message(role="user", content="saved"))

    # Import in launch order in a fresh interpreter, before pytest has loaded
    # the event catalog, provider clients, and tool implementations.
    check = """
import sys
from pathlib import Path

import anyio
from wisp.cli.native_tui.launch import TuiOptions, _preflight_tui_options
from wisp.coding.prompt.project_root import resolve_project_context_root
from wisp.config.runtime import WispConfig

path = Path(sys.argv[1])
resolve_project_context_root(path.parent)
config = WispConfig(provider="fake", session_dir=path.parent)
assert anyio.run(_preflight_tui_options, TuiOptions(config=config)) is None
assert "wisp.events" not in sys.modules

resume = TuiOptions(config=config, continue_latest=True)
assert anyio.run(_preflight_tui_options, resume) == path
forbidden = {"wisp.events.rpc", "wisp.skills.discovery", "wisp.plugins.manager",
             "wisp.runtime.registry", "wisp.coding.prompt.builder"}
assert not forbidden.intersection(sys.modules), forbidden.intersection(sys.modules)

from wisp.rpc.host import RpcHost
forbidden = {"httpx", "jsonschema", "pathspec", "regex",
             "wisp.auth.openai_codex", "wisp.update_check"}
assert not forbidden.intersection(sys.modules), forbidden.intersection(sys.modules)
"""
    subprocess.run([sys.executable, "-c", check, str(session.path)], check=True, timeout=30)
