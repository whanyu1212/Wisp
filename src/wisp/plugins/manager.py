"""Lifecycle orchestration for plugin marketplaces and installed plugins."""

from __future__ import annotations

import os
import shutil
from collections.abc import Iterator
from contextlib import contextmanager
from datetime import UTC, datetime
from pathlib import Path

from wisp.config.mcp_servers import McpSettingsError, load_user_mcp_servers
from wisp.plugins.fetch import (
    fetch_git_repo,
    materialize_into_parent,
    parse_marketplace_source,
)
from wisp.plugins.manifests import (
    inventory_plugin,
    is_link_like,
    load_marketplace_manifest,
    resolve_contained_path,
    validate_plugin_identifier,
)
from wisp.plugins.mcp import (
    discover_plugin_mcp_servers,
    inspect_installed_plugin_mcp_servers,
)
from wisp.plugins.models import (
    DEFAULT_GIT_TIMEOUT_SECONDS,
    InstalledPluginRecord,
    InstalledPluginsRegistry,
    MarketplaceManifest,
    MarketplacePluginEntry,
    MarketplaceRecord,
    MarketplaceSourceSpec,
    MarketplacesRegistry,
    PluginDiagnostic,
    PluginManifest,
    PluginMcpLaunchFingerprint,
    PluginMcpServerApproval,
    PluginNotFoundError,
    PluginSecurityError,
    PluginValidationError,
)
from wisp.plugins.store import PluginStore, ensure_private_directory


