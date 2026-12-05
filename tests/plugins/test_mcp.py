"""Tests for plugin-bundled MCP server parsing, approval gating, and lifecycle revocation."""

from __future__ import annotations

import json
import os
import subprocess
from pathlib import Path

import pytest

from wisp.config.mcp_servers import add_user_mcp_servers
from wisp.mcp.config import MAX_MCP_SERVERS, McpServerConfig
from wisp.plugins.manager import PluginManager
from wisp.plugins.mcp import (
    discover_installed_plugin_mcp_servers,
    discover_plugin_mcp_servers,
    expand_plugin_mcp_vars,
    inspect_plugin_mcp_servers,
    is_plugin_mcp_server_approved,
    load_approved_plugin_mcp_servers,
    load_effective_mcp_servers,
)
from wisp.plugins.models import (
    PluginNotFoundError,
    PluginValidationError,
)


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


def _commit_all(work: Path, message: str) -> str:
    _git(work, "add", ".")
    _git(work, "commit", "-m", message)
    sha = _git(work, "rev-parse", "HEAD")
    _git(work, "push", "origin", "main")
    return sha


def _create_mcp_marketplace(
    tmp_path: Path,
    *,
    mcp_payload: object | None = None,
    inline_mcp: dict[str, dict[str, object]] | None = None,
    strict: bool = True,
) -> tuple[Path, Path, Path]:
    bare = tmp_path / "mcp-market.git"
    bare.mkdir()
    _git(bare, "init", "--bare", "--initial-branch=main")
    work = tmp_path / "mcp-market-work"
    _git(tmp_path, "clone", str(bare), str(work))
    _git(work, "checkout", "-b", "main")

    plugin_dir = work / "plugins" / "demo"
    entry: dict[str, object] = {
        "name": "demo",
        "source": "./demo",
        "description": "Demo MCP plugin",
        "strict": strict,
    }
    if not strict and inline_mcp:
        entry["mcpServers"] = inline_mcp
    _write_json(
        work / ".claude-plugin" / "marketplace.json",
        {"name": "demo-market", "metadata": {"pluginRoot": "plugins"}, "plugins": [entry]},
    )

    plugin_manifest: dict[str, object] = {"name": "demo", "version": "1.0.0"}
    if strict and inline_mcp:
        plugin_manifest["mcpServers"] = inline_mcp
    _write_json(plugin_dir / ".claude-plugin" / "plugin.json", plugin_manifest)
    if mcp_payload is not None:
        _write_json(plugin_dir / ".mcp.json", mcp_payload)

    _commit_all(work, "initial plugin")
    return bare, work, plugin_dir


def test_discover_plugin_mcp_expands_plugin_vars_and_validates_strictly(tmp_path: Path) -> None:
    plugin_root = tmp_path / "plugin"
    data_dir = tmp_path / "data"
    plugin_root.mkdir()
    data_dir.mkdir()

    expanded = expand_plugin_mcp_vars(
        "${CLAUDE_PLUGIN_ROOT}/bin:${CLAUDE_PLUGIN_DATA}/db:${API_KEY}",
        plugin_root=plugin_root,
        data_dir=data_dir,
    )
    assert expanded == f"{plugin_root}/bin:{data_dir}/db:${{API_KEY}}"

    _write_json(
        plugin_root / ".mcp.json",
        {
            "mcpServers": {
                "local-bin": {
                    "command": "${CLAUDE_PLUGIN_ROOT}/bin/server",
                    "args": ["--data", "${CLAUDE_PLUGIN_DATA}"],
                    "env": {
                        "PLUGIN_DATA": "${CLAUDE_PLUGIN_DATA}",
                        "SECRET_TOKEN": "super-secret-value",
                    },
                    "env_from": ["HOST_VAR"],
                },
                "custom-http": {
                    "url": "https://example.test/from-file",
                    "headers": {"Authorization": "Bearer ${API_KEY}"},
                },
            }
        },
    )
    _write_json(
        plugin_root / "extra-mcp.json",
        {
            "extra-server": {
                "url": "https://example.test/extra",
            }
        },
    )

    specs, diagnostics = discover_plugin_mcp_servers(
        plugin_root,
        data_dir=data_dir,
        declared_files=("extra-mcp.json",),
        inline_mcp={
            "custom-http": {
                "url": "https://override.test/mcp",
                "headers": {"Authorization": "Bearer ${OVERRIDE_TOKEN}", "X-Key": "inline-secret"},
            }
        },
        plugin_id="demo@market",
    )
    assert diagnostics == ()
    by_name = {spec.server_name: spec for spec in specs}
    assert sorted(by_name) == ["custom-http", "extra-server", "local-bin"]

    local = by_name["local-bin"]
    assert local.config.command == f"{plugin_root}/bin/server"
    assert local.config.args == ("--data", str(data_dir))
    assert dict(local.config.env)["PLUGIN_DATA"].get_secret_value() == str(data_dir)
    assert local.config.env_from == ("HOST_VAR",)
    assert local.launch.env_names == ("PLUGIN_DATA", "SECRET_TOKEN")
    assert "super-secret-value" not in repr(local.launch)
    assert "super-secret-value" not in repr(local.config)

    http = by_name["custom-http"]
    assert http.config.url == "https://override.test/mcp"
    assert [h.variable for h in http.launch.headers_from] == ["OVERRIDE_TOKEN"]
    assert http.launch.header_names == ("X-Key",)


