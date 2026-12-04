"""Tests for locked, private, atomic persistence in ``wisp.plugins.store``."""

from __future__ import annotations

import json
import os
import stat
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import pytest

from wisp.plugins.models import (
    InstalledPluginRecord,
    InstalledPluginsRegistry,
    MarketplaceRecord,
    MarketplaceSourceSpec,
    MarketplacesRegistry,
    PluginComponentInventory,
    PluginSecurityError,
    PluginSourceSpec,
    PluginStoreError,
)
from wisp.plugins.store import PluginStore


def test_store_round_trip_and_private_permissions(tmp_path: Path) -> None:
    store = PluginStore(root=tmp_path / "plugins")

    market_record = MarketplaceRecord(
        name="beautiful-rust",
        source=MarketplaceSourceSpec(
            kind="github",
            raw="morganlinton/BeautifulRust",
            repo="morganlinton/BeautifulRust",
            url="https://github.com/morganlinton/BeautifulRust.git",
        ),
        commit_sha="a" * 40,
        materialized_path=str(store.marketplace_snapshot_dir("beautiful-rust", "a" * 40)),
        manifest_path=".claude-plugin/marketplace.json",
        added_at="2026-12-04T00:00:00+00:00",
        updated_at="2026-12-04T00:00:00+00:00",
    )
    store.save_marketplaces(MarketplacesRegistry(marketplaces={"beautiful-rust": market_record}))

    plugin_record = InstalledPluginRecord(
        plugin_id="rust-core@beautiful-rust",
        name="rust-core",
        marketplace="beautiful-rust",
        version="1.0.0",
        description="Core Rust skills",
        enabled=True,
        source=PluginSourceSpec(kind="relative", path="plugins/rust-core"),
        commit_sha="a" * 40,
        cache_path=str(store.plugin_cache_dir("beautiful-rust", "rust-core", "a" * 40)),
        data_path=str(store.ensure_plugin_data_dir("rust-core", "beautiful-rust")),
        inventory=PluginComponentInventory(skills=("skills/async",)),
        installed_at="2026-12-04T00:00:00+00:00",
        updated_at="2026-12-04T00:00:00+00:00",
    )
    store.save_installed_plugins(
        InstalledPluginsRegistry(plugins={"rust-core@beautiful-rust": plugin_record})
    )

    loaded_markets = store.load_marketplaces()
    loaded_plugins = store.load_installed_plugins()
    assert loaded_markets.marketplaces["beautiful-rust"] == market_record
    assert loaded_plugins.plugins["rust-core@beautiful-rust"] == plugin_record

    if os.name == "posix":
        assert stat.S_IMODE(store.root.stat().st_mode) == 0o700
        assert stat.S_IMODE(store.marketplaces_path.stat().st_mode) == 0o600
        assert stat.S_IMODE(store.installed_path.stat().st_mode) == 0o600


def test_corrupted_or_invalid_registry_raises_without_clobbering(tmp_path: Path) -> None:
    store = PluginStore(root=tmp_path / "plugins")
    store.root.mkdir(mode=0o700)
    store.marketplaces_path.write_text("{broken json", encoding="utf-8")

    with pytest.raises(PluginStoreError, match="Corrupted JSON"):
        store.load_marketplaces()
    assert store.marketplaces_path.read_text(encoding="utf-8") == "{broken json"

    store.installed_path.write_text(
        json.dumps({"schema_version": 99, "plugins": {}}),
        encoding="utf-8",
    )
    with pytest.raises(PluginStoreError, match="schema"):
        store.load_installed_plugins()


def test_symlink_and_hardlink_lock_rejected(tmp_path: Path) -> None:
    store = PluginStore(root=tmp_path / "plugins")
    store.root.mkdir(mode=0o700)

    target = tmp_path / "decoy.lock"
    target.write_text("", encoding="utf-8")
    store.lock_path.symlink_to(target)
    with pytest.raises(PluginSecurityError, match="not a regular file"):
        with store.transaction_lock():
            pass

    store.lock_path.unlink()
    os.link(target, store.lock_path)
    with pytest.raises(PluginSecurityError, match="hard links"):
        with store.transaction_lock():
            pass