class PluginManager:
    """High-level manager for marketplace registration and plugin installation."""

    def __init__(
        self,
        *,
        plugins_root: Path | None = None,
        home_dir: Path | None = None,
        git_timeout_seconds: float = DEFAULT_GIT_TIMEOUT_SECONDS,
    ) -> None:
        self._home_dir = home_dir
        self.store = PluginStore(root=plugins_root, home_dir=home_dir)
        self.git_timeout_seconds = git_timeout_seconds

    def add_marketplace(
        self,
        source: str,
        *,
        name: str | None = None,
        ref: str | None = None,
        base_dir: Path | None = None,
    ) -> MarketplaceRecord:
        """Fetch, validate, materialize, and register a plugin marketplace."""

        source_spec = parse_marketplace_source(source, ref=ref, base_dir=base_dir)
        name_override = (
            validate_plugin_identifier(name, kind="marketplace") if name is not None else None
        )

        with self._fetch_marketplace_tree(source_spec) as (
            source_dir,
            immutable_git_sha,
            manifest,
        ):
            resolved_name = name_override or manifest.name
            with self.store.transaction_lock():
                registry = self.store.load_marketplaces()
                if any(
                    existing_name.lower() == resolved_name.lower()
                    for existing_name in registry.marketplaces
                ):
                    raise PluginValidationError(
                        f"Marketplace {resolved_name!r} is already registered"
                    )

                parent_dir = self.store.marketplaces_dir / resolved_name
                snapshot_dir, _, _, _, _, existed = materialize_into_parent(
                    source_dir,
                    parent_dir,
                    fixed_rev=immutable_git_sha,
                )
                try:
                    materialized_manifest = load_marketplace_manifest(snapshot_dir)
                    now = _utc_now_iso()
                    record = MarketplaceRecord(
                        name=resolved_name,
                        source=source_spec,
                        commit_sha=immutable_git_sha,
                        materialized_path=str(snapshot_dir),
                        manifest_path=materialized_manifest.manifest_path,
                        added_at=now,
                        updated_at=now,
                    )
                    updated_map = dict(registry.marketplaces)
                    updated_map[resolved_name] = record
                    self.store.save_marketplaces(MarketplacesRegistry(marketplaces=updated_map))
                    return record
                except BaseException:
                    if not existed:
                        self._remove_dir_within(snapshot_dir, root=self.store.marketplaces_dir)
                        self._prune_empty_dir(
                            snapshot_dir.parent, stop_at=self.store.marketplaces_dir
                        )
                    raise

    def list_marketplaces(self) -> tuple[MarketplaceRecord, ...]:
        """Return registered marketplaces sorted by name."""

        registry = self.store.load_marketplaces()
        return tuple(registry.marketplaces[key] for key in sorted(registry.marketplaces))

    def get_marketplace(self, name: str) -> MarketplaceRecord:
        """Return a registered marketplace record by name."""

        safe_name = validate_plugin_identifier(name, kind="marketplace")
        registry = self.store.load_marketplaces()
        record = registry.marketplaces.get(safe_name)
        if record is None:
            raise PluginNotFoundError(f"Marketplace {safe_name!r} is not registered")
        return record

    def get_marketplace_manifest(self, name: str) -> MarketplaceManifest:
        """Load and return the materialized manifest for marketplace ``name``."""

        record = self.get_marketplace(name)
        return load_marketplace_manifest(Path(record.materialized_path))

    def update_marketplace(self, name: str) -> MarketplaceRecord:
        """Re-fetch and materialize the latest revision for marketplace ``name``."""

        existing = self.get_marketplace(name)
        with self._fetch_marketplace_tree(existing.source) as (
            source_dir,
            immutable_git_sha,
            _,
        ):
            with self.store.transaction_lock():
                registry = self.store.load_marketplaces()
                current = registry.marketplaces.get(existing.name)
                if current is None:
                    raise PluginNotFoundError(f"Marketplace {existing.name!r} is not registered")

                parent_dir = self.store.marketplaces_dir / current.name
                snapshot_dir, _, _, _, _, existed = materialize_into_parent(
                    source_dir,
                    parent_dir,
                    fixed_rev=immutable_git_sha,
                )
                try:
                    materialized_manifest = load_marketplace_manifest(snapshot_dir)
                    updated = MarketplaceRecord(
                        name=current.name,
                        source=current.source,
                        commit_sha=immutable_git_sha,
                        materialized_path=str(snapshot_dir),
                        manifest_path=materialized_manifest.manifest_path,
                        added_at=current.added_at,
                        updated_at=_utc_now_iso(),
                    )
                    updated_map = dict(registry.marketplaces)
                    updated_map[current.name] = updated
                    self.store.save_marketplaces(MarketplacesRegistry(marketplaces=updated_map))
                except BaseException:
                    if not existed:
                        self._remove_dir_within(snapshot_dir, root=self.store.marketplaces_dir)
                        self._prune_empty_dir(
                            snapshot_dir.parent, stop_at=self.store.marketplaces_dir
                        )
                    raise

                old_path = Path(current.materialized_path)
                if not _same_fs_path(old_path, snapshot_dir):
                    still_used = any(
                        _same_fs_path(Path(item.materialized_path), old_path)
                        for item in updated_map.values()
                    )
                    if not still_used:
                        self._remove_dir_within(old_path, root=self.store.marketplaces_dir)
                return updated

    def remove_marketplace(self, name: str, *, force: bool = False) -> MarketplaceRecord:
        """Unregister marketplace ``name`` and delete its materialized snapshots."""

        safe_name = validate_plugin_identifier(name, kind="marketplace")
        with self.store.transaction_lock():
            marketplaces = self.store.load_marketplaces()
            record = marketplaces.marketplaces.get(safe_name)
            if record is None:
                raise PluginNotFoundError(f"Marketplace {safe_name!r} is not registered")

            installed = self.store.load_installed_plugins()
            referencing = sorted(
                plugin_id
                for plugin_id, plugin in installed.plugins.items()
                if plugin.marketplace == safe_name
            )
            if referencing and not force:
                raise PluginValidationError(
                    f"Cannot remove marketplace {safe_name!r} while plugins are installed: "
                    + ", ".join(referencing)
                )

            updated_map = dict(marketplaces.marketplaces)
            del updated_map[safe_name]
            self.store.save_marketplaces(MarketplacesRegistry(marketplaces=updated_map))

            self._remove_dir_within(
                self.store.marketplaces_dir / safe_name,
                root=self.store.marketplaces_dir,
            )
            return record

    def parse_plugin_spec(self, spec: str) -> tuple[str, str | None]:
        """Parse ``<plugin>@<marketplace>`` or ``<plugin>`` and validate identifiers."""

        if not isinstance(spec, str) or not spec.strip():
            raise PluginValidationError("Plugin specification must not be empty")
        raw = spec.strip()
        if "@" in raw:
            plugin_raw, marketplace_raw = raw.split("@", 1)
            plugin_name = validate_plugin_identifier(plugin_raw, kind="plugin")
            marketplace_name = validate_plugin_identifier(marketplace_raw, kind="marketplace")
            return plugin_name, marketplace_name
        return validate_plugin_identifier(raw, kind="plugin"), None

    def install_plugin(self, spec: str) -> InstalledPluginRecord:
        """Install a plugin from a registered marketplace into the local cache."""

        plugin_name, marketplace_name = self.parse_plugin_spec(spec)
        marketplace_record, entry = self._resolve_marketplace_entry(plugin_name, marketplace_name)
        plugin_id = f"{plugin_name}@{marketplace_record.name}"

        existing_plugins = self.store.load_installed_plugins().plugins
        if any(key.lower() == plugin_id.lower() for key in existing_plugins):
            raise PluginValidationError(
                f"Plugin {plugin_id!r} is already installed; use update_plugin instead"
            )

        if entry.source.kind == "relative":
            with self.store.transaction_lock():
                locked_market, locked_entry = self._resolve_marketplace_entry(
                    plugin_name, marketplace_record.name
                )
                with self._fetch_plugin_tree(locked_market, locked_entry) as (
                    source_dir,
                    immutable_git_sha,
                ):
                    return self._commit_new_install(
                        plugin_id=plugin_id,
                        plugin_name=plugin_name,
                        marketplace_name=locked_market.name,
                        entry=locked_entry,
                        source_dir=source_dir,
                        fixed_rev=immutable_git_sha,
                        require_marketplace=True,
                    )

        with self._fetch_plugin_tree(marketplace_record, entry) as (
            source_dir,
            immutable_git_sha,
        ):
            with self.store.transaction_lock():
                return self._commit_new_install(
                    plugin_id=plugin_id,
                    plugin_name=plugin_name,
                    marketplace_name=marketplace_record.name,
                    entry=entry,
                    source_dir=source_dir,
                    fixed_rev=immutable_git_sha,
                    require_marketplace=True,
                )

    def uninstall_plugin(self, spec: str, *, purge_data: bool = False) -> InstalledPluginRecord:
        """Uninstall a plugin and remove its cache directory (optionally purging data)."""

        with self.store.transaction_lock():
            registry = self.store.load_installed_plugins()
            plugin_id, record = self._resolve_installed_record(registry, spec)
            updated_map = dict(registry.plugins)
            del updated_map[plugin_id]
            self.store.save_installed_plugins(InstalledPluginsRegistry(plugins=updated_map))

            old_cache = Path(record.cache_path)
            still_used = any(
                _same_fs_path(Path(item.cache_path), old_cache) for item in updated_map.values()
            )
            if not still_used:
                self._remove_dir_within(old_cache, root=self.store.cache_dir)
                self._prune_empty_dir(old_cache.parent, stop_at=self.store.cache_dir)
                self._prune_empty_dir(old_cache.parent.parent, stop_at=self.store.cache_dir)

            if purge_data:
                self._remove_dir_within(Path(record.data_path), root=self.store.data_dir)
            return record

    def set_plugin_enabled(self, spec: str, enabled: bool) -> InstalledPluginRecord:
        """Enable or disable an installed plugin without removing cached files."""

        with self.store.transaction_lock():
            registry = self.store.load_installed_plugins()
            plugin_id, record = self._resolve_installed_record(registry, spec)
            updated_record = record.model_copy(
                update={"enabled": enabled, "updated_at": _utc_now_iso()}
            )
            updated_map = dict(registry.plugins)
            updated_map[plugin_id] = updated_record
            self.store.save_installed_plugins(InstalledPluginsRegistry(plugins=updated_map))
            return updated_record

    def update_plugin(self, spec: str) -> InstalledPluginRecord:
        """Update an installed plugin to the latest revision while preserving state/data."""

        initial_registry = self.store.load_installed_plugins()
        plugin_id, existing = self._resolve_installed_record(initial_registry, spec)

        marketplaces = self.store.load_marketplaces().marketplaces
        if existing.marketplace in marketplaces:
            marketplace_record: MarketplaceRecord | None = self.update_marketplace(
                existing.marketplace
            )
            assert marketplace_record is not None
            manifest = load_marketplace_manifest(Path(marketplace_record.materialized_path))
            entry = next(
                (item for item in manifest.plugins if item.name == existing.name),
                None,
            )
            if entry is None:
                raise PluginNotFoundError(
                    f"Plugin {existing.name!r} is no longer declared in marketplace "
                    f"{existing.marketplace!r}"
                )
        else:
            if existing.source.kind == "relative":
                raise PluginNotFoundError(
                    f"Marketplace {existing.marketplace!r} is no longer registered for "
                    f"relative plugin {plugin_id!r}"
                )
            marketplace_record = None
            entry = existing.marketplace_entry or MarketplacePluginEntry(
                name=existing.name, source=existing.source
            )

        if entry.source.kind == "relative":
            with self.store.transaction_lock():
                assert marketplace_record is not None
                locked_market, locked_entry = self._resolve_marketplace_entry(
                    existing.name, marketplace_record.name
                )
                with self._fetch_plugin_tree(locked_market, locked_entry) as (
                    source_dir,
                    immutable_git_sha,
                ):
                    return self._commit_plugin_update(
                        plugin_id=plugin_id,
                        entry=locked_entry,
                        source_dir=source_dir,
                        fixed_rev=immutable_git_sha,
                    )

        with self._fetch_plugin_tree(marketplace_record, entry) as (
            source_dir,
            immutable_git_sha,
        ):
            with self.store.transaction_lock():
                return self._commit_plugin_update(
                    plugin_id=plugin_id,
                    entry=entry,
                    source_dir=source_dir,
                    fixed_rev=immutable_git_sha,
                )

    def list_installed_plugins(
        self,
        *,
        enabled_only: bool = False,
    ) -> tuple[InstalledPluginRecord, ...]:
        """Return installed plugin records sorted by ``plugin_id``."""

        registry = self.store.load_installed_plugins()
        records = [registry.plugins[key] for key in sorted(registry.plugins)]
        if enabled_only:
            records = [record for record in records if record.enabled]
        return tuple(records)

    def get_installed_plugin(self, spec: str) -> InstalledPluginRecord:
        """Resolve one installed plugin by ``<plugin>@<marketplace>`` or unique name."""

        registry = self.store.load_installed_plugins()
        _, record = self._resolve_installed_record(registry, spec)
        return record

    def approve_plugin_mcp_server(
        self,
        spec: str,
        server_name: str,
        *,
        expected: PluginMcpLaunchFingerprint,
        home_dir: Path | None = None,
    ) -> InstalledPluginRecord:
        """Confirm and record launch approval for one MCP server bundled by ``spec``."""

        resolved_home = home_dir if home_dir is not None else self._home_dir
        with self.store.transaction_lock():
            registry = self.store.load_installed_plugins()
            plugin_id, record = self._resolve_installed_record(registry, spec)
            specs, invalid, _diagnostics = inspect_installed_plugin_mcp_servers(record)
            if server_name in invalid:
                raise PluginValidationError(invalid[server_name])
            parsed = next((item for item in specs if item.server_name == server_name), None)
            if parsed is None:
                raise PluginNotFoundError(
                    f"Plugin {record.plugin_id!r} has no MCP server named {server_name!r}"
                )
            if parsed.launch != expected:
                raise PluginValidationError(
                    f"MCP server {server_name!r} launch settings changed while confirming"
                )
            try:
                user_servers = load_user_mcp_servers(home_dir=resolved_home)
            except McpSettingsError as exc:
                raise PluginValidationError(str(exc)) from None
            if any(user_server.name == server_name for user_server in user_servers):
                raise PluginValidationError(
                    f"MCP server {server_name!r} is already configured in user settings"
                )
            approved_map = dict(record.approved_mcp_servers)
            approved_map[server_name] = PluginMcpServerApproval(
                launch=parsed.launch,
                config_sha256=parsed.config_sha256,
                approved_at=_utc_now_iso(),
            )
            updated_record = record.model_copy(
                update={
                    "approved_mcp_servers": approved_map,
                    "updated_at": _utc_now_iso(),
                }
            )
            updated_plugins = dict(registry.plugins)
            updated_plugins[plugin_id] = updated_record
            self.store.save_installed_plugins(InstalledPluginsRegistry(plugins=updated_plugins))
            return updated_record

    def revoke_plugin_mcp_server(self, spec: str, server_name: str) -> InstalledPluginRecord:
        """Revoke launch approval for one MCP server bundled by ``spec``."""

        with self.store.transaction_lock():
            registry = self.store.load_installed_plugins()
            plugin_id, record = self._resolve_installed_record(registry, spec)
            if server_name not in record.approved_mcp_servers:
                raise PluginNotFoundError(
                    f"MCP server {server_name!r} is not approved for plugin {record.plugin_id!r}"
                )
            approved_map = dict(record.approved_mcp_servers)
            del approved_map[server_name]
            updated_record = record.model_copy(
                update={
                    "approved_mcp_servers": approved_map,
                    "updated_at": _utc_now_iso(),
                }
            )
            updated_plugins = dict(registry.plugins)
            updated_plugins[plugin_id] = updated_record
            self.store.save_installed_plugins(InstalledPluginsRegistry(plugins=updated_plugins))
            return updated_record

    def _commit_new_install(
        self,
        *,
        plugin_id: str,
        plugin_name: str,
        marketplace_name: str,
        entry: MarketplacePluginEntry,
        source_dir: Path,
        fixed_rev: str | None,
        require_marketplace: bool,
    ) -> InstalledPluginRecord:
        if require_marketplace:
            marketplaces = self.store.load_marketplaces().marketplaces
            if marketplace_name not in marketplaces:
                raise PluginNotFoundError(
                    f"Marketplace {marketplace_name!r} is no longer registered"
                )

        installed = self.store.load_installed_plugins()
        if any(key.lower() == plugin_id.lower() for key in installed.plugins):
            raise PluginValidationError(
                f"Plugin {plugin_id!r} is already installed; use update_plugin instead"
            )

        cache_parent = self._plugin_cache_parent(marketplace_name, plugin_name)
        cache_dir, rev, _, _, _, cache_existed = materialize_into_parent(
            source_dir,
            cache_parent,
            fixed_rev=fixed_rev,
            include_digest_in_rev=True,
        )
        data_path = self.store.plugin_data_dir(plugin_name, marketplace_name)
        data_existed = data_path.exists()
        try:
            plugin_manifest, inventory = inventory_plugin(cache_dir, marketplace_entry=entry)
            data_dir = self.store.ensure_plugin_data_dir(plugin_name, marketplace_name)
            now = _utc_now_iso()
            record = InstalledPluginRecord(
                plugin_id=plugin_id,
                name=plugin_name,
                marketplace=marketplace_name,
                version=_pick_metadata(plugin_manifest, entry, "version"),
                description=_pick_metadata(plugin_manifest, entry, "description") or "",
                enabled=True,
                source=entry.source,
                marketplace_entry=entry,
                commit_sha=fixed_rev or rev,
                cache_path=str(cache_dir),
                data_path=str(data_dir),
                inventory=inventory,
                installed_at=now,
                updated_at=now,
            )
            updated_map = dict(installed.plugins)
            updated_map[plugin_id] = record
            self.store.save_installed_plugins(InstalledPluginsRegistry(plugins=updated_map))
            return record
        except BaseException:
            if not cache_existed:
                self._remove_dir_within(cache_dir, root=self.store.cache_dir)
                self._prune_empty_dir(cache_dir.parent, stop_at=self.store.cache_dir)
                self._prune_empty_dir(cache_dir.parent.parent, stop_at=self.store.cache_dir)
            if not data_existed and data_path.exists():
                self._remove_dir_within(data_path, root=self.store.data_dir)
            raise

    def _commit_plugin_update(
        self,
        *,
        plugin_id: str,
        entry: MarketplacePluginEntry,
        source_dir: Path,
        fixed_rev: str | None,
    ) -> InstalledPluginRecord:
        registry = self.store.load_installed_plugins()
        current = registry.plugins.get(plugin_id)
        if current is None:
            raise PluginNotFoundError(f"Plugin {plugin_id!r} is no longer installed")

        cache_parent = self._plugin_cache_parent(current.marketplace, current.name)
        cache_dir, rev, _, _, _, cache_existed = materialize_into_parent(
            source_dir,
            cache_parent,
            fixed_rev=fixed_rev,
            include_digest_in_rev=True,
        )
        try:
            plugin_manifest, inventory = inventory_plugin(cache_dir, marketplace_entry=entry)
            data_dir = self.store.ensure_plugin_data_dir(current.name, current.marketplace)
            updated_specs, _mcp_diagnostics = discover_plugin_mcp_servers(
                cache_dir,
                data_dir=data_dir,
                declared_files=inventory.mcp_config_files,
                inline_mcp=inventory.inline_mcp_servers,
                plugin_id=current.plugin_id,
            )
            specs_by_name = {spec.server_name: spec for spec in updated_specs}
            retained_approvals: dict[str, PluginMcpServerApproval] = {}
            revoked_servers: list[str] = []
            for server_name in sorted(current.approved_mcp_servers):
                prev_approval = current.approved_mcp_servers[server_name]
                candidate = specs_by_name.get(server_name)
                if (
                    candidate is not None
                    and candidate.launch == prev_approval.launch
                    and candidate.config_sha256 == prev_approval.config_sha256
                ):
                    retained_approvals[server_name] = prev_approval
                else:
                    revoked_servers.append(server_name)
            if revoked_servers:
                inventory = inventory.model_copy(
                    update={
                        "diagnostics": (
                            *inventory.diagnostics,
                            PluginDiagnostic(
                                code="mcp-confirmation-required",
                                severity="info",
                                message=(
                                    "Plugin update changed MCP server configuration; "
                                    "re-confirmation required for: " + ", ".join(revoked_servers)
                                ),
                            ),
                        )
                    }
                )
            updated_record = InstalledPluginRecord(
                plugin_id=current.plugin_id,
                name=current.name,
                marketplace=current.marketplace,
                version=_pick_metadata(plugin_manifest, entry, "version"),
                description=_pick_metadata(plugin_manifest, entry, "description") or "",
                enabled=current.enabled,
                source=entry.source,
                marketplace_entry=entry,
                commit_sha=fixed_rev or rev,
                cache_path=str(cache_dir),
                data_path=str(data_dir),
                inventory=inventory,
                approved_mcp_servers=retained_approvals,
                installed_at=current.installed_at,
                updated_at=_utc_now_iso(),
            )
            updated_map = dict(registry.plugins)
            updated_map[plugin_id] = updated_record
            self.store.save_installed_plugins(InstalledPluginsRegistry(plugins=updated_map))
        except BaseException:
            if not cache_existed:
                self._remove_dir_within(cache_dir, root=self.store.cache_dir)
                self._prune_empty_dir(cache_dir.parent, stop_at=self.store.cache_dir)
                self._prune_empty_dir(cache_dir.parent.parent, stop_at=self.store.cache_dir)
            raise

        old_cache = Path(current.cache_path)
        if not _same_fs_path(old_cache, cache_dir):
            still_used = any(
                _same_fs_path(Path(item.cache_path), old_cache) for item in updated_map.values()
            )
            if not still_used:
                self._remove_dir_within(old_cache, root=self.store.cache_dir)
                self._prune_empty_dir(old_cache.parent, stop_at=self.store.cache_dir)
                self._prune_empty_dir(old_cache.parent.parent, stop_at=self.store.cache_dir)
        return updated_record

    def _plugin_cache_parent(self, marketplace: str, plugin: str) -> Path:
        safe_market = validate_plugin_identifier(marketplace, kind="marketplace")
        safe_plugin = validate_plugin_identifier(plugin, kind="plugin")
        ensure_private_directory(self.store.root)
        ensure_private_directory(self.store.cache_dir)
        return self.store.cache_dir / safe_market / safe_plugin

    @contextmanager
    def _fetch_marketplace_tree(
        self,
        source_spec: MarketplaceSourceSpec,
    ) -> Iterator[tuple[Path, str | None, MarketplaceManifest]]:
        if source_spec.kind == "local":
            if source_spec.local_path is None:
                raise PluginValidationError("Local marketplace source is missing local_path")
            local_dir = Path(source_spec.local_path)
            if is_link_like(local_dir):
                raise PluginSecurityError(f"Marketplace path must not be a symlink: {local_dir}")
            if not local_dir.is_dir():
                raise PluginNotFoundError(
                    f"Local marketplace directory does not exist: {local_dir}"
                )
            if _is_bare_git_repo(local_dir) or source_spec.ref is not None:
                with fetch_git_repo(
                    local_dir.as_uri(),
                    ref=source_spec.ref,
                    allow_local=True,
                    timeout=self.git_timeout_seconds,
                ) as (checkout_dir, commit_sha):
                    manifest = load_marketplace_manifest(checkout_dir)
                    yield checkout_dir, commit_sha, manifest
                return
            manifest = load_marketplace_manifest(local_dir)
            yield local_dir, None, manifest
            return

        if source_spec.url is None:
            raise PluginValidationError("Remote marketplace source is missing URL")
        with fetch_git_repo(
            source_spec.url,
            ref=source_spec.ref,
            allow_local=False,
            timeout=self.git_timeout_seconds,
        ) as (checkout_dir, commit_sha):
            manifest = load_marketplace_manifest(checkout_dir)
            yield checkout_dir, commit_sha, manifest

    @contextmanager
    def _fetch_plugin_tree(
        self,
        marketplace_record: MarketplaceRecord | None,
        entry: MarketplacePluginEntry,
    ) -> Iterator[tuple[Path, str | None]]:
        source = entry.source
        if source.kind == "relative":
            if marketplace_record is None:
                raise PluginValidationError(
                    f"Relative plugin {entry.name!r} requires a registered marketplace"
                )
            marketplace_root = Path(marketplace_record.materialized_path)
            target = resolve_contained_path(
                marketplace_root,
                source.path or ".",
                field_name="plugin source",
            )
            if not target.is_dir():
                raise PluginNotFoundError(
                    f"Plugin directory {source.path!r} does not exist in marketplace "
                    f"{marketplace_record.name!r}"
                )
            yield target, marketplace_record.commit_sha
            return

        if source.kind in {"github", "git", "git-subdir"}:
            if source.url is None:
                raise PluginValidationError(f"Plugin {entry.name!r} is missing a repository URL")
            with fetch_git_repo(
                source.url,
                ref=source.ref,
                sha=source.sha,
                subdir=source.subdir,
                allow_local=False,
                timeout=self.git_timeout_seconds,
            ) as (checkout_dir, commit_sha):
                yield checkout_dir, commit_sha
            return

        if source.kind == "local":
            if source.path is None:
                raise PluginValidationError(f"Local plugin {entry.name!r} is missing a path")
            local_dir = Path(source.path)
            if is_link_like(local_dir):
                raise PluginSecurityError(f"Plugin path must not be a symlink: {local_dir}")
            if not local_dir.is_dir():
                raise PluginNotFoundError(f"Plugin directory does not exist: {local_dir}")
            yield local_dir, None
            return

        raise PluginValidationError(f"Unsupported plugin source kind: {source.kind!r}")

    def _resolve_marketplace_entry(
        self,
        plugin_name: str,
        marketplace_name: str | None,
    ) -> tuple[MarketplaceRecord, MarketplacePluginEntry]:
        if marketplace_name is not None:
            record = self.get_marketplace(marketplace_name)
            manifest = load_marketplace_manifest(Path(record.materialized_path))
            for entry in manifest.plugins:
                if entry.name == plugin_name:
                    return record, entry
            raise PluginNotFoundError(
                f"Plugin {plugin_name!r} was not found in marketplace {marketplace_name!r}"
            )

        matches: list[tuple[MarketplaceRecord, MarketplacePluginEntry]] = []
        for record in self.list_marketplaces():
            manifest = load_marketplace_manifest(Path(record.materialized_path))
            for entry in manifest.plugins:
                if entry.name == plugin_name:
                    matches.append((record, entry))
        if not matches:
            raise PluginNotFoundError(
                f"Plugin {plugin_name!r} was not found in any registered marketplace"
            )
        if len(matches) > 1:
            candidates = ", ".join(f"{plugin_name}@{rec.name}" for rec, _ in matches)
            raise PluginValidationError(
                f"Plugin {plugin_name!r} exists in multiple marketplaces; "
                f"specify one of: {candidates}"
            )
        return matches[0]

    def _resolve_installed_record(
        self,
        registry: InstalledPluginsRegistry,
        spec: str,
    ) -> tuple[str, InstalledPluginRecord]:
        plugin_name, marketplace_name = self.parse_plugin_spec(spec)
        if marketplace_name is not None:
            plugin_id = f"{plugin_name}@{marketplace_name}"
            record = registry.plugins.get(plugin_id)
            if record is None:
                raise PluginNotFoundError(f"Plugin {plugin_id!r} is not installed")
            return plugin_id, record

        matches = [
            (plugin_id, record)
            for plugin_id, record in sorted(registry.plugins.items())
            if record.name == plugin_name
        ]
        if not matches:
            raise PluginNotFoundError(f"Plugin {plugin_name!r} is not installed")
        if len(matches) > 1:
            candidates = ", ".join(plugin_id for plugin_id, _ in matches)
            raise PluginValidationError(
                f"Multiple installed plugins match {plugin_name!r}; specify one of: {candidates}"
            )
        return matches[0]

    def _remove_dir_within(self, target: Path, *, root: Path) -> None:
        if not target.exists() and not is_link_like(target):
            return
        if is_link_like(target):
            raise PluginSecurityError(f"Refusing to remove symlink directory: {target}")
        resolved_root = root.resolve(strict=False)
        resolved_target = target.resolve(strict=False)
        if resolved_target == resolved_root or not resolved_target.is_relative_to(resolved_root):
            raise PluginSecurityError(
                f"Refusing to delete path outside {resolved_root}: {resolved_target}"
            )
        shutil.rmtree(resolved_target)

    def _prune_empty_dir(self, target: Path, *, stop_at: Path) -> None:
        resolved_stop = stop_at.resolve(strict=False)
        resolved_target = target.resolve(strict=False)
        if resolved_target == resolved_stop or not resolved_target.is_relative_to(resolved_stop):
            return
        try:
            target.rmdir()
        except OSError:
            pass


def _is_bare_git_repo(path: Path) -> bool:
    return (
        (path / "HEAD").is_file() and (path / "objects").is_dir() and not (path / ".git").exists()
    )


def _same_fs_path(left: Path, right: Path) -> bool:
    return os.path.normcase(os.path.abspath(str(left))) == os.path.normcase(
        os.path.abspath(str(right))
    )


def _pick_metadata(
    manifest: PluginManifest | None,
    entry: MarketplacePluginEntry,
    attr: str,
) -> str | None:
    if manifest is not None:
        value = getattr(manifest, attr)
        if value:
            return str(value)
    entry_value = getattr(entry, attr)
    return str(entry_value) if entry_value else None


def _utc_now_iso() -> str:
    return datetime.now(UTC).isoformat()
