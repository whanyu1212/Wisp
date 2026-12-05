"""CLI integration tests for ``wisp plugin`` and plugin skill discovery."""

from __future__ import annotations

import json
import os
import subprocess
from pathlib import Path

from pytest import MonkeyPatch
from typer.testing import CliRunner

from wisp.cli import app
from wisp.cli import plugins as plugins_cli_module
from wisp.cli import skills as skills_cli_module


def _git(cwd: Path, *args: str) -> str:
    env = {
        **os.environ,
        "GIT_AUTHOR_NAME": "Wisp Test",
        "GIT_AUTHOR_EMAIL": "wisp@example.com",
        "GIT_COMMITTER_NAME": "Wisp Test",
        "GIT_COMMITTER_EMAIL": "wisp@example.com",
    }
    proc = subprocess.run(
        ("git", *args),
        cwd=cwd,
        env=env,
        capture_output=True,
        text=True,
        check=True,
    )
    return proc.stdout.strip()


def _write_json(path: Path, payload: object) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(payload, indent=2), encoding="utf-8")


def _create_beautiful_rust_fixture(tmp_path: Path) -> tuple[Path, Path]:
    bare = tmp_path / "BeautifulRust.git"
    bare.mkdir()
    _git(bare, "init", "--bare", "--initial-branch=main")
    work = tmp_path / "BeautifulRust-work"
    _git(tmp_path, "clone", str(bare), str(work))
    _git(work, "checkout", "-b", "main")

    _write_json(
        work / ".claude-plugin" / "marketplace.json",
        {
            "name": "beautiful-rust",
            "metadata": {"pluginRoot": "plugins"},
            "plugins": [
                {
                    "name": "beautiful-rust",
                    "source": "./beautiful-rust",
                    "description": "Idiomatic Rust skills",
                }
            ],
        },
    )
    plugin_dir = work / "plugins" / "beautiful-rust"
    _write_json(
        plugin_dir / ".claude-plugin" / "plugin.json",
        {"name": "beautiful-rust", "version": "1.0.0"},
    )
    (plugin_dir / "skills" / "ownership").mkdir(parents=True)
    (plugin_dir / "skills" / "ownership" / "SKILL.md").write_text(
        "---\ndescription: Ownership and borrowing guidance.\n---\nPrefer borrowing.\n",
        encoding="utf-8",
    )
    (plugin_dir / "skills" / "async").mkdir(parents=True)
    (plugin_dir / "skills" / "async" / "SKILL.md").write_text(
        "---\nname: async\ndescription: Structured concurrency.\n---\nUse JoinSet.\n",
        encoding="utf-8",
    )
    _write_json(plugin_dir / "hooks" / "hooks.json", {"PreToolUse": []})
    (plugin_dir / "agents").mkdir()
    (plugin_dir / "agents" / "rust-reviewer.md").write_text("# Reviewer\n", encoding="utf-8")
    _write_json(plugin_dir / ".mcp.json", {"mcpServers": {"rust-docs": {"command": "uvx"}}})

    _git(work, "add", ".")
    _git(work, "commit", "-m", "initial marketplace")
    _git(work, "push", "origin", "main")
    return bare, work


def _env(home: Path) -> dict[str, str]:
    return {
        "HOME": str(home),
        "WISP_TRUST_FILE": str(home / "trust.json"),
        "WISP_TRUST": "0",
    }