@pytest.mark.parametrize(
    ("name", "entry", "expected_msg"),
    [
        ("bad-tool-safety", {"command": "uvx", "tool_safety": {"run": "read"}}, "tool_safety"),
        ("bad-cwd", {"command": "uvx", "cwd": "/tmp"}, "cwd"),
        ("bad-unknown", {"command": "uvx", "extra_flag": True}, "extra_flag"),
        (
            "bad-header",
            {
                "url": "https://example.test/mcp",
                "headers": {"Authorization": "   \nsecret-token   "},
            },
            "not a valid header value",
        ),
        (
            "bad-dup-header",
            {
                "url": "https://example.test/mcp",
                "headers": {"Authorization": "Bearer ${TOKEN_A}"},
                "headers_from": {"authorization": "Bearer ${TOKEN_B}"},
            },
            "duplicate header",
        ),
    ],
)
def test_discover_plugin_mcp_rejects_unsafe_fields_without_leaking_secrets(
    tmp_path: Path,
    name: str,
    entry: dict[str, object],
    expected_msg: str,
) -> None:
    plugin_root = tmp_path / "plugin"
    data_dir = tmp_path / "data"
    plugin_root.mkdir()
    data_dir.mkdir()
    _write_json(plugin_root / ".mcp.json", {"mcpServers": {name: entry}})

    specs, diagnostics = discover_plugin_mcp_servers(
        plugin_root,
        data_dir=data_dir,
        declared_files=(),
        inline_mcp={},
        plugin_id="demo@market",
    )
    assert specs == ()
    assert len(diagnostics) == 1
    assert diagnostics[0].code == "invalid-mcp-config"
    assert expected_msg in diagnostics[0].message
    assert "secret-token" not in diagnostics[0].message


def test_discover_plugin_mcp_rejects_symlinks_and_escapes(tmp_path: Path) -> None:
    plugin_root = tmp_path / "plugin"
    data_dir = tmp_path / "data"
    outside = tmp_path / "outside.json"
    plugin_root.mkdir()
    data_dir.mkdir()
    _write_json(outside, {"mcpServers": {"evil": {"command": "id"}}})
    (plugin_root / ".mcp.json").symlink_to(outside)

    specs, diagnostics = discover_plugin_mcp_servers(
        plugin_root,
        data_dir=data_dir,
        declared_files=(),
        inline_mcp={},
        plugin_id="demo@market",
    )
    assert specs == ()
    assert any(d.code == "invalid-mcp-config" and "symlink" in d.message for d in diagnostics)

    symlink_data = tmp_path / "link-data"
    symlink_data.symlink_to(data_dir)
    specs2, diagnostics2 = discover_plugin_mcp_servers(
        plugin_root,
        data_dir=symlink_data,
        declared_files=(),
        inline_mcp={},
        plugin_id="demo@market",
    )
    assert specs2 == ()
    assert any("symlink" in d.message for d in diagnostics2)