def test_concurrent_thread_updates_preserve_all_entries(tmp_path: Path) -> None:
    store = PluginStore(root=tmp_path / "plugins")

    def _add_one(idx: int) -> None:
        name = f"market-{idx:02d}"
        record = MarketplaceRecord(
            name=name,
            source=MarketplaceSourceSpec(
                kind="local", raw=f"/tmp/{name}", local_path=f"/tmp/{name}"
            ),
            commit_sha=None,
            materialized_path=f"/tmp/{name}",
            manifest_path=".claude-plugin/marketplace.json",
            added_at="2026-12-04T00:00:00+00:00",
            updated_at="2026-12-04T00:00:00+00:00",
        )

        def _mutate(reg: MarketplacesRegistry) -> MarketplacesRegistry:
            updated = dict(reg.marketplaces)
            updated[name] = record
            return MarketplacesRegistry(marketplaces=updated)

        store.update_marketplaces(_mutate)

    with ThreadPoolExecutor(max_workers=8) as pool:
        list(pool.map(_add_one, range(24)))

    final = store.load_marketplaces()
    assert sorted(final.marketplaces) == [f"market-{idx:02d}" for idx in range(24)]


def test_concurrent_process_updates_preserve_all_entries(tmp_path: Path) -> None:
    root = tmp_path / "plugins"
    worker_code = """
import sys
from pathlib import Path
from wisp.plugins.models import MarketplaceRecord, MarketplaceSourceSpec, MarketplacesRegistry
from wisp.plugins.store import PluginStore

root = Path(sys.argv[1])
idx = int(sys.argv[2])
name = f"proc-{idx:02d}"
store = PluginStore(root=root)
record = MarketplaceRecord(
    name=name,
    source=MarketplaceSourceSpec(kind="local", raw=f"/tmp/{name}", local_path=f"/tmp/{name}"),
    commit_sha=None,
    materialized_path=f"/tmp/{name}",
    manifest_path=".claude-plugin/marketplace.json",
    added_at="2026-12-04T00:00:00+00:00",
    updated_at="2026-12-04T00:00:00+00:00",
)

def mutate(reg):
    updated = dict(reg.marketplaces)
    updated[name] = record
    return MarketplacesRegistry(marketplaces=updated)

store.update_marketplaces(mutate)
"""
    procs = [
        subprocess.Popen([sys.executable, "-c", worker_code, str(root), str(idx)])
        for idx in range(6)
    ]
    for proc in procs:
        assert proc.wait(timeout=15) == 0

    final = PluginStore(root=root).load_marketplaces()
    assert sorted(final.marketplaces) == [f"proc-{idx:02d}" for idx in range(6)]


def test_store_wraps_os_errors_into_plugin_store_error(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    store = PluginStore(root=tmp_path / "plugins")

    def _fail_replace(src: object, dst: object) -> None:
        raise OSError("disk full")

    monkeypatch.setattr(os, "replace", _fail_replace)
    with pytest.raises(PluginStoreError, match="disk full"):
        store.save_marketplaces(MarketplacesRegistry())

    def _fail_open(*args: object, **kwargs: object) -> int:
        raise OSError("permission denied")

    monkeypatch.setattr(os, "open", _fail_open)
    with pytest.raises(PluginStoreError, match="Could not open plugin lock"):
        with store.transaction_lock():
            pass


def test_save_registry_rejects_oversized_payload_without_clobbering(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    import wisp.plugins.store as store_module

    store = PluginStore(root=tmp_path / "plugins")
    initial = MarketplacesRegistry()
    store.save_marketplaces(initial)
    before_text = store.marketplaces_path.read_text(encoding="utf-8")

    monkeypatch.setattr(store_module, "MAX_REGISTRY_BYTES", 64)
    record = MarketplaceRecord(
        name="oversized-market",
        source=MarketplaceSourceSpec(kind="local", raw="/tmp/m", local_path="/tmp/m"),
        commit_sha=None,
        materialized_path="/tmp/m",
        manifest_path=".claude-plugin/marketplace.json",
        added_at="2026-12-04T00:00:00+00:00",
        updated_at="2026-12-04T00:00:00+00:00",
    )
    with pytest.raises(PluginStoreError, match="maximum size"):
        store.save_marketplaces(MarketplacesRegistry(marketplaces={"oversized-market": record}))

    assert store.marketplaces_path.read_text(encoding="utf-8") == before_text
