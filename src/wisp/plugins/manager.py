"""Lifecycle orchestration for plugin marketplaces and installed plugins."""

from __future__ import annotations

import os
import shutil
from collections.abc import Iterator, Mapping
from contextlib import contextmanager
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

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
    redact_url_credentials,
    resolve_contained_path,
    validate_plugin_identifier,
)
from wisp.plugins.mcp import (
    discover_plugin_mcp_servers,
    inspect_installed_plugin_mcp_servers,
    inspect_plugin_mcp_servers,
)
from wisp.plugins.models import (
    DEFAULT_GIT_TIMEOUT_SECONDS,
    InstalledPluginRecord,
    InstalledPluginsRegistry,
    MarketplaceManifest,
    MarketplacePluginEntry,
    MarketplaceRecord,
    MarketplaceSourceKind,
    MarketplaceSourceSpec,
    MarketplacesRegistry,
    PendingProjectMarketplace,
    PendingProjectPlugin,
    PluginConfirmationRequiredError,
    PluginDiagnostic,
    PluginError,
    PluginManifest,
    PluginMcpLaunchFingerprint,
    PluginMcpServerApproval,
    PluginNotFoundError,
    PluginSecurityError,
    PluginValidationError,
    ProjectPluginApprovalsRegistry,
    ProjectPluginStatus,
)
from wisp.plugins.project import (
    canonical_project_key,
    load_project_plugin_declarations,
    resolve_project_local_state,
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
        return self._add_marketplace_spec(source_spec, name=name)

    def _add_marketplace_spec(
        self,
        source_spec: MarketplaceSourceSpec,
        *,
        name: str | None = None,
    ) -> MarketplaceRecord:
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

    def inspect_project_plugins(
        self,
        project_root: Path | None,
        *,
        trusted: bool,
    ) -> ProjectPluginStatus:
        """Inspect project-declared marketplaces, local plugins, pending installs, and overrides."""

        if not trusted or project_root is None:
            return ProjectPluginStatus(project_root=project_root, trusted=False)

        declarations = load_project_plugin_declarations(
            project_root,
            trusted=True,
            home_dir=self._home_dir,
        )
        marketplaces_reg = self.store.load_marketplaces()
        installed_reg = self.store.load_installed_plugins()

        registered_by_key = {
            name.lower(): rec for name, rec in marketplaces_reg.marketplaces.items()
        }
        installed_by_key = {pid.lower(): rec for pid, rec in installed_reg.plugins.items()}
        overrides = declarations.enabled_overrides()

        local_marketplaces, local_plugins, local_diagnostics = resolve_project_local_state(
            declarations,
            store=self.store,
            installed_plugin_ids=installed_reg.plugins.keys(),
            registered_marketplace_names=marketplaces_reg.marketplaces.keys(),
        )
        local_plugin_keys = {item.plugin_id.lower() for item in local_plugins}
        all_diagnostics = [*declarations.diagnostics, *local_diagnostics]

        pending_marketplaces: list[PendingProjectMarketplace] = []
        for market_decl in declarations.marketplaces:
            if market_decl.name.lower() in registered_by_key:
                continue
            if market_decl.source.kind == "local":
                continue
            pending_marketplaces.append(
                PendingProjectMarketplace(
                    name=market_decl.name,
                    source_kind=market_decl.source.kind,
                    source=redact_url_credentials(market_decl.source.raw),
                    ref=market_decl.source.ref,
                    source_file=market_decl.source_file,
                    requires_confirmation=True,
                )
            )

        manifest_by_registered_key: dict[str, MarketplaceManifest | None] = {}
        local_market_by_key = {item.name.lower(): item for item in local_marketplaces}
        pending_plugins: list[PendingProjectPlugin] = []
        for plugin_decl in declarations.plugins:
            if not plugin_decl.enabled:
                continue
            plugin_key = plugin_decl.plugin_id.lower()
            if plugin_key in installed_by_key or plugin_key in local_plugin_keys:
                continue
            market_key = plugin_decl.marketplace.lower()
            reg_market = registered_by_key.get(market_key)
            decl_market = declarations.marketplace_map().get(market_key)
            local_market = local_market_by_key.get(market_key)

            entry_remote = False
            if reg_market is not None:
                if market_key not in manifest_by_registered_key:
                    try:
                        manifest_by_registered_key[market_key] = load_marketplace_manifest(
                            Path(reg_market.materialized_path)
                        )
                    except PluginError:
                        manifest_by_registered_key[market_key] = None
                manifest = manifest_by_registered_key[market_key]
                entry = (
                    next(
                        (
                            item
                            for item in manifest.plugins
                            if item.name.lower() == plugin_decl.name.lower()
                        ),
                        None,
                    )
                    if manifest is not None
                    else None
                )
                entry_remote = entry is None or entry.source.kind != "relative"
                requires_confirmation = reg_market.source.kind != "local" or entry_remote
                if entry is not None and entry.source.kind != "relative":
                    source_kind, source, ref = _pending_remote_plugin_source(entry)
                else:
                    source_kind = reg_market.source.kind
                    source = redact_url_credentials(reg_market.source.raw)
                    ref = reg_market.source.ref
            elif local_market is not None:
                entry = next(
                    (
                        item
                        for item in local_market.manifest.plugins
                        if item.name.lower() == plugin_decl.name.lower()
                    ),
                    None,
                )
                if entry is None:
                    continue
                requires_confirmation = entry.source.kind != "relative"
                if entry.source.kind != "relative":
                    source_kind, source, ref = _pending_remote_plugin_source(entry)
                else:
                    source_kind = local_market.source.kind
                    source = local_market.source.raw
                    ref = local_market.source.ref
            elif decl_market is not None:
                requires_confirmation = decl_market.source.kind != "local"
                source_kind = decl_market.source.kind
                source = redact_url_credentials(decl_market.source.raw)
                ref = decl_market.source.ref
            else:
                all_diagnostics.append(
                    PluginDiagnostic(
                        code="missing-component-path",
                        severity="warning",
                        message=(
                            f"Project plugin {plugin_decl.plugin_id!r} references unregistered "
                            f"marketplace {plugin_decl.marketplace!r}"
                        ),
                        path=plugin_decl.source_file,
                    )
                )
                continue

            pending_plugins.append(
                PendingProjectPlugin(
                    plugin_id=plugin_decl.plugin_id,
                    name=plugin_decl.name,
                    marketplace=plugin_decl.marketplace,
                    marketplace_registered=reg_market is not None,
                    marketplace_source_kind=source_kind,
                    marketplace_source=source,
                    marketplace_ref=ref,
                    requires_confirmation=requires_confirmation,
                    source_file=plugin_decl.source_file,
                )
            )

        disabled_ids = tuple(
            sorted(
                rec.plugin_id
                for pid_key, rec in installed_by_key.items()
                if overrides.get(pid_key) is False
            )
        )
        enabled_user_ids = tuple(
            sorted(
                rec.plugin_id
                for pid_key, rec in installed_by_key.items()
                if not rec.enabled and overrides.get(pid_key) is True
            )
        )
        return ProjectPluginStatus(
            project_root=declarations.project_root,
            trusted=True,
            declarations=declarations,
            local_marketplaces=local_marketplaces,
            local_plugins=local_plugins,
            pending_marketplaces=tuple(pending_marketplaces),
            pending_plugins=tuple(pending_plugins),
            disabled_plugin_ids=disabled_ids,
            enabled_user_plugin_ids=enabled_user_ids,
            diagnostics=tuple(all_diagnostics),
        )

    def add_project_marketplace(
        self,
        project_root: Path,
        name: str,
        *,
        trusted: bool,
        confirm_remote: bool = False,
    ) -> MarketplaceRecord:
        """Register one project-declared marketplace after trust and remote confirmation."""

        if not trusted:
            raise PluginSecurityError(
                "Project must be trusted before adding project-declared marketplaces"
            )
        declarations = load_project_plugin_declarations(
            project_root,
            trusted=True,
            home_dir=self._home_dir,
        )
        decl = declarations.marketplace_map().get(name.strip().lower())
        if decl is None:
            raise PluginNotFoundError(
                f"Marketplace {name!r} is not declared in trusted project settings"
            )
        if decl.source.kind != "local" and not confirm_remote:
            raise PluginConfirmationRequiredError(
                f"Explicit confirmation required before fetching remote project marketplace "
                f"{decl.name!r} from {redact_url_credentials(decl.source.raw)!r}"
            )
        return self._add_marketplace_spec(decl.source, name=decl.name)

    def install_project_plugin(
        self,
        project_root: Path,
        plugin_id: str,
        *,
        trusted: bool,
        confirm_remote: bool = False,
    ) -> InstalledPluginRecord:
        """Install one project-enabled plugin after trust and remote confirmation checks."""

        if not trusted:
            raise PluginSecurityError(
                "Project must be trusted before installing project-declared plugins"
            )
        plugin_name, marketplace_name = self.parse_plugin_spec(plugin_id)
        if marketplace_name is None:
            raise PluginValidationError("Project plugin spec must use '<plugin>@<marketplace>'")
        target_id = f"{plugin_name}@{marketplace_name}"

        declarations = load_project_plugin_declarations(
            project_root,
            trusted=True,
            home_dir=self._home_dir,
        )
        plugin_decl = next(
            (
                item
                for item in declarations.plugins
                if item.enabled and item.plugin_id.lower() == target_id.lower()
            ),
            None,
        )
        if plugin_decl is None:
            raise PluginNotFoundError(
                f"Plugin {target_id!r} is not enabled in trusted project settings"
            )

        registered = {k.lower(): v for k, v in self.store.load_marketplaces().marketplaces.items()}
        reg_market = registered.get(marketplace_name.lower())
        if reg_market is None:
            market_decl = declarations.marketplace_map().get(marketplace_name.lower())
            if market_decl is None:
                raise PluginNotFoundError(
                    f"Marketplace {marketplace_name!r} for {target_id!r} "
                    "is not registered or declared"
                )
            if market_decl.source.kind != "local":
                if not confirm_remote:
                    raise PluginConfirmationRequiredError(
                        f"Explicit confirmation required before adding remote marketplace "
                        f"{market_decl.name!r} to install {target_id!r}"
                    )
                reg_market = self.add_project_marketplace(
                    project_root,
                    market_decl.name,
                    trusted=True,
                    confirm_remote=True,
                )
            else:
                local_dir = Path(market_decl.source.local_path or "")
                manifest = load_marketplace_manifest(local_dir)
                entry = next(
                    (item for item in manifest.plugins if item.name.lower() == plugin_name.lower()),
                    None,
                )
                if entry is None:
                    raise PluginNotFoundError(
                        f"Plugin {plugin_name!r} was not found in local marketplace "
                        f"{market_decl.name!r}"
                    )
                resolved_id = f"{entry.name}@{market_decl.name}"
                existing_plugins = self.store.load_installed_plugins().plugins
                if any(key.lower() == resolved_id.lower() for key in existing_plugins):
                    raise PluginValidationError(
                        f"Plugin {resolved_id!r} is already installed; use update_plugin instead"
                    )
                if entry.source.kind != "relative" and not confirm_remote:
                    raise PluginConfirmationRequiredError(
                        f"Explicit confirmation required before fetching remote plugin "
                        f"{target_id!r}"
                    )
                now = _utc_now_iso()
                ephemeral_market = MarketplaceRecord(
                    name=market_decl.name,
                    source=market_decl.source,
                    commit_sha=None,
                    materialized_path=str(local_dir),
                    manifest_path=manifest.manifest_path,
                    added_at=now,
                    updated_at=now,
                )
                if entry.source.kind == "relative":
                    with self.store.transaction_lock():
                        with self._fetch_plugin_tree(ephemeral_market, entry) as (
                            source_dir,
                            immutable_git_sha,
                        ):
                            return self._commit_new_install(
                                plugin_id=resolved_id,
                                plugin_name=entry.name,
                                marketplace_name=market_decl.name,
                                entry=entry,
                                source_dir=source_dir,
                                fixed_rev=immutable_git_sha,
                                require_marketplace=False,
                            )
                with self._fetch_plugin_tree(ephemeral_market, entry) as (
                    source_dir,
                    immutable_git_sha,
                ):
                    with self.store.transaction_lock():
                        return self._commit_new_install(
                            plugin_id=resolved_id,
                            plugin_name=entry.name,
                            marketplace_name=market_decl.name,
                            entry=entry,
                            source_dir=source_dir,
                            fixed_rev=immutable_git_sha,
                            require_marketplace=False,
                        )

        manifest = load_marketplace_manifest(Path(reg_market.materialized_path))
        entry = next(
            (item for item in manifest.plugins if item.name.lower() == plugin_name.lower()),
            None,
        )
        if entry is None:
            raise PluginNotFoundError(
                f"Plugin {plugin_name!r} was not found in marketplace {reg_market.name!r}"
            )
        if (
            reg_market.source.kind != "local" or entry.source.kind != "relative"
        ) and not confirm_remote:
            raise PluginConfirmationRequiredError(
                f"Explicit confirmation required before fetching remote plugin {target_id!r}"
            )
        return self.install_plugin(f"{entry.name}@{reg_market.name}")

    def approve_project_plugin_mcp_server(
        self,
        project_root: Path,
        spec: str,
        server_name: str,
        *,
        trusted: bool,
        expected: PluginMcpLaunchFingerprint,
        home_dir: Path | None = None,
    ) -> PluginMcpServerApproval:
        """Confirm and store launch approval for a project-scoped plugin MCP server."""

        if not trusted:
            raise PluginSecurityError(
                "Project must be trusted before approving project plugin MCP servers"
            )
        resolved_home = home_dir if home_dir is not None else self._home_dir
        plugin_id, plugin_dir, data_dir, declared_files, inline_mcp = (
            self._resolve_project_mcp_target(project_root, spec)
        )
        specs, invalid, _diagnostics = inspect_plugin_mcp_servers(
            plugin_dir,
            data_dir=data_dir,
            declared_files=declared_files,
            inline_mcp=inline_mcp,
            plugin_id=plugin_id,
        )
        if server_name in invalid:
            raise PluginValidationError(invalid[server_name])
        parsed = next((item for item in specs if item.server_name == server_name), None)
        if parsed is None:
            raise PluginNotFoundError(
                f"Plugin {plugin_id!r} has no MCP server named {server_name!r}"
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

        approval = PluginMcpServerApproval(
            launch=parsed.launch,
            config_sha256=parsed.config_sha256,
            approved_at=_utc_now_iso(),
        )
        project_key = canonical_project_key(project_root)
        with self.store.transaction_lock():
            registry = self.store.load_project_approvals()
            projects = {
                proj_k: {plug_k: dict(srv_map) for plug_k, srv_map in plug_map.items()}
                for proj_k, plug_map in registry.projects.items()
            }
            plugin_map = projects.setdefault(project_key, {}).setdefault(plugin_id, {})
            plugin_map[server_name] = approval
            self.store.save_project_approvals(ProjectPluginApprovalsRegistry(projects=projects))
        return approval

    def revoke_project_plugin_mcp_server(
        self,
        project_root: Path,
        spec: str,
        server_name: str,
    ) -> None:
        """Revoke saved project-scoped MCP server approval for ``spec``."""

        plugin_name, marketplace_name = self.parse_plugin_spec(spec)
        project_key = canonical_project_key(project_root)
        with self.store.transaction_lock():
            registry = self.store.load_project_approvals()
            proj_entries = registry.projects.get(project_key, {})
            target_id: str | None = None
            if marketplace_name is not None:
                candidate = f"{plugin_name}@{marketplace_name}"
                for existing_id in proj_entries:
                    if existing_id.lower() == candidate.lower():
                        target_id = existing_id
                        break
            else:
                matches = [
                    existing_id
                    for existing_id in sorted(proj_entries)
                    if existing_id.split("@", 1)[0].lower() == plugin_name.lower()
                ]
                if len(matches) > 1:
                    raise PluginValidationError(
                        f"Multiple project plugin approvals match {plugin_name!r}; "
                        + "specify one of: "
                        + ", ".join(matches)
                    )
                if len(matches) == 1:
                    target_id = matches[0]
            if target_id is None or server_name not in proj_entries.get(target_id, {}):
                raise PluginNotFoundError(
                    f"MCP server {server_name!r} has no project approval for {spec!r}"
                )
            projects = {
                proj_k: {plug_k: dict(srv_map) for plug_k, srv_map in plug_map.items()}
                for proj_k, plug_map in registry.projects.items()
            }
            del projects[project_key][target_id][server_name]
            if not projects[project_key][target_id]:
                del projects[project_key][target_id]
            if not projects[project_key]:
                del projects[project_key]
            self.store.save_project_approvals(ProjectPluginApprovalsRegistry(projects=projects))

    def _resolve_project_mcp_target(
        self,
        project_root: Path,
        spec: str,
    ) -> tuple[str, Path, Path, tuple[str, ...], Mapping[str, Mapping[str, Any]]]:
        plugin_name, marketplace_name = self.parse_plugin_spec(spec)
        status = self.inspect_project_plugins(project_root, trusted=True)
        installed_reg = self.store.load_installed_plugins()
        candidates: list[
            tuple[str, str, Path, Path, tuple[str, ...], Mapping[str, Mapping[str, Any]]]
        ] = []
        for local_plugin in status.local_plugins:
            candidates.append(
                (
                    local_plugin.plugin_id,
                    local_plugin.name,
                    Path(local_plugin.plugin_dir),
                    Path(local_plugin.data_dir),
                    local_plugin.inventory.mcp_config_files,
                    local_plugin.inventory.inline_mcp_servers,
                )
            )
        for enabled_id in status.enabled_user_plugin_ids:
            record = installed_reg.plugins.get(enabled_id)
            if record is not None:
                candidates.append(
                    (
                        record.plugin_id,
                        record.name,
                        Path(record.cache_path),
                        Path(record.data_path),
                        record.inventory.mcp_config_files,
                        record.inventory.inline_mcp_servers,
                    )
                )
        if marketplace_name is not None:
            wanted = f"{plugin_name}@{marketplace_name}"
            match = next((item for item in candidates if item[0].lower() == wanted.lower()), None)
            if match is None:
                raise PluginNotFoundError(
                    f"Plugin {wanted!r} is not an active project-scoped plugin"
                )
            return match[0], match[2], match[3], match[4], match[5]

        matches = [item for item in candidates if item[1].lower() == plugin_name.lower()]
        if not matches:
            raise PluginNotFoundError(
                f"Plugin {plugin_name!r} is not an active project-scoped plugin"
            )
        if len(matches) > 1:
            raise PluginValidationError(
                f"Multiple project-scoped plugins match {plugin_name!r}; specify one of: "
                + ", ".join(item[0] for item in matches)
            )
        match = matches[0]
        return match[0], match[2], match[3], match[4], match[5]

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


def _pending_remote_plugin_source(
    entry: MarketplacePluginEntry,
) -> tuple[MarketplaceSourceKind, str, str | None]:
    source = entry.source
    if source.kind == "github":
        location = source.repo or redact_url_credentials(source.url or "")
        return "github", location, source.ref
    if source.kind in {"git", "git-subdir"}:
        return "git", redact_url_credentials(source.url or ""), source.ref
    return "local", source.path or "", None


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