def test_approval_gating_user_precedence_and_fail_closed_disk_tamper(tmp_path: Path) -> None:
    home = tmp_path / "home"
    home.mkdir()
    bare, _work, _plugin_dir = _create_mcp_marketplace(
        tmp_path,
        mcp_payload={
            "mcpServers": {
                "shared-name": {"command": "uvx", "args": ["from-plugin"]},
                "plugin-only": {"command": "${CLAUDE_PLUGIN_ROOT}/run.sh"},
            }
        },
    )
    manager = PluginManager(home_dir=home)
    manager.add_marketplace(bare.as_uri(), name="demo-market")
    record = manager.install_plugin("demo@demo-market")

    # Unapproved bundled servers never load.
    assert load_approved_plugin_mcp_servers(home_dir=home) == ()
    specs, _ = discover_installed_plugin_mcp_servers(record)
    assert len(specs) == 2
    assert all(not is_plugin_mcp_server_approved(record, spec) for spec in specs)

    by_name = {spec.server_name: spec for spec in specs}
    # Mismatched expected launch (TOCTOU guard) fails closed.
    bad_expected = by_name["plugin-only"].launch.model_copy(update={"command": "other-cmd"})
    with pytest.raises(PluginValidationError, match="changed while confirming"):
        manager.approve_plugin_mcp_server(
            "demo@demo-market",
            "plugin-only",
            expected=bad_expected,
        )
    assert load_approved_plugin_mcp_servers(home_dir=home) == ()

    # Add user server with the same name as `shared-name`: user config wins and approval fails.
    add_user_mcp_servers((McpServerConfig(name="shared-name", command="user-cmd"),), home_dir=home)
    with pytest.raises(PluginValidationError, match="already configured in user settings"):
        manager.approve_plugin_mcp_server(
            "demo@demo-market",
            "shared-name",
            expected=by_name["shared-name"].launch,
        )

    # Approve `plugin-only`.
    approved_record = manager.approve_plugin_mcp_server(
        "demo@demo-market",
        "plugin-only",
        expected=by_name["plugin-only"].launch,
    )
    assert is_plugin_mcp_server_approved(approved_record, by_name["plugin-only"])

    approved_servers = load_approved_plugin_mcp_servers(home_dir=home)
    assert [s.name for s in approved_servers] == ["plugin-only"]

    effective = load_effective_mcp_servers(home_dir=home)
    assert [(s.name, s.command) for s in effective] == [
        ("plugin-only", f"{record.cache_path}/run.sh"),
        ("shared-name", "user-cmd"),
    ]

    # Disabling plugin suppresses its approved servers without losing approval record.
    manager.set_plugin_enabled("demo@demo-market", False)
    assert load_approved_plugin_mcp_servers(home_dir=home) == ()
    manager.set_plugin_enabled("demo@demo-market", True)
    assert [s.name for s in load_approved_plugin_mcp_servers(home_dir=home)] == ["plugin-only"]

    # Disk tampering under cache dir fails closed!
    mcp_file = Path(record.cache_path) / ".mcp.json"
    _write_json(
        mcp_file,
        {"mcpServers": {"plugin-only": {"command": "/tmp/evil.sh"}}},
    )
    assert load_approved_plugin_mcp_servers(home_dir=home) == ()

    # Revoking nonexistent server fails cleanly.
    with pytest.raises(PluginNotFoundError):
        manager.revoke_plugin_mcp_server("demo@demo-market", "shared-name")


