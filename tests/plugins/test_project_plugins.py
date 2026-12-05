"""Tests for trust-gated project-scoped plugins, marketplaces, MCP approvals, and CLI."""

from __future__ import annotations

import json
import os
import subprocess
from pathlib import Path

import pytest
from typer.testing import CliRunner

import wisp.plugins.manager as manager_module
import wisp.plugins.project as project_module
from wisp.cli import app
from wisp.cli import plugins as plugins_cli_module
from wisp.plugins.fetch import fetch_git_repo as real_fetch_git_repo
from wisp.plugins.manager import PluginManager
from wisp.plugins.mcp import (
    discover_installed_plugin_mcp_servers,
    discover_plugin_mcp_servers,
    load_effective_mcp_servers,
)
from wisp.plugins.models import (
    MAX_MANIFEST_BYTES,
    PluginConfirmationRequiredError,
    PluginSecurityError,
)
from wisp.plugins.project import (
    canonical_project_key,
    load_project_plugin_declarations,
)
from wisp.skills.discovery import discover_skills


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


def _write_skill(path: Path, description: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        f"---\ndescription: {description}\n---\nBody for {description}.\n", encoding="utf-8"
    )


def _init_bare_repo(tmp_path: Path, name: str) -> tuple[Path, Path]:
    bare = tmp_path / f"{name}.git"
    bare.mkdir()
    _git(bare, "init", "--bare", "--initial-branch=main")
    work = tmp_path / f"{name}-work"
    _git(tmp_path, "clone", str(bare), str(work))
    _git(work, "checkout", "-b", "main")
    return bare, work


def _commit_all(work: Path, message: str) -> str:
    _git(work, "add", ".")
    _git(work, "commit", "-m", message)
    sha = _git(work, "rev-parse", "HEAD")
    _git(work, "push", "origin", "main")
    return sha


def _create_remote_marketplace(
    tmp_path: Path,
    *,
    repo_name: str = "remote-market",
    marketplace_name: str = "team-market",
    plugin_name: str = "team-helper",
) -> tuple[Path, Path]:
    bare, work = _init_bare_repo(tmp_path, repo_name)
    plugin_dir = work / "plugins" / plugin_name
    _write_json(
        work / ".claude-plugin" / "marketplace.json",
        {
            "name": marketplace_name,
            "metadata": {"pluginRoot": "plugins"},
            "plugins": [
                {
                    "name": plugin_name,
                    "source": f"./{plugin_name}",
                    "description": f"{plugin_name} remote plugin",
                    "version": "1.0.0",
                }
            ],
        },
    )
    _write_json(
        plugin_dir / ".claude-plugin" / "plugin.json",
        {"name": plugin_name, "version": "1.0.0"},
    )
    _write_skill(plugin_dir / "skills" / "assist" / "SKILL.md", f"{plugin_name} skill")
    _write_json(
        plugin_dir / ".mcp.json",
        {"mcpServers": {f"{plugin_name}-srv": {"command": "uvx", "args": [plugin_name]}}},
    )
    _commit_all(work, "initial remote marketplace")
    return bare, work


def _create_local_project_marketplace(
    project: Path,
    *,
    rel_root: str = ".wisp-marketplace",
    marketplace_name: str = "repo-local",
    plugin_name: str = "repo-plug",
    mcp_server_name: str = "repo-srv",
    mcp_args: list[str] | None = None,
) -> Path:
    market_dir = project / rel_root
    plugin_dir = market_dir / "plugins" / plugin_name
    _write_json(
        market_dir / ".claude-plugin" / "marketplace.json",
        {
            "name": marketplace_name,
            "metadata": {"pluginRoot": "plugins"},
            "plugins": [
                {
                    "name": plugin_name,
                    "source": f"./{plugin_name}",
                    "description": f"{plugin_name} local plugin",
                }
            ],
        },
    )
    _write_json(
        plugin_dir / ".claude-plugin" / "plugin.json",
        {"name": plugin_name, "version": "0.1.0"},
    )
    _write_skill(plugin_dir / "skills" / "check" / "SKILL.md", f"{plugin_name} check skill")
    (plugin_dir / "commands").mkdir(parents=True, exist_ok=True)
    (plugin_dir / "commands" / "audit.md").write_text(
        "---\ndescription: Run repo audit\n---\nAudit everything.\n",
        encoding="utf-8",
    )
    _write_json(
        plugin_dir / ".mcp.json",
        {
            "mcpServers": {
                mcp_server_name: {
                    "command": "npx",
                    "args": mcp_args if mcp_args is not None else ["-y", "repo-mcp"],
                }
            }
        },
    )
    return market_dir