def test_wisp_plugin_marketplace_and_plugin_cli_lifecycle(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    home = tmp_path / "home"
    home.mkdir()
    bare, work = _create_beautiful_rust_fixture(tmp_path)
    monkeypatch.setattr(plugins_cli_module, "_home_dir", lambda: home)
    monkeypatch.setattr(skills_cli_module, "_home_dir", lambda: home)

    runner = CliRunner()
    env = _env(home)

    # Marketplace add + list
    add_res = runner.invoke(app, ["plugin", "marketplace", "add", str(bare)], env=env)
    assert add_res.exit_code == 0, add_res.output
    assert "Added marketplace beautiful-rust (1 plugin(s)" in add_res.stdout

    list_mkt = runner.invoke(app, ["plugin", "marketplace", "list"], env=env)
    assert list_mkt.exit_code == 0, list_mkt.output
    assert "beautiful-rust  [local]" in list_mkt.stdout

    # Plugin install prints component counts, skipped hooks/agents, and pending MCP confirmation.
    install_res = runner.invoke(
        app, ["plugin", "install", "beautiful-rust@beautiful-rust"], env=env
    )
    assert install_res.exit_code == 0, install_res.output
    assert "Installed beautiful-rust@beautiful-rust." in install_res.stdout
    assert "skills: 2" in install_res.stdout
    assert "skipped unsupported: hooks (1), agents (1)" in install_res.stdout
    assert "pending MCP confirmation (not auto-started): rust-docs" in install_res.stdout
    assert "unsupported-hooks" in install_res.stdout
    assert "unsupported-agents" in install_res.stdout

    # `wisp skills` exposes enabled plugin skills with canonical names and aliases.
    skills_res = runner.invoke(app, ["skills"], env=env)
    assert skills_res.exit_code == 0, skills_res.output
    assert "beautiful-rust:async [user:plugin] (alias: async)" in skills_res.stdout
    assert "beautiful-rust:ownership [user:plugin] (alias: ownership)" in skills_res.stdout

    # Disable removes plugin skills from `wisp skills`, while `plugin list` shows disabled.
    disable_res = runner.invoke(app, ["plugin", "disable", "beautiful-rust"], env=env)
    assert disable_res.exit_code == 0, disable_res.output
    assert "Disabled beautiful-rust@beautiful-rust." in disable_res.stdout

    skills_after_disable = runner.invoke(app, ["skills"], env=env)
    assert skills_after_disable.exit_code == 0, skills_after_disable.output
    assert "beautiful-rust:async" not in skills_after_disable.stdout

    list_enabled_only = runner.invoke(app, ["plugin", "list", "--enabled-only"], env=env)
    assert list_enabled_only.exit_code == 0, list_enabled_only.output
    assert "No plugins installed." in list_enabled_only.stdout

    enable_res = runner.invoke(app, ["plugin", "enable", "beautiful-rust"], env=env)
    assert enable_res.exit_code == 0, enable_res.output
    assert "Enabled beautiful-rust@beautiful-rust." in enable_res.stdout

    # Push an update to the bare repo and run `wisp plugin update`.
    plugin_dir = work / "plugins" / "beautiful-rust"
    _write_json(
        plugin_dir / ".claude-plugin" / "plugin.json",
        {"name": "beautiful-rust", "version": "1.1.0"},
    )
    (plugin_dir / "skills" / "errors").mkdir(parents=True)
    (plugin_dir / "skills" / "errors" / "SKILL.md").write_text(
        "---\ndescription: Error handling.\n---\nUse thiserror.\n",
        encoding="utf-8",
    )
    _git(work, "add", ".")
    _git(work, "commit", "-m", "add errors skill")
    _git(work, "push", "origin", "main")

    update_mkt = runner.invoke(app, ["plugin", "marketplace", "update", "beautiful-rust"], env=env)
    assert update_mkt.exit_code == 0, update_mkt.output
    assert "Updated marketplace beautiful-rust" in update_mkt.stdout

    update_res = runner.invoke(app, ["plugin", "update"], env=env)
    assert update_res.exit_code == 0, update_res.output
    assert "Updated beautiful-rust@beautiful-rust." in update_res.stdout
    assert "skills: 3" in update_res.stdout

    skills_after_update = runner.invoke(app, ["skills"], env=env)
    assert "beautiful-rust:errors [user:plugin] (alias: errors)" in skills_after_update.stdout

    # Marketplace remove fails while installed plugin exists, then succeeds after uninstall.
    blocked_remove = runner.invoke(
        app, ["plugin", "marketplace", "remove", "beautiful-rust"], env=env
    )
    assert blocked_remove.exit_code == 1
    assert "Cannot remove marketplace" in blocked_remove.stderr

    uninstall_res = runner.invoke(
        app, ["plugin", "uninstall", "beautiful-rust", "--purge-data"], env=env
    )
    assert uninstall_res.exit_code == 0, uninstall_res.output
    assert (
        "Uninstalled beautiful-rust@beautiful-rust and purged persistent data."
        in uninstall_res.stdout
    )

    remove_res = runner.invoke(app, ["plugin", "marketplace", "remove", "beautiful-rust"], env=env)
    assert remove_res.exit_code == 0, remove_res.output
    assert "Removed marketplace beautiful-rust." in remove_res.stdout


def test_wisp_plugin_cli_handles_empty_and_error_cases(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    home = tmp_path / "home"
    home.mkdir()
    monkeypatch.setattr(plugins_cli_module, "_home_dir", lambda: home)
    runner = CliRunner()
    env = _env(home)

    assert (
        "No plugin marketplaces registered."
        in runner.invoke(app, ["plugin", "marketplace", "list"], env=env).stdout
    )
    assert "No plugins installed." in runner.invoke(app, ["plugin", "list"], env=env).stdout

    bad_install = runner.invoke(app, ["plugin", "install", "missing@missing"], env=env)
    assert bad_install.exit_code == 1
    assert "error:" in bad_install.stderr


def test_wisp_plugin_marketplace_list_redacts_credentials_and_sanitizes_control_chars(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    from wisp.plugins.models import MarketplaceRecord, MarketplaceSourceSpec, PluginDiagnostic
    from wisp.plugins.store import PluginStore

    home = tmp_path / "home"
    home.mkdir()
    monkeypatch.setattr(plugins_cli_module, "_home_dir", lambda: home)
    store = PluginStore(home_dir=home)
    store.update_marketplaces(
        lambda reg: reg.model_copy(
            update={
                "marketplaces": {
                    "priv": MarketplaceRecord(
                        name="priv",
                        source=MarketplaceSourceSpec(
                            kind="git",
                            raw="https://x-access-token:ghs_SECRET@example.com/org/repo.git",
                        ),
                        commit_sha="a" * 40,
                        materialized_path=str(store.marketplaces_dir / "priv" / ("a" * 40)),
                        manifest_path=".claude-plugin/marketplace.json",
                        added_at="2026-12-04T00:00:00+00:00",
                        updated_at="2026-12-04T00:00:00+00:00",
                    )
                }
            }
        )
    )

    runner = CliRunner()
    listed = runner.invoke(app, ["plugin", "marketplace", "list"], env=_env(home))
    assert listed.exit_code == 0, listed.output
    assert "https://<redacted>@example.com/org/repo.git" in listed.stdout
    assert "ghs_SECRET" not in listed.stdout

    assert plugins_cli_module._display("ok\x1b[31m\n\tnext") == "ok [31m next"
    diag = PluginDiagnostic(
        code="unsupported-hooks",
        severity="warning",
        message="bad\x1b[0mline",
    )
    assert "\x1b" not in plugins_cli_module._display(diag.message)


def test_wisp_plugin_cli_mcp_confirmation_and_secret_redaction(
    tmp_path: Path,
    monkeypatch: MonkeyPatch,
) -> None:
    from wisp.plugins.mcp import load_approved_plugin_mcp_servers

    home = tmp_path / "home"
    home.mkdir()
    bare, _work = _create_beautiful_rust_fixture(tmp_path)
    # Reconfigure `.mcp.json` with a literal secret and args in a second repo commit.
    work2 = tmp_path / "BeautifulRust-work"
    _write_json(
        work2 / "plugins" / "beautiful-rust" / ".mcp.json",
        {
            "mcpServers": {
                "rust-docs": {
                    "command": "${CLAUDE_PLUGIN_ROOT}/bin/server",
                    "args": ["--data", "${CLAUDE_PLUGIN_DATA}"],
                    "env": {"RUST_DOCS_TOKEN": "super-secret-cli-token"},
                    "env_from": ["HOME_VAR"],
                }
            }
        },
    )
    _git(work2, "add", ".")
    _git(work2, "commit", "-m", "add mcp with env")
    _git(work2, "push", "origin", "main")

    monkeypatch.setattr(plugins_cli_module, "_home_dir", lambda: home)
    runner = CliRunner()
    env = _env(home)

    assert runner.invoke(app, ["plugin", "marketplace", "add", str(bare)], env=env).exit_code == 0

    # Default install keeps MCP server pending and unapproved.
    install_res = runner.invoke(
        app, ["plugin", "install", "beautiful-rust@beautiful-rust"], env=env
    )
    assert install_res.exit_code == 0, install_res.output
    assert "pending MCP confirmation (not auto-started): rust-docs" in install_res.stdout
    assert "super-secret-cli-token" not in install_res.output
    assert load_approved_plugin_mcp_servers(home_dir=home) == ()

    # `wisp plugin mcp list` renders sanitized launch details without exposing secret values.
    list_res = runner.invoke(app, ["plugin", "mcp", "list"], env=env)
    assert list_res.exit_code == 0, list_res.output
    assert "rust-docs  (pending confirmation)" in list_res.stdout
    assert "RUST_DOCS_TOKEN (values hidden)" in list_res.stdout
    assert "forwards: HOME_VAR" in list_res.stdout
    assert "super-secret-cli-token" not in list_res.stdout

    # Non-TTY approve without --yes fails closed.
    monkeypatch.setattr(plugins_cli_module, "_interactive", lambda: False)
    non_tty = runner.invoke(
        app, ["plugin", "mcp", "approve", "beautiful-rust@beautiful-rust"], env=env
    )
    assert non_tty.exit_code == 1
    assert "confirmation needs a terminal" in non_tty.stderr
    assert load_approved_plugin_mcp_servers(home_dir=home) == ()

    # Interactive confirmation with answer "n" declines cleanly.
    monkeypatch.setattr(plugins_cli_module, "_interactive", lambda: True)
    declined = runner.invoke(
        app,
        ["plugin", "mcp", "approve", "beautiful-rust@beautiful-rust"],
        input="n\n",
        env=env,
    )
    assert declined.exit_code == 1
    assert load_approved_plugin_mcp_servers(home_dir=home) == ()

    # Interactive confirmation with answer "y" approves.
    confirmed = runner.invoke(
        app,
        ["plugin", "mcp", "approve", "beautiful-rust@beautiful-rust"],
        input="y\n",
        env=env,
    )
    assert confirmed.exit_code == 0, confirmed.output
    assert "Approved MCP server rust-docs" in confirmed.stdout
    assert "super-secret-cli-token" not in confirmed.stdout
    assert [s.name for s in load_approved_plugin_mcp_servers(home_dir=home)] == ["rust-docs"]

    # Revoke removes approval, then `--yes` approves cleanly without TTY.
    revoked = runner.invoke(
        app,
        ["plugin", "mcp", "revoke", "beautiful-rust@beautiful-rust", "rust-docs"],
        env=env,
    )
    assert revoked.exit_code == 0, revoked.output
    assert load_approved_plugin_mcp_servers(home_dir=home) == ()

    approved_yes = runner.invoke(
        app,
        ["plugin", "mcp", "approve", "beautiful-rust@beautiful-rust", "--yes"],
        env=env,
    )
    assert approved_yes.exit_code == 0, approved_yes.output
    assert [s.name for s in load_approved_plugin_mcp_servers(home_dir=home)] == ["rust-docs"]

    # `wisp plugin install --yes` auto-approves cleanly on a fresh install.
    assert (
        runner.invoke(
            app, ["plugin", "uninstall", "beautiful-rust@beautiful-rust"], env=env
        ).exit_code
        == 0
    )
    install_yes = runner.invoke(
        app,
        ["plugin", "install", "beautiful-rust@beautiful-rust", "--yes"],
        env=env,
    )
    assert install_yes.exit_code == 0, install_yes.output
    assert "approved MCP servers: rust-docs" in install_yes.stdout
    assert [s.name for s in load_approved_plugin_mcp_servers(home_dir=home)] == ["rust-docs"]