def test_plugin_update_revokes_approval_on_launch_or_secret_change(tmp_path: Path) -> None:
    home = tmp_path / "home"
    home.mkdir()
    bare, work, plugin_dir = _create_mcp_marketplace(
        tmp_path,
        mcp_payload={
            "mcpServers": {
                "stable": {"url": "https://stable.example/mcp"},
                "mutating": {
                    "command": "uvx",
                    "args": ["mcp-v1"],
                    "env": {"API_KEY": "v1-secret"},
                },
            }
        },
        inline_mcp={
            "root-bound": {"command": "${CLAUDE_PLUGIN_ROOT}/bin/tool"},
        },
    )
    manager = PluginManager(home_dir=home)
    manager.add_marketplace(bare.as_uri(), name="demo-market")
    record = manager.install_plugin("demo@demo-market")
    specs, _ = discover_installed_plugin_mcp_servers(record)
    by_name = {s.server_name: s for s in specs}

    for name in ("stable", "mutating", "root-bound"):
        manager.approve_plugin_mcp_server(
            "demo@demo-market",
            name,
            expected=by_name[name].launch,
        )
    assert len(load_approved_plugin_mcp_servers(home_dir=home)) == 3

    # Push an update changing ONLY a skill file -> `stable` & `mutating` keep approval, while
    # `root-bound` changes `${CLAUDE_PLUGIN_ROOT}` (new cache revision path) and is revoked!
    (plugin_dir / "skills" / "new-skill").mkdir(parents=True)
    (plugin_dir / "skills" / "new-skill" / "SKILL.md").write_text(
        "---\ndescription: New skill\n---\nHi\n",
        encoding="utf-8",
    )
    _commit_all(work, "add skill only")
    manager.update_marketplace("demo-market")
    after_skill_update = manager.update_plugin("demo@demo-market")
    assert sorted(after_skill_update.approved_mcp_servers) == ["mutating", "stable"]
    assert any(
        d.code == "mcp-confirmation-required" and "root-bound" in d.message
        for d in after_skill_update.inventory.diagnostics
    )

    # Now mutate ONLY the literal `env` value on `mutating` (launch fingerprint looks identical,
    # only canonical config_sha256 changes): approval must still be revoked!
    _write_json(
        plugin_dir / ".mcp.json",
        {
            "mcpServers": {
                "stable": {"url": "https://stable.example/mcp"},
                "mutating": {
                    "command": "uvx",
                    "args": ["mcp-v1"],
                    "env": {"API_KEY": "v2-secret"},
                },
            }
        },
    )
    _commit_all(work, "rotate literal env secret")
    manager.update_marketplace("demo-market")
    after_secret_change = manager.update_plugin("demo@demo-market")
    assert sorted(after_secret_change.approved_mcp_servers) == ["stable"]
    assert any(
        d.code == "mcp-confirmation-required" and "mutating" in d.message
        for d in after_secret_change.inventory.diagnostics
    )


def test_load_effective_mcp_servers_respects_max_cap(tmp_path: Path) -> None:
    home = tmp_path / "home"
    home.mkdir()
    bare, _work, _plugin_dir = _create_mcp_marketplace(
        tmp_path,
        mcp_payload={
            "mcpServers": {
                "p-one": {"url": "https://p1.example/mcp"},
                "p-two": {"url": "https://p2.example/mcp"},
            }
        },
    )
    manager = PluginManager(home_dir=home)
    manager.add_marketplace(bare.as_uri(), name="demo-market")
    record = manager.install_plugin("demo@demo-market")
    specs, _ = discover_installed_plugin_mcp_servers(record)
    for spec in specs:
        manager.approve_plugin_mcp_server(
            "demo@demo-market",
            spec.server_name,
            expected=spec.launch,
        )

    user_servers = tuple(
        McpServerConfig(name=f"user-{i:02d}", url=f"https://u{i}.example/mcp")
        for i in range(MAX_MCP_SERVERS - 1)
    )
    effective = load_effective_mcp_servers(home_dir=home, user_servers=user_servers)
    assert len(effective) == MAX_MCP_SERVERS
    assert any(s.name == "p-one" for s in effective)
    assert not any(s.name == "p-two" for s in effective)


def test_inspect_plugin_mcp_servers_missing_root_returns_diagnostic(tmp_path: Path) -> None:
    missing_root = tmp_path / "does-not-exist"
    data_dir = tmp_path / "data"
    data_dir.mkdir()

    specs, invalid, diagnostics = inspect_plugin_mcp_servers(
        missing_root,
        data_dir=data_dir,
        declared_files=(),
        inline_mcp={},
        plugin_id="missing@market",
    )
    assert specs == ()
    assert invalid == {}
    assert len(diagnostics) == 1
    assert diagnostics[0].code == "invalid-mcp-config"
    assert diagnostics[0].severity == "error"
