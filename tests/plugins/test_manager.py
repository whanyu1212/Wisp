"""End-to-end offline lifecycle tests for ``PluginManager``."""

from __future__ import annotations

import json
import os
import subprocess
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path

import pytest

import wisp.plugins.manager as manager_module
from wisp.plugins.fetch import fetch_git_repo as real_fetch_git_repo
from wisp.plugins.manager import PluginManager
from wisp.plugins.models import (
    PluginNotFoundError,
    PluginSecurityError,
    PluginStoreError,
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


def test_marketplace_and_plugin_full_lifecycle(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    # Set up a multi-skill marketplace bare repo (like BeautifulRust) + one remote plugin repo.
    market_bare, market_work = _init_bare_repo(tmp_path, "beautiful-rust-market")
    remote_bare, remote_work = _init_bare_repo(tmp_path, "remote-plugin")

    _write_json(
        remote_work / ".claude-plugin" / "plugin.json",
        {"name": "remote-tool", "version": "0.1.0", "description": "Remote MCP plugin"},
    )
    _write_json(
        remote_work / ".mcp.json",
        {"mcpServers": {"rust-docs": {"command": "${CLAUDE_PLUGIN_ROOT}/bin/server"}}},
    )
    remote_sha = _commit_all(remote_work, "initial remote plugin")

    _write_json(
        market_work / ".claude-plugin" / "marketplace.json",
        {
            "name": "beautiful-rust",
            "metadata": {"pluginRoot": "plugins"},
            "plugins": [
                {
                    "name": "beautiful-rust",
                    "source": "./beautiful-rust",
                    "description": "Idiomatic Rust skills",
                },
                {
                    "name": "remote-tool",
                    "source": {
                        "source": "github",
                        "repo": "acme/remote-tool",
                    },
                },
            ],
        },
    )
    plugin_dir = market_work / "plugins" / "beautiful-rust"
    _write_json(
        plugin_dir / ".claude-plugin" / "plugin.json",
        {"name": "beautiful-rust", "version": "1.0.0"},
    )
    (plugin_dir / "skills" / "ownership").mkdir(parents=True)
    (plugin_dir / "skills" / "ownership" / "SKILL.md").write_text("# ownership\n", encoding="utf-8")
    (plugin_dir / "skills" / "async").mkdir(parents=True)
    (plugin_dir / "skills" / "async" / "SKILL.md").write_text("# async\n", encoding="utf-8")
    (plugin_dir / "commands").mkdir()
    (plugin_dir / "commands" / "audit.md").write_text("Audit $ARGUMENTS\n", encoding="utf-8")
    _write_json(plugin_dir / "hooks" / "hooks.json", {"PreToolUse": []})
    market_sha_v1 = _commit_all(market_work, "v1")

    url_map = {
        "https://github.com/acme/remote-tool.git": remote_bare.as_uri(),
    }

    @contextmanager
    def _fake_fetch(
        url: str,
        *,
        ref: str | None = None,
        sha: str | None = None,
        subdir: str | None = None,
        allow_local: bool = False,
        timeout: float = 60.0,
    ) -> Iterator[tuple[Path, str]]:
        mapped = url_map.get(url, url)
        with real_fetch_git_repo(
            mapped,
            ref=ref,
            sha=sha,
            subdir=subdir,
            allow_local=allow_local or (url in url_map),
            timeout=timeout,
        ) as result:
            yield result

    monkeypatch.setattr(manager_module, "fetch_git_repo", _fake_fetch)

    manager = PluginManager(plugins_root=tmp_path / "wisp-plugins")

    added_market = manager.add_marketplace(str(market_bare))
    assert added_market.name == "beautiful-rust"
    assert added_market.commit_sha == market_sha_v1
    assert [m.name for m in manager.list_marketplaces()] == ["beautiful-rust"]

    installed = manager.install_plugin("beautiful-rust")
    assert installed.plugin_id == "beautiful-rust@beautiful-rust"
    assert installed.commit_sha == market_sha_v1
    assert installed.enabled is True
    assert installed.inventory.skills == ("skills/async", "skills/ownership")
    assert installed.inventory.commands == ("commands/audit.md",)
    assert installed.inventory.unsupported_hooks == ("hooks/hooks.json",)
    assert Path(installed.cache_path).is_dir()
    assert Path(installed.data_path).is_dir()

    # Write persistent plugin data and toggle disabled before updating.
    state_file = Path(installed.data_path) / "state.txt"
    state_file.write_text("keep-me", encoding="utf-8")
    disabled = manager.set_plugin_enabled("beautiful-rust", False)
    assert disabled.enabled is False

    # Install remote github-sourced plugin too.
    installed_remote = manager.install_plugin("remote-tool@beautiful-rust")
    assert installed_remote.commit_sha == remote_sha
    assert installed_remote.inventory.mcp_server_names == ("rust-docs",)
    assert [d.code for d in installed_remote.inventory.diagnostics] == ["mcp-confirmation-required"]

    # Push a new commit to the marketplace repo and update the plugin.
    _write_json(
        plugin_dir / ".claude-plugin" / "plugin.json",
        {"name": "beautiful-rust", "version": "1.1.0"},
    )
    (plugin_dir / "skills" / "errors").mkdir(parents=True)
    (plugin_dir / "skills" / "errors" / "SKILL.md").write_text("# errors\n", encoding="utf-8")
    market_sha_v2 = _commit_all(market_work, "v2")

    old_cache_path = Path(installed.cache_path)
    updated = manager.update_plugin("beautiful-rust@beautiful-rust")
    assert updated.version == "1.1.0"
    assert updated.commit_sha == market_sha_v2
    assert updated.enabled is False
    assert updated.inventory.skills == ("skills/async", "skills/errors", "skills/ownership")
    assert state_file.read_text(encoding="utf-8") == "keep-me"
    assert not old_cache_path.exists()
    assert Path(updated.cache_path).is_dir()

    # Marketplace removal is blocked while plugins reference it unless forced.
    with pytest.raises(PluginValidationError, match="Cannot remove marketplace"):
        manager.remove_marketplace("beautiful-rust")

    # Uninstall preserves persistent data by default, removes it when purge_data=True.
    manager.uninstall_plugin("beautiful-rust")
    assert not Path(updated.cache_path).exists()
    assert state_file.exists()

    manager.uninstall_plugin("remote-tool", purge_data=True)
    assert not Path(installed_remote.data_path).exists()

    removed = manager.remove_marketplace("beautiful-rust")
    assert removed.name == "beautiful-rust"
    assert manager.list_marketplaces() == ()


def test_ambiguous_plugin_name_requires_marketplace_qualifier(tmp_path: Path) -> None:
    for market_name in ("alpha-market", "beta-market"):
        root = tmp_path / market_name
        _write_json(
            root / ".claude-plugin" / "marketplace.json",
            {
                "name": market_name,
                "plugins": [{"name": "shared", "source": "./shared"}],
            },
        )
        _write_json(root / "shared" / ".claude-plugin" / "plugin.json", {"name": "shared"})

    manager = PluginManager(plugins_root=tmp_path / "plugins")
    manager.add_marketplace(str(tmp_path / "alpha-market"))
    manager.add_marketplace(str(tmp_path / "beta-market"))

    with pytest.raises(PluginValidationError, match="multiple marketplaces"):
        manager.install_plugin("shared")

    rec = manager.install_plugin("shared@beta-market")
    assert rec.plugin_id == "shared@beta-market"
    assert len(manager.list_installed_plugins(enabled_only=True)) == 1


def test_failed_install_cleans_cache_without_corrupting_registry(tmp_path: Path) -> None:
    market_dir = tmp_path / "broken-market"
    _write_json(
        market_dir / ".claude-plugin" / "marketplace.json",
        {
            "name": "broken-market",
            "plugins": [
                {"name": "strict-missing", "source": "./strict-missing"},
                {"name": "escape-plugin", "source": "./escape-plugin"},
            ],
        },
    )
    (market_dir / "strict-missing" / "skills" / "s").mkdir(parents=True)
    (market_dir / "strict-missing" / "skills" / "s" / "SKILL.md").write_text(
        "# s", encoding="utf-8"
    )

    _write_json(
        market_dir / "escape-plugin" / ".claude-plugin" / "plugin.json",
        {"name": "escape-plugin", "skills": ["../outside"]},
    )

    manager = PluginManager(plugins_root=tmp_path / "plugins")
    manager.add_marketplace(str(market_dir))

    with pytest.raises(PluginValidationError, match="missing required"):
        manager.install_plugin("strict-missing@broken-market")

    with pytest.raises(PluginSecurityError, match="path traversal"):
        manager.install_plugin("escape-plugin@broken-market")

    assert manager.list_installed_plugins() == ()
    cache_dir = manager.store.cache_dir
    if cache_dir.exists():
        assert not any(cache_dir.rglob("strict-missing"))
        assert not any(cache_dir.rglob("escape-plugin"))


def test_missing_marketplace_or_plugin_raises_not_found(tmp_path: Path) -> None:
    manager = PluginManager(plugins_root=tmp_path / "plugins")

    with pytest.raises(PluginNotFoundError):
        manager.get_marketplace("missing")

    with pytest.raises(PluginNotFoundError):
        manager.install_plugin("missing@missing")


def test_local_marketplace_update_and_forced_remove(tmp_path: Path) -> None:
    market_dir = tmp_path / "local-market"
    _write_json(
        market_dir / ".claude-plugin" / "marketplace.json",
        {
            "name": "local-market",
            "plugins": [{"name": "demo", "source": "./demo"}],
        },
    )
    _write_json(
        market_dir / "demo" / ".claude-plugin" / "plugin.json",
        {"name": "demo", "version": "0.1.0"},
    )

    manager = PluginManager(plugins_root=tmp_path / "plugins")
    added = manager.add_marketplace(str(market_dir))
    assert Path(added.materialized_path).name.startswith("local-")

    installed = manager.install_plugin("demo@local-market")
    assert installed.version == "0.1.0"

    # Update local marketplace directory and refresh snapshot.
    _write_json(
        market_dir / "demo" / ".claude-plugin" / "plugin.json",
        {"name": "demo", "version": "0.2.0"},
    )
    refreshed = manager.update_marketplace("local-market")
    assert refreshed.materialized_path != added.materialized_path
    assert not Path(added.materialized_path).exists()

    removed = manager.remove_marketplace("local-market", force=True)
    assert removed.name == "local-market"
    assert manager.list_marketplaces() == ()


def test_local_git_working_tree_update_refreshes_cache(tmp_path: Path) -> None:
    _, market_work = _init_bare_repo(tmp_path, "wt-market")
    _write_json(
        market_work / ".claude-plugin" / "marketplace.json",
        {
            "name": "wt-market",
            "plugins": [{"name": "live-plugin", "source": "./live-plugin"}],
        },
    )
    plugin_dir = market_work / "live-plugin"
    _write_json(
        plugin_dir / ".claude-plugin" / "plugin.json",
        {"name": "live-plugin", "version": "1.0.0"},
    )
    (plugin_dir / "skills" / "one").mkdir(parents=True)
    (plugin_dir / "skills" / "one" / "SKILL.md").write_text("# one\n", encoding="utf-8")
    _commit_all(market_work, "initial commit")

    manager = PluginManager(plugins_root=tmp_path / "plugins")
    added = manager.add_marketplace(str(market_work))
    assert added.commit_sha is None

    installed = manager.install_plugin("live-plugin@wt-market")
    assert installed.inventory.skills == ("skills/one",)

    # Edit the local working tree WITHOUT making a new git commit.
    _write_json(
        plugin_dir / ".claude-plugin" / "plugin.json",
        {"name": "live-plugin", "version": "1.0.1"},
    )
    (plugin_dir / "skills" / "two").mkdir(parents=True)
    (plugin_dir / "skills" / "two" / "SKILL.md").write_text("# two\n", encoding="utf-8")

    updated = manager.update_plugin("live-plugin@wt-market")
    assert updated.version == "1.0.1"
    assert updated.cache_path != installed.cache_path
    assert updated.inventory.skills == ("skills/one", "skills/two")
    assert not Path(installed.cache_path).exists()


def test_add_marketplace_rejects_symlink_empty_name_and_case_collision(tmp_path: Path) -> None:
    market_dir = tmp_path / "CaseMarket"
    _write_json(
        market_dir / ".claude-plugin" / "marketplace.json",
        {"name": "CaseMarket", "plugins": []},
    )
    symlink_dir = tmp_path / "link-market"
    symlink_dir.symlink_to(market_dir)

    manager = PluginManager(plugins_root=tmp_path / "plugins")
    with pytest.raises(PluginSecurityError, match="symlink"):
        manager.add_marketplace(str(symlink_dir))

    with pytest.raises(PluginValidationError, match="empty"):
        manager.add_marketplace(str(market_dir), name="")

    manager.add_marketplace(str(market_dir))
    with pytest.raises(PluginValidationError, match="already registered"):
        manager.add_marketplace(str(market_dir), name="casemarket")


def test_concurrent_marketplace_removal_aborts_remote_install_without_orphan(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    remote_bare, remote_work = _init_bare_repo(tmp_path, "race-remote")
    _write_json(
        remote_work / ".claude-plugin" / "plugin.json",
        {"name": "racer", "version": "1.0.0"},
    )
    _commit_all(remote_work, "init")

    market_dir = tmp_path / "race-market"
    _write_json(
        market_dir / ".claude-plugin" / "marketplace.json",
        {
            "name": "race-market",
            "plugins": [
                {
                    "name": "racer",
                    "source": {"source": "url", "url": "https://example.com/racer.git"},
                }
            ],
        },
    )

    manager = PluginManager(plugins_root=tmp_path / "plugins")
    manager.add_marketplace(str(market_dir))

    @contextmanager
    def _fetch_while_removing(
        url: str,
        *,
        ref: str | None = None,
        sha: str | None = None,
        subdir: str | None = None,
        allow_local: bool = False,
        timeout: float = 60.0,
    ) -> Iterator[tuple[Path, str]]:
        manager.remove_marketplace("race-market")
        with real_fetch_git_repo(
            remote_bare.as_uri(),
            ref=ref,
            sha=sha,
            subdir=subdir,
            allow_local=True,
            timeout=timeout,
        ) as result:
            yield result

    monkeypatch.setattr(manager_module, "fetch_git_repo", _fetch_while_removing)

    with pytest.raises(PluginNotFoundError, match="no longer registered"):
        manager.install_plugin("racer@race-market")

    assert manager.list_installed_plugins() == ()
    assert (
        not any(manager.store.cache_dir.rglob("racer"))
        if manager.store.cache_dir.exists()
        else True
    )


def test_update_plugin_preserves_strict_false_after_forced_marketplace_removal(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    remote_bare, remote_work = _init_bare_repo(tmp_path, "strict-false-remote")
    (remote_work / "inline-skill").mkdir()
    (remote_work / "inline-skill" / "SKILL.md").write_text("# v1\n", encoding="utf-8")
    _commit_all(remote_work, "v1")

    market_dir = tmp_path / "sf-market"
    _write_json(
        market_dir / ".claude-plugin" / "marketplace.json",
        {
            "name": "sf-market",
            "plugins": [
                {
                    "name": "inline-remote",
                    "strict": False,
                    "skills": ["inline-skill"],
                    "source": {"source": "url", "url": "https://example.com/inline.git"},
                }
            ],
        },
    )

    @contextmanager
    def _fake_fetch(
        url: str,
        *,
        ref: str | None = None,
        sha: str | None = None,
        subdir: str | None = None,
        allow_local: bool = False,
        timeout: float = 60.0,
    ) -> Iterator[tuple[Path, str]]:
        with real_fetch_git_repo(
            remote_bare.as_uri(),
            ref=ref,
            sha=sha,
            subdir=subdir,
            allow_local=True,
            timeout=timeout,
        ) as result:
            yield result

    monkeypatch.setattr(manager_module, "fetch_git_repo", _fake_fetch)

    manager = PluginManager(plugins_root=tmp_path / "plugins")
    manager.add_marketplace(str(market_dir))
    installed = manager.install_plugin("inline-remote@sf-market")
    assert installed.inventory.skills == ("inline-skill",)

    manager.remove_marketplace("sf-market", force=True)

    (remote_work / "inline-skill" / "SKILL.md").write_text("# v2\n", encoding="utf-8")
    sha_v2 = _commit_all(remote_work, "v2")

    updated = manager.update_plugin("inline-remote@sf-market")
    assert updated.commit_sha == sha_v2
    assert updated.inventory.skills == ("inline-skill",)


def test_registry_save_failure_rolls_back_cache_dir(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    market_dir = tmp_path / "save-fail-market"
    _write_json(
        market_dir / ".claude-plugin" / "marketplace.json",
        {
            "name": "save-fail-market",
            "plugins": [{"name": "demo", "source": "./demo"}],
        },
    )
    _write_json(
        market_dir / "demo" / ".claude-plugin" / "plugin.json",
        {"name": "demo", "version": "1.0.0"},
    )

    manager = PluginManager(plugins_root=tmp_path / "plugins")
    manager.add_marketplace(str(market_dir))

    def _fail_save(_: object) -> None:
        raise PluginStoreError("simulated write failure")

    monkeypatch.setattr(manager.store, "save_installed_plugins", _fail_save)

    with pytest.raises(PluginStoreError, match="simulated write failure"):
        manager.install_plugin("demo@save-fail-market")

    assert (
        not any(manager.store.cache_dir.rglob("demo")) if manager.store.cache_dir.exists() else True
    )
    assert not manager.store.plugin_data_dir("demo", "save-fail-market").exists()


def test_update_plugin_switches_subdir_at_same_pinned_sha(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    mono_bare, mono_work = _init_bare_repo(tmp_path, "monorepo")
    for sub, ver in (("packages/v1", "1.0.0"), ("packages/v2", "2.0.0")):
        pkg = mono_work / sub
        _write_json(
            pkg / ".claude-plugin" / "plugin.json",
            {"name": "mono-plug", "version": ver},
        )
        (pkg / "skills" / f"skill-{ver[0]}").mkdir(parents=True)
        (pkg / "skills" / f"skill-{ver[0]}" / "SKILL.md").write_text(f"# {ver}\n", encoding="utf-8")
    pinned_sha = _commit_all(mono_work, "both subdirs in one commit")

    market_dir = tmp_path / "subdir-switch-market"
    _write_json(
        market_dir / ".claude-plugin" / "marketplace.json",
        {
            "name": "subdir-switch-market",
            "plugins": [
                {
                    "name": "mono-plug",
                    "source": {
                        "source": "git-subdir",
                        "url": "https://example.com/monorepo.git",
                        "path": "packages/v1",
                        "sha": pinned_sha,
                    },
                }
            ],
        },
    )

    @contextmanager
    def _fake_fetch(
        url: str,
        *,
        ref: str | None = None,
        sha: str | None = None,
        subdir: str | None = None,
        allow_local: bool = False,
        timeout: float = 60.0,
    ) -> Iterator[tuple[Path, str]]:
        with real_fetch_git_repo(
            mono_bare.as_uri(),
            ref=ref,
            sha=sha,
            subdir=subdir,
            allow_local=True,
            timeout=timeout,
        ) as result:
            yield result

    monkeypatch.setattr(manager_module, "fetch_git_repo", _fake_fetch)

    manager = PluginManager(plugins_root=tmp_path / "plugins")
    manager.add_marketplace(str(market_dir))

    installed = manager.install_plugin("mono-plug@subdir-switch-market")
    assert installed.commit_sha == pinned_sha
    assert installed.version == "1.0.0"
    assert installed.inventory.skills == ("skills/skill-1",)

    # Switch subdir to packages/v2 while keeping the exact same pinned commit SHA.
    _write_json(
        market_dir / ".claude-plugin" / "marketplace.json",
        {
            "name": "subdir-switch-market",
            "plugins": [
                {
                    "name": "mono-plug",
                    "source": {
                        "source": "git-subdir",
                        "url": "https://example.com/monorepo.git",
                        "path": "packages/v2",
                        "sha": pinned_sha,
                    },
                }
            ],
        },
    )

    updated = manager.update_plugin("mono-plug@subdir-switch-market")
    assert updated.commit_sha == pinned_sha
    assert updated.version == "2.0.0"
    assert updated.inventory.skills == ("skills/skill-2",)
    assert updated.cache_path != installed.cache_path
    assert not Path(installed.cache_path).exists()