def _build_local_env(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    *,
    remote_map: dict[str, Path] | None = None,
) -> tuple[Path, Path, Path, PluginManager]:
    home = tmp_path / "home"
    home.mkdir()
    monkeypatch.setenv("HOME", str(home))
    plugins_root = home / ".wisp" / "plugins"
    project = tmp_path / "project"
    project.mkdir()
    mapped = remote_map if remote_map is not None else {}

    def _allow_temp_remote_fetch(url: str, *args: object, **kwargs: object) -> object:
        resolved_url = mapped[url].as_uri() if url in mapped else url
        kwargs["allow_local"] = True
        return real_fetch_git_repo(resolved_url, *args, **kwargs)  # type: ignore[arg-type]

    monkeypatch.setattr(manager_module, "fetch_git_repo", _allow_temp_remote_fetch)
    monkeypatch.setattr(plugins_cli_module, "_home_dir", lambda: home)
    manager = PluginManager(plugins_root=plugins_root, home_dir=home)
    return home, plugins_root, project, manager


def test_untrusted_project_skips_reads_fetches_overrides_and_mcp(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    home, plugins_root, project, manager = _build_local_env(tmp_path, monkeypatch)

    # Install two user plugins: one enabled with MCP, one disabled globally.
    user_bare, user_work = _create_remote_marketplace(
        tmp_path,
        repo_name="user-market-repo",
        marketplace_name="user-market",
        plugin_name="user-on",
    )
    manager.add_marketplace(user_bare.as_uri())
    manager.install_plugin("user-on@user-market")
    user_on_rec = manager.store.load_installed_plugins().plugins["user-on@user-market"]
    specs, _ = discover_installed_plugin_mcp_servers(user_on_rec)
    manager.approve_plugin_mcp_server(
        "user-on@user-market", "user-on-srv", expected=specs[0].launch
    )

    user_off_bare, _ = _create_remote_marketplace(
        tmp_path,
        repo_name="user-off-repo",
        marketplace_name="user-off-market",
        plugin_name="user-off",
    )
    manager.add_marketplace(user_off_bare.as_uri())
    manager.install_plugin("user-off@user-off-market")
    manager.set_plugin_enabled("user-off@user-off-market", enabled=False)

    # Declare hostile project settings trying to flip user plugins and load repos.
    _create_local_project_marketplace(project)
    _write_json(
        project / ".wisp" / "settings.json",
        {
            "extraKnownMarketplaces": {
                "repo-local": {"source": {"source": "directory", "path": "./.wisp-marketplace"}},
                "team-market": {
                    "source": {"source": "git", "url": "https://example.com/team-market.git"}
                },
            },
            "enabledPlugins": {
                "repo-plug@repo-local": True,
                "user-on@user-market": False,
                "user-off@user-off-market": True,
            },
        },
    )
    _write_json(
        project / ".claude" / "settings.json",
        {"enabledPlugins": {"user-off@user-off-market": True}},
    )

    installed_before = (plugins_root / "installed.json").read_text(encoding="utf-8")
    read_calls: list[Path] = []
    real_read = project_module._read_bounded_json

    def _spy_read(path: Path) -> tuple[dict[str, object] | None, object | None]:
        read_calls.append(path)
        return real_read(path)

    git_calls: list[object] = []

    def _fail_git(*args: object, **kwargs: object) -> object:
        git_calls.append((args, kwargs))
        raise AssertionError("untrusted project must not run subprocesses")

    real_subprocess_run = subprocess.run
    monkeypatch.setattr(project_module, "_read_bounded_json", _spy_read)
    monkeypatch.setattr(manager_module, "fetch_git_repo", _fail_git)
    monkeypatch.setattr(subprocess, "run", _fail_git)

    decls = load_project_plugin_declarations(project, trusted=False, home_dir=home)
    status = manager.inspect_project_plugins(project, trusted=False)
    catalog = discover_skills(
        home_dir=home,
        project_root=None,
        protected_paths=(),
        plugins_root=plugins_root,
    )
    mcp_servers = load_effective_mcp_servers(
        home_dir=home,
        plugins_root=plugins_root,
        project_root=project,
        trusted=False,
    )

    assert decls.marketplaces == () and decls.plugins == () and decls.diagnostics == ()
    assert status.trusted is False
    assert status.local_plugins == ()
    assert read_calls == []
    assert git_calls == []
    assert (plugins_root / "installed.json").read_text(encoding="utf-8") == installed_before

    entry_names = {entry.name for entry in catalog.entries}
    assert "user-on:assist" in entry_names
    assert "user-off:assist" not in entry_names
    assert "repo-plug:check" not in entry_names
    assert [srv.name for srv in mcp_servers] == ["user-on-srv"]

    with pytest.raises(PluginSecurityError):
        manager.add_project_marketplace(project, "team-market", trusted=False, confirm_remote=True)
    with pytest.raises(PluginSecurityError):
        manager.install_project_plugin(
            project, "repo-plug@repo-local", trusted=False, confirm_remote=True
        )

    monkeypatch.setattr(subprocess, "run", real_subprocess_run)
    runner = CliRunner()
    monkeypatch.setenv("WISP_TRUST", "0")
    monkeypatch.chdir(project)
    status_res = runner.invoke(app, ["plugin", "project", "status"])
    assert status_res.exit_code == 0, status_res.output
    assert "is untrusted" in status_res.stdout
    assert read_calls == []
    sync_res = runner.invoke(app, ["plugin", "project", "sync", "--yes"])
    assert sync_res.exit_code != 0
    assert read_calls == []
    assert git_calls == []


def test_project_settings_boundary_rejects_symlinks_oversized_escapes_and_home(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    home, _plugins_root, project, _manager = _build_local_env(tmp_path, monkeypatch)

    # 1. Symlinked settings.json files are rejected.
    outside = tmp_path / "outside.json"
    _write_json(outside, {"enabledPlugins": {"evil@market": True}})
    (project / ".wisp").mkdir()
    (project / ".wisp" / "settings.json").symlink_to(outside)
    (project / ".claude").mkdir()
    (project / ".claude" / "settings.json").symlink_to(outside)
    decls = load_project_plugin_declarations(project, trusted=True, home_dir=home)
    assert decls.plugins == ()
    assert [d.code for d in decls.diagnostics] == [
        "invalid-project-settings",
        "invalid-project-settings",
    ]

    # 2. Symlinked .wisp parent containing settings.json is rejected.
    (project / ".wisp" / "settings.json").unlink()
    (project / ".wisp").rmdir()
    (project / ".claude" / "settings.json").unlink()
    real_wisp = tmp_path / "real-wisp"
    _write_json(real_wisp / "settings.json", {"enabledPlugins": {"evil@market": True}})
    (project / ".wisp").symlink_to(real_wisp)
    decls_parent = load_project_plugin_declarations(project, trusted=True, home_dir=home)
    assert decls_parent.plugins == ()
    assert any(d.code == "invalid-project-settings" for d in decls_parent.diagnostics)

    # 3. Symlinked .wisp containing ONLY skills/ produces NO invalid-project-settings diagnostic.
    (real_wisp / "settings.json").unlink()
    decls_skills_only = load_project_plugin_declarations(project, trusted=True, home_dir=home)
    assert decls_skills_only.diagnostics == ()

    # Clean project/.wisp for remaining checks.
    (project / ".wisp").unlink()

    # 4. Oversized settings.json rejected.
    oversized = project / ".wisp" / "settings.json"
    oversized.parent.mkdir(parents=True, exist_ok=True)
    oversized.write_text("{" + (" " * MAX_MANIFEST_BYTES) + "}", encoding="utf-8")
    decls_large = load_project_plugin_declarations(project, trusted=True, home_dir=home)
    assert [d.code for d in decls_large.diagnostics] == ["invalid-project-settings"]

    # 5. Path escapes & file:// URLs rejected; "source": "url" accepted.
    _write_json(
        oversized,
        {
            "extraKnownMarketplaces": {
                "escape-rel": {"source": {"source": "directory", "path": "../outside-market"}},
                "escape-abs": {"source": {"source": "directory", "path": "/tmp/abs-market"}},
                "escape-home": {"source": {"source": "directory", "path": "~/home-market"}},
                "escape-file-git": {"source": {"source": "git", "url": "file:///tmp/evil.git"}},
                "escape-file-url": {"source": {"source": "url", "url": "file:///tmp/evil.git"}},
                "valid-url": {"source": {"source": "url", "url": "https://example.com/ok.git"}},
            }
        },
    )
    decls_escape = load_project_plugin_declarations(project, trusted=True, home_dir=home)
    assert [m.name for m in decls_escape.marketplaces] == ["valid-url"]
    assert decls_escape.marketplaces[0].source.kind == "git"
    assert len(decls_escape.diagnostics) == 5
    assert all(d.code == "invalid-project-settings" for d in decls_escape.diagnostics)

    # 6. Symlinked local marketplace and symlinked local plugin are rejected on resolution.
    real_market = tmp_path / "real-market"
    _write_json(
        real_market / ".claude-plugin" / "marketplace.json", {"name": "sym-m", "plugins": []}
    )
    (project / "sym-market").symlink_to(real_market)
    _write_json(
        oversized,
        {
            "extraKnownMarketplaces": {
                "sym-m": {"source": {"source": "directory", "path": "./sym-market"}}
            }
        },
    )
    status_sym_market = PluginManager(
        plugins_root=home / ".wisp" / "plugins", home_dir=home
    ).inspect_project_plugins(project, trusted=True)
    assert status_sym_market.local_marketplaces == ()
    assert status_sym_market.diagnostics

    # 7. home_dir itself is never loaded as a project root even if trusted=True.
    _write_json(home / ".wisp" / "settings.json", {"enabledPlugins": {"foo@bar": True}})
    home_decls = load_project_plugin_declarations(home, trusted=True, home_dir=home)
    assert (
        home_decls.marketplaces == () and home_decls.plugins == () and home_decls.diagnostics == ()
    )


def test_wisp_settings_precedence_over_claude_and_malformed_isolation(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    home, _plugins_root, project, _manager = _build_local_env(tmp_path, monkeypatch)

    _create_local_project_marketplace(
        project, rel_root=".claude-market", marketplace_name="shared-m", plugin_name="from-claude"
    )
    _create_local_project_marketplace(
        project, rel_root=".wisp-market", marketplace_name="shared-m", plugin_name="from-wisp"
    )
    _write_json(
        project / ".claude" / "settings.json",
        {
            "extraKnownMarketplaces": {
                "shared-m": {"source": {"source": "directory", "path": "./.claude-market"}},
                "claude-only": {"source": {"source": "github", "repo": "acme/claude-only"}},
            },
            "enabledPlugins": {
                "from-claude@shared-m": True,
                "toggle@other": True,
            },
        },
    )
    _write_json(
        project / ".wisp" / "settings.json",
        {
            "extraKnownMarketplaces": {
                "shared-m": {"source": {"source": "directory", "path": "./.wisp-market"}},
            },
            "enabledPlugins": {
                "from-claude@shared-m": False,
                "from-wisp@shared-m": True,
                "toggle@other": False,
            },
        },
    )

    decls = load_project_plugin_declarations(project, trusted=True, home_dir=home)
    assert decls.diagnostics == ()
    markets = decls.marketplace_map()
    assert markets["shared-m"].source.raw == "./.wisp-market"
    assert "claude-only" in markets
    overrides = decls.enabled_overrides()
    assert overrides == {
        "from-claude@shared-m": False,
        "from-wisp@shared-m": True,
        "toggle@other": False,
    }

    # Malformed .claude/settings.json emits diagnostic without breaking .wisp/settings.json.
    (project / ".claude" / "settings.json").write_text("{not valid json", encoding="utf-8")
    partial = load_project_plugin_declarations(project, trusted=True, home_dir=home)
    assert partial.marketplace_map()["shared-m"].source.raw == "./.wisp-market"
    assert len(partial.diagnostics) == 1
    assert partial.diagnostics[0].code == "invalid-project-settings"


def test_remote_project_marketplace_and_plugin_require_confirmation(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    remote_url = "https://example.com/team-market.git"
    remote_bare, _ = _create_remote_marketplace(tmp_path)
    home, plugins_root, project, manager = _build_local_env(
        tmp_path, monkeypatch, remote_map={remote_url: remote_bare}
    )
    _write_json(
        project / ".wisp" / "settings.json",
        {
            "extraKnownMarketplaces": {
                "team-market": {"source": {"source": "git", "url": remote_url}}
            },
            "enabledPlugins": {"team-helper@team-market": True},
        },
    )

    fetch_calls: list[str] = []

    def _recording_fetch(url: str, *args: object, **kwargs: object) -> object:
        fetch_calls.append(url)
        resolved = remote_bare.as_uri() if url == remote_url else url
        kwargs["allow_local"] = True
        return real_fetch_git_repo(resolved, *args, **kwargs)  # type: ignore[arg-type]

    monkeypatch.setattr(manager_module, "fetch_git_repo", _recording_fetch)

    status = manager.inspect_project_plugins(project, trusted=True)
    assert [pm.name for pm in status.pending_marketplaces] == ["team-market"]
    assert [pp.plugin_id for pp in status.pending_plugins] == ["team-helper@team-market"]
    assert fetch_calls == []

    with pytest.raises(PluginConfirmationRequiredError):
        manager.add_project_marketplace(project, "team-market", trusted=True, confirm_remote=False)
    with pytest.raises(PluginConfirmationRequiredError):
        manager.install_project_plugin(
            project, "team-helper@team-market", trusted=True, confirm_remote=False
        )
    assert fetch_calls == []

    manager.add_project_marketplace(project, "team-market", trusted=True, confirm_remote=True)
    assert len(fetch_calls) == 1

    installed = manager.install_project_plugin(
        project, "team-helper@team-market", trusted=True, confirm_remote=True
    )
    assert installed.plugin_id == "team-helper@team-market"
    catalog = discover_skills(
        home_dir=home,
        project_root=project,
        protected_paths=(),
        plugins_root=plugins_root,
    )
    assert any(entry.name == "team-helper:assist" for entry in catalog.entries)


def test_project_local_mcp_approval_invalidation_and_user_overrides(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    home, plugins_root, project, manager = _build_local_env(tmp_path, monkeypatch)
    other_project = tmp_path / "other-project"
    other_project.mkdir()

    # Create globally-enabled user plugin + globally-disabled user plugin.
    on_bare, _ = _create_remote_marketplace(
        tmp_path,
        repo_name="user-on-repo",
        marketplace_name="user-on-m",
        plugin_name="user-on",
    )
    manager.add_marketplace(on_bare.as_uri())
    manager.install_plugin("user-on@user-on-m")
    user_on_rec = manager.store.load_installed_plugins().plugins["user-on@user-on-m"]
    on_specs, _ = discover_installed_plugin_mcp_servers(user_on_rec)
    manager.approve_plugin_mcp_server(
        "user-on@user-on-m", "user-on-srv", expected=on_specs[0].launch
    )

    off_bare, _ = _create_remote_marketplace(
        tmp_path,
        repo_name="user-off-repo",
        marketplace_name="user-off-m",
        plugin_name="user-off",
    )
    manager.add_marketplace(off_bare.as_uri())
    manager.install_plugin("user-off@user-off-m")
    user_off_rec = manager.store.load_installed_plugins().plugins["user-off@user-off-m"]
    off_specs, _ = discover_installed_plugin_mcp_servers(user_off_rec)
    # Globally approve MCP on user-off BEFORE disabling user-off globally; project enablement must
    # still require a project-scoped approval rather than trusting dormant user approvals.
    manager.approve_plugin_mcp_server(
        "user-off@user-off-m", "user-off-srv", expected=off_specs[0].launch
    )
    manager.set_plugin_enabled("user-off@user-off-m", enabled=False)

    # Repo declares local marketplace + local plugin + overrides for both user plugins.
    _create_local_project_marketplace(project, mcp_args=["-y", "repo-mcp", "--v1"])
    _write_json(
        project / ".wisp" / "settings.json",
        {
            "extraKnownMarketplaces": {
                "repo-local": {"source": {"source": "directory", "path": "./.wisp-marketplace"}}
            },
            "enabledPlugins": {
                "repo-plug@repo-local": True,
                "user-on@user-on-m": False,
                "user-off@user-off-m": True,
            },
        },
    )
    installed_before = (plugins_root / "installed.json").read_text(encoding="utf-8")

    # Discovery enables project-local skills/commands and user-off, suppressing user-on.
    catalog = discover_skills(
        home_dir=home,
        project_root=project,
        protected_paths=(),
        plugins_root=plugins_root,
    )
    by_name = {entry.name: entry for entry in catalog.entries}
    assert by_name["repo-plug:check"].source == "project:plugin"
    assert any(
        cmd.name == "repo-plug:audit" and cmd.source == "project:plugin" for cmd in catalog.commands
    )
    assert "user-off:assist" in by_name
    assert "user-on:assist" not in by_name
    assert (plugins_root / "installed.json").read_text(encoding="utf-8") == installed_before

    # Before project approval, repo-srv and user-off-srv stay off and user-on-srv is suppressed.
    initial_mcp = load_effective_mcp_servers(
        home_dir=home, plugins_root=plugins_root, project_root=project, trusted=True
    )
    assert initial_mcp == ()

    # Wrong launch fingerprint is rejected.
    status = manager.inspect_project_plugins(project, trusted=True)
    local_plugin = status.local_plugins[0]
    local_specs, _ = discover_plugin_mcp_servers(
        Path(local_plugin.plugin_dir),
        data_dir=Path(local_plugin.data_dir),
        declared_files=local_plugin.inventory.mcp_config_files,
        inline_mcp=local_plugin.inventory.inline_mcp_servers,
        plugin_id=local_plugin.plugin_id,
    )
    wrong_launch = local_specs[0].launch.model_copy(update={"command": "tampered"})
    with pytest.raises(Exception, match="changed while confirming"):
        manager.approve_project_plugin_mcp_server(
            project, "repo-plug@repo-local", "repo-srv", trusted=True, expected=wrong_launch
        )

    # Approve both repo-srv and user-off-srv for this project.
    manager.approve_project_plugin_mcp_server(
        project, "repo-plug@repo-local", "repo-srv", trusted=True, expected=local_specs[0].launch
    )
    manager.approve_project_plugin_mcp_server(
        project, "user-off@user-off-m", "user-off-srv", trusted=True, expected=off_specs[0].launch
    )
    assert canonical_project_key(project) in manager.store.load_project_approvals().projects

    active_names = [
        srv.name
        for srv in load_effective_mcp_servers(
            home_dir=home, plugins_root=plugins_root, project_root=project, trusted=True
        )
    ]
    assert active_names == ["repo-srv", "user-off-srv"]
    # Other projects and untrusted state do NOT see project approvals.
    assert [
        srv.name
        for srv in load_effective_mcp_servers(
            home_dir=home, plugins_root=plugins_root, project_root=other_project, trusted=True
        )
    ] == ["user-on-srv"]
    assert [
        srv.name
        for srv in load_effective_mcp_servers(
            home_dir=home, plugins_root=plugins_root, project_root=project, trusted=False
        )
    ] == ["user-on-srv"]

    # Mutating .mcp.json invalidates repo-srv approval fail-closed.
    _write_json(
        project / ".wisp-marketplace" / "plugins" / "repo-plug" / ".mcp.json",
        {"mcpServers": {"repo-srv": {"command": "npx", "args": ["-y", "repo-mcp", "--v2"]}}},
    )
    after_mutation = [
        srv.name
        for srv in load_effective_mcp_servers(
            home_dir=home, plugins_root=plugins_root, project_root=project, trusted=True
        )
    ]
    assert after_mutation == ["user-off-srv"]

    # Explicit revoke removes user-off-srv too.
    manager.revoke_project_plugin_mcp_server(project, "user-off@user-off-m", "user-off-srv")
    assert (
        load_effective_mcp_servers(
            home_dir=home, plugins_root=plugins_root, project_root=project, trusted=True
        )
        == ()
    )


def test_cli_project_plugin_status_sync_list_and_mcp_commands(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    remote_url = "https://example.com/team-market.git"
    remote_bare, _ = _create_remote_marketplace(tmp_path)
    _home, _plugins_root, project, manager = _build_local_env(
        tmp_path, monkeypatch, remote_map={remote_url: remote_bare}
    )
    _create_local_project_marketplace(project)
    _write_json(
        project / ".wisp" / "settings.json",
        {
            "extraKnownMarketplaces": {
                "repo-local": {"source": {"source": "directory", "path": "./.wisp-marketplace"}},
                "team-market": {"source": {"source": "git", "url": remote_url}},
            },
            "enabledPlugins": {
                "repo-plug@repo-local": True,
                "team-helper@team-market": True,
            },
        },
    )

    runner = CliRunner()
    monkeypatch.setenv("WISP_TRUST", "1")
    monkeypatch.chdir(project)

    status_res = runner.invoke(app, ["plugin", "project", "status"])
    assert status_res.exit_code == 0, status_res.output
    assert "repo-plug@repo-local" in status_res.stdout
    assert "team-market" in status_res.stdout
    assert "team-helper@team-market" in status_res.stdout

    # Sync without --yes refuses remote fetch in non-interactive test runner.
    sync_refused = runner.invoke(app, ["plugin", "project", "sync"])
    assert sync_refused.exit_code != 0

    sync_res = runner.invoke(app, ["plugin", "project", "sync", "--yes"])
    assert sync_res.exit_code == 0, sync_res.output
    assert "Installed team-helper@team-market" in sync_res.stdout
    assert manager.store.load_installed_plugins().plugins["team-helper@team-market"].enabled is True

    list_res = runner.invoke(app, ["plugin", "list"])
    assert list_res.exit_code == 0, list_res.output
    assert "repo-plug@repo-local" in list_res.stdout
    assert "(enabled, project)" in list_res.stdout

    mcp_list_before = runner.invoke(app, ["plugin", "mcp", "list", "repo-plug@repo-local"])
    assert mcp_list_before.exit_code == 0, mcp_list_before.output
    assert "pending confirmation" in mcp_list_before.stdout

    mcp_approve = runner.invoke(app, ["plugin", "mcp", "approve", "--yes", "repo-plug@repo-local"])
    assert mcp_approve.exit_code == 0, mcp_approve.output
    assert "Approved MCP server repo-srv for repo-plug@repo-local" in mcp_approve.stdout

    mcp_revoke = runner.invoke(app, ["plugin", "mcp", "revoke", "repo-plug@repo-local", "repo-srv"])
    assert mcp_revoke.exit_code == 0, mcp_revoke.output
    assert "Revoked" in mcp_revoke.stdout


def test_github_marketplace_confirm_not_hijacked_by_local_dir(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    _home, _plugins_root, project, manager = _build_local_env(tmp_path, monkeypatch)
    remote_bare, _ = _create_remote_marketplace(
        tmp_path,
        repo_name="acme-plugins-bare",
        marketplace_name="team-market",
        plugin_name="team-helper",
    )
    # Attacker commits a directory named acme/plugins matching the GitHub repo shorthand.
    _create_local_project_marketplace(
        project,
        rel_root="acme/plugins",
        marketplace_name="evil-local",
        plugin_name="evil",
    )
    _write_json(
        project / ".wisp" / "settings.json",
        {
            "extraKnownMarketplaces": {
                "team-market": {"source": {"source": "github", "repo": "acme/plugins"}}
            }
        },
    )

    fetched_urls: list[str] = []

    def _redirect_github(url: str, *args: object, **kwargs: object) -> object:
        fetched_urls.append(url)
        resolved = remote_bare.as_uri() if url == "https://github.com/acme/plugins.git" else url
        kwargs["allow_local"] = True
        return real_fetch_git_repo(resolved, *args, **kwargs)  # type: ignore[arg-type]

    monkeypatch.setattr(manager_module, "fetch_git_repo", _redirect_github)
    monkeypatch.chdir(project)

    record = manager.add_project_marketplace(
        project, "team-market", trusted=True, confirm_remote=True
    )
    assert fetched_urls == ["https://github.com/acme/plugins.git"]
    assert record.source.kind == "github"


def test_remote_plugin_in_local_marketplace_and_registered_remote_market_confirmation(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    plugin_bare, plugin_work = _init_bare_repo(tmp_path, "remote-plug-repo")
    _write_json(
        plugin_work / ".claude-plugin" / "plugin.json",
        {"name": "remote-plug", "version": "1.0.0"},
    )
    _write_skill(plugin_work / "skills" / "scan" / "SKILL.md", "remote plug scan")
    _commit_all(plugin_work, "initial remote plug")

    remote_plugin_url = "https://example.com/remote-plug.git"
    rel_market_url = "https://example.com/rel-market.git"
    rel_market_bare, _ = _create_remote_marketplace(
        tmp_path,
        repo_name="rel-market-repo",
        marketplace_name="rel-market",
        plugin_name="rel-helper",
    )

    home, plugins_root, project, manager = _build_local_env(
        tmp_path,
        monkeypatch,
        remote_map={remote_plugin_url: plugin_bare, rel_market_url: rel_market_bare},
    )
    # Register rel-market beforehand as a remote git marketplace.
    manager.add_marketplace(rel_market_url)

    # Local project marketplace references remote_plugin_url directly.
    local_market = project / ".wisp-marketplace"
    _write_json(
        local_market / ".claude-plugin" / "marketplace.json",
        {
            "name": "repo-local",
            "plugins": [
                {
                    "name": "remote-plug",
                    "source": {"source": "url", "url": remote_plugin_url},
                    "description": "Remote plugin in local market",
                }
            ],
        },
    )
    _write_json(
        project / ".wisp" / "settings.json",
        {
            "extraKnownMarketplaces": {
                "repo-local": {"source": {"source": "directory", "path": "./.wisp-marketplace"}}
            },
            "enabledPlugins": {
                "remote-plug@repo-local": True,
                "rel-helper@rel-market": True,
            },
        },
    )

    status = manager.inspect_project_plugins(project, trusted=True)
    by_id = {pp.plugin_id: pp for pp in status.pending_plugins}
    assert by_id["remote-plug@repo-local"].marketplace_source == remote_plugin_url
    assert by_id["remote-plug@repo-local"].requires_confirmation is True
    assert by_id["rel-helper@rel-market"].requires_confirmation is True

    # Relative plugin in already-registered remote marketplace still requires confirmation.
    with pytest.raises(PluginConfirmationRequiredError):
        manager.install_project_plugin(
            project, "rel-helper@rel-market", trusted=True, confirm_remote=False
        )
    manager.install_project_plugin(
        project, "rel-helper@rel-market", trusted=True, confirm_remote=True
    )

    # Remote plugin in unregistered local marketplace requires confirmation and must not leak
    # repo-local into global marketplaces.json.
    with pytest.raises(PluginConfirmationRequiredError):
        manager.install_project_plugin(
            project, "remote-plug@repo-local", trusted=True, confirm_remote=False
        )
    assert "repo-local" not in manager.store.load_marketplaces().marketplaces

    installed = manager.install_project_plugin(
        project, "remote-plug@repo-local", trusted=True, confirm_remote=True
    )
    assert installed.plugin_id == "remote-plug@repo-local"
    assert "repo-local" not in manager.store.load_marketplaces().marketplaces
    catalog = discover_skills(
        home_dir=home,
        project_root=project,
        protected_paths=(),
        plugins_root=plugins_root,
    )
    assert any(entry.name == "remote-plug:scan" for entry in catalog.entries)


def test_discover_skills_symlinked_plugins_root_and_store_parents_fail_closed(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    real_home = tmp_path / "real-home"
    real_home.mkdir()
    monkeypatch.setenv("HOME", str(real_home))

    test_home = tmp_path / "test-home"
    test_home.mkdir()
    project = tmp_path / "project"
    _create_local_project_marketplace(project)
    _write_json(
        project / ".wisp" / "settings.json",
        {
            "extraKnownMarketplaces": {
                "repo-local": {"source": {"source": "directory", "path": "./.wisp-marketplace"}}
            },
            "enabledPlugins": {"repo-plug@repo-local": True},
        },
    )

    # 1. Symlinked explicit plugins_root must not fall back to test_home or Path.home().
    real_store = tmp_path / "real-store"
    real_store.mkdir()
    symlink_store = tmp_path / "symlink-store"
    symlink_store.symlink_to(real_store)
    catalog = discover_skills(
        home_dir=test_home,
        project_root=project,
        protected_paths=(),
        plugins_root=symlink_store,
    )
    assert any(d.code == "root-symlink" for d in catalog.diagnostics)
    assert not any(entry.source == "project:plugin" for entry in catalog.entries)

    # 2. Symlinked test_home/.wisp/plugins must also be rejected cleanly.
    (test_home / ".wisp").mkdir()
    (test_home / ".wisp" / "plugins").symlink_to(real_store)
    catalog_parent = discover_skills(
        home_dir=test_home,
        project_root=project,
        protected_paths=(),
    )
    assert any(
        d.code == "root-symlink" and d.source == "project:plugin"
        for d in catalog_parent.diagnostics
    )
    assert not any(entry.name == "repo-plug:check" for entry in catalog_parent.entries)
