"""Trust-gated project plugin declarations and repo-local plugin resolution."""

from __future__ import annotations

import os
import re
from collections.abc import Collection, Mapping
from pathlib import Path

from wisp.plugins.manifests import (
    _read_bounded_json,
    inventory_plugin,
    is_link_like,
    load_marketplace_manifest,
    redact_url_credentials,
    resolve_contained_path,
    validate_git_ref,
    validate_git_url,
    validate_github_repo,
    validate_plugin_identifier,
    validate_relative_subpath,
)
from wisp.plugins.models import (
    MAX_MARKETPLACE_PLUGINS,
    MarketplaceManifest,
    MarketplaceSourceSpec,
    PluginDiagnostic,
    PluginError,
    PluginSecurityError,
    PluginValidationError,
    ProjectLocalMarketplace,
    ProjectLocalPlugin,
    ProjectMarketplaceDeclaration,
    ProjectPluginDeclaration,
    ProjectPluginDeclarations,
)
from wisp.plugins.store import PluginStore

PROJECT_PLUGIN_SETTINGS_FILES: tuple[str, ...] = (
    ".claude/settings.json",
    ".wisp/settings.json",
)
_GITHUB_SHORTHAND_PATTERN = re.compile(r"^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$")


def canonical_project_key(project_root: Path) -> str:
    """Return the normalized canonical key used for user-owned project approvals."""

    return project_root.expanduser().resolve(strict=False).as_posix()


def load_project_plugin_declarations(
    project_root: Path | None,
    *,
    trusted: bool,
    home_dir: Path | None = None,
) -> ProjectPluginDeclarations:
    """Load repo-declared plugin marketplaces and enabled overrides when ``trusted`` is True.

    Fails closed: when ``trusted`` is False or ``project_root`` is None, this returns
    immediately without touching the filesystem under ``project_root``.
    """

    if not trusted or project_root is None:
        return ProjectPluginDeclarations(project_root=project_root, trusted=False)

    diagnostics: list[PluginDiagnostic] = []
    if is_link_like(project_root):
        diagnostics.append(
            PluginDiagnostic(
                code="invalid-project-settings",
                severity="error",
                message=f"Project root must not be a symlink: {project_root}",
            )
        )
        return ProjectPluginDeclarations(
            project_root=project_root,
            trusted=True,
            diagnostics=tuple(diagnostics),
        )

    resolved_project = project_root.expanduser().resolve(strict=False)
    resolved_home = (home_dir or Path.home()).expanduser().resolve(strict=False)
    if resolved_project == resolved_home or not resolved_project.is_dir():
        return ProjectPluginDeclarations(project_root=resolved_project, trusted=True)

    marketplaces: dict[str, ProjectMarketplaceDeclaration] = {}
    plugins: dict[str, ProjectPluginDeclaration] = {}

    for rel_path in PROJECT_PLUGIN_SETTINGS_FILES:
        rel_parts = Path(rel_path).parts
        settings_dir = resolved_project / rel_parts[0]
        settings_file = resolved_project.joinpath(*rel_parts)
        if is_link_like(settings_dir):
            # Only emit a project-settings diagnostic when a settings file is actually present
            # through the symlink, so skill-only `.wisp` symlink checks stay unambiguous.
            if os.path.lexists(settings_file):
                diagnostics.append(
                    PluginDiagnostic(
                        code="invalid-project-settings",
                        severity="error",
                        message=(
                            f"Project settings directory must not be a symlink: {rel_parts[0]}"
                        ),
                        path=rel_path,
                    )
                )
            continue

        if not settings_file.exists() and not is_link_like(settings_file):
            continue

        try:
            payload = _read_bounded_json(settings_file, field_name=rel_path)
        except PluginError as exc:
            diagnostics.append(
                PluginDiagnostic(
                    code="invalid-project-settings",
                    severity="warning",
                    message=redact_url_credentials(str(exc)),
                    path=rel_path,
                )
            )
            continue

        _consume_project_marketplaces(
            payload.get("extraKnownMarketplaces"),
            project_root=resolved_project,
            source_file=rel_path,
            out=marketplaces,
            diagnostics=diagnostics,
        )
        _consume_project_enabled_plugins(
            payload.get("enabledPlugins"),
            source_file=rel_path,
            out=plugins,
            diagnostics=diagnostics,
        )

    ordered_marketplaces = tuple(marketplaces[key] for key in sorted(marketplaces))
    ordered_plugins = tuple(plugins[key] for key in sorted(plugins))
    return ProjectPluginDeclarations(
        project_root=resolved_project,
        trusted=True,
        marketplaces=ordered_marketplaces,
        plugins=ordered_plugins,
        diagnostics=tuple(diagnostics),
    )


def resolve_project_local_plugins(
    declarations: ProjectPluginDeclarations,
    *,
    store: PluginStore,
    installed_plugin_ids: Collection[str] = (),
) -> tuple[tuple[ProjectLocalPlugin, ...], tuple[PluginDiagnostic, ...]]:
    """Resolve active repo-local plugins declared by a trusted project without cache writes."""

    _marketplaces, local_plugins, diagnostics = resolve_project_local_state(
        declarations,
        store=store,
        installed_plugin_ids=installed_plugin_ids,
    )
    return local_plugins, diagnostics


def resolve_project_local_state(
    declarations: ProjectPluginDeclarations,
    *,
    store: PluginStore,
    installed_plugin_ids: Collection[str] = (),
    registered_marketplace_names: Collection[str] = (),
) -> tuple[
    tuple[ProjectLocalMarketplace, ...],
    tuple[ProjectLocalPlugin, ...],
    tuple[PluginDiagnostic, ...],
]:
    """Resolve repo-local marketplaces and relative plugins for a trusted project."""

    if not declarations.trusted or declarations.project_root is None:
        return (), (), ()

    project_root = declarations.project_root
    if is_link_like(project_root) or not project_root.is_dir():
        return (), (), ()
    try:
        project_resolved = project_root.resolve(strict=True)
    except OSError:
        return (), (), ()

    installed_keys = {item.lower() for item in installed_plugin_ids}
    registered_market_keys = {item.lower() for item in registered_marketplace_names}
    marketplace_by_key = declarations.marketplace_map()
    local_plugins: list[ProjectLocalPlugin] = []
    local_marketplaces: list[ProjectLocalMarketplace] = []
    diagnostics: list[PluginDiagnostic] = []
    manifest_cache: dict[str, MarketplaceManifest | None] = {}

    for market_decl in declarations.marketplaces:
        if market_decl.source.kind != "local" or not market_decl.source.local_path:
            continue
        market_key = market_decl.name.lower()
        manifest = _load_contained_local_marketplace_manifest(
            Path(market_decl.source.local_path),
            project_root=project_resolved,
            marketplace_name=market_decl.name,
            source_file=market_decl.source_file,
            diagnostics=diagnostics,
        )
        manifest_cache[market_key] = manifest
        if manifest is not None and market_key not in registered_market_keys:
            local_marketplaces.append(
                ProjectLocalMarketplace(
                    name=market_decl.name,
                    source=market_decl.source,
                    manifest=manifest,
                    source_file=market_decl.source_file,
                )
            )

    for plugin_decl in declarations.plugins:
        if not plugin_decl.enabled or plugin_decl.plugin_id.lower() in installed_keys:
            continue
        resolved_market_decl = marketplace_by_key.get(plugin_decl.marketplace.lower())
        if resolved_market_decl is None or resolved_market_decl.source.kind != "local":
            continue
        local_path = resolved_market_decl.source.local_path
        if not local_path:
            continue

        manifest = manifest_cache.get(resolved_market_decl.name.lower())
        if manifest is None:
            continue

        entry = next(
            (item for item in manifest.plugins if item.name.lower() == plugin_decl.name.lower()),
            None,
        )
        if entry is None:
            diagnostics.append(
                PluginDiagnostic(
                    code="missing-component-path",
                    severity="warning",
                    message=(
                        f"Project-enabled plugin {plugin_decl.plugin_id!r} was not found in "
                        f"local marketplace {resolved_market_decl.name!r}"
                    ),
                    path=plugin_decl.source_file,
                )
            )
            continue

        # Only repo-relative plugin entries activate directly from the repository; remote entries
        # inside even a local marketplace require explicit user confirmation + cache install.
        if entry.source.kind != "relative":
            continue

        marketplace_dir = Path(local_path)
        try:
            plugin_dir = resolve_contained_path(
                marketplace_dir,
                entry.source.path or ".",
                field_name=f"plugins[{entry.name}].source",
            )
            if not plugin_dir.is_relative_to(project_resolved):
                raise PluginSecurityError(
                    f"Project plugin {plugin_decl.plugin_id!r} escapes project root"
                )
            plugin_manifest, inventory = inventory_plugin(plugin_dir, marketplace_entry=entry)
        except PluginError as exc:
            diagnostics.append(
                PluginDiagnostic(
                    code="invalid-project-settings",
                    severity="warning",
                    message=redact_url_credentials(str(exc)),
                    path=plugin_decl.source_file,
                )
            )
            continue

        version = (
            plugin_manifest.version
            if plugin_manifest is not None and plugin_manifest.version
            else entry.version
        )
        raw_description = (
            plugin_manifest.description
            if plugin_manifest is not None and plugin_manifest.description
            else entry.description
        )
        description = raw_description if isinstance(raw_description, str) else ""
        data_dir = store.project_plugin_data_dir(
            project_resolved, entry.name, resolved_market_decl.name
        )
        local_plugins.append(
            ProjectLocalPlugin(
                plugin_id=f"{entry.name}@{resolved_market_decl.name}",
                name=entry.name,
                marketplace=resolved_market_decl.name,
                version=version if isinstance(version, str) else None,
                description=description if isinstance(description, str) else "",
                plugin_dir=str(plugin_dir),
                data_dir=str(data_dir),
                inventory=inventory,
                source_file=plugin_decl.source_file,
            )
        )

    local_marketplaces.sort(key=lambda item: item.name.lower())
    local_plugins.sort(key=lambda item: item.plugin_id.lower())
    return tuple(local_marketplaces), tuple(local_plugins), tuple(diagnostics)


def _load_contained_local_marketplace_manifest(
    marketplace_dir: Path,
    *,
    project_root: Path,
    marketplace_name: str,
    source_file: str,
    diagnostics: list[PluginDiagnostic],
) -> MarketplaceManifest | None:
    if is_link_like(marketplace_dir):
        diagnostics.append(
            PluginDiagnostic(
                code="invalid-project-settings",
                severity="error",
                message=f"Project marketplace {marketplace_name!r} directory must not be a symlink",
                path=source_file,
            )
        )
        return None
    try:
        resolved_market = marketplace_dir.resolve(strict=True)
    except OSError as exc:
        diagnostics.append(
            PluginDiagnostic(
                code="missing-component-path",
                severity="warning",
                message=f"Project marketplace {marketplace_name!r} is missing: {exc}",
                path=source_file,
            )
        )
        return None
    if not resolved_market.is_relative_to(project_root) or not resolved_market.is_dir():
        diagnostics.append(
            PluginDiagnostic(
                code="invalid-project-settings",
                severity="error",
                message=f"Project marketplace {marketplace_name!r} escapes project root",
                path=source_file,
            )
        )
        return None
    try:
        manifest = load_marketplace_manifest(resolved_market)
    except PluginError as exc:
        diagnostics.append(
            PluginDiagnostic(
                code="invalid-project-settings",
                severity="warning",
                message=redact_url_credentials(str(exc)),
                path=source_file,
            )
        )
        return None
    diagnostics.extend(manifest.diagnostics)
    return manifest


def _consume_project_marketplaces(
    raw_marketplaces: object,
    *,
    project_root: Path,
    source_file: str,
    out: dict[str, ProjectMarketplaceDeclaration],
    diagnostics: list[PluginDiagnostic],
) -> None:
    if raw_marketplaces is None:
        return
    if not isinstance(raw_marketplaces, Mapping):
        diagnostics.append(
            PluginDiagnostic(
                code="invalid-project-settings",
                severity="warning",
                message="extraKnownMarketplaces must be a JSON object",
                path=source_file,
            )
        )
        return
    if len(raw_marketplaces) > MAX_MARKETPLACE_PLUGINS:
        diagnostics.append(
            PluginDiagnostic(
                code="invalid-project-settings",
                severity="warning",
                message=(
                    f"extraKnownMarketplaces exceeds maximum {MAX_MARKETPLACE_PLUGINS} entries"
                ),
                path=source_file,
            )
        )
        return

    for raw_name, raw_entry in raw_marketplaces.items():
        try:
            name = validate_plugin_identifier(raw_name, kind="marketplace")
            source = _parse_project_marketplace_source(
                raw_entry,
                project_root=project_root,
                marketplace_name=name,
            )
        except PluginError as exc:
            diagnostics.append(
                PluginDiagnostic(
                    code="invalid-project-settings",
                    severity="warning",
                    message=redact_url_credentials(str(exc)),
                    path=source_file,
                )
            )
            continue
        out[name.lower()] = ProjectMarketplaceDeclaration(
            name=name,
            source=source,
            source_file=source_file,
        )


def _parse_project_marketplace_source(
    raw_entry: object,
    *,
    project_root: Path,
    marketplace_name: str,
) -> MarketplaceSourceSpec:
    field_name = f"extraKnownMarketplaces.{marketplace_name}"
    if not isinstance(raw_entry, Mapping):
        raise PluginValidationError(f"{field_name} must be a JSON object")
    raw_source = raw_entry.get("source")
    top_ref = raw_entry.get("ref")

    if isinstance(raw_source, str):
        validated_ref = (
            validate_git_ref(top_ref, field_name=f"{field_name}.ref")
            if top_ref is not None
            else None
        )
        return _parse_project_source_string(
            raw_source,
            project_root=project_root,
            ref=validated_ref,
            field_name=f"{field_name}.source",
        )

    if not isinstance(raw_source, Mapping):
        raise PluginValidationError(f"{field_name}.source must be an object or string")

    kind = raw_source.get("source")
    raw_ref = raw_source.get("ref", top_ref)
    validated_ref = (
        validate_git_ref(raw_ref, field_name=f"{field_name}.source.ref")
        if raw_ref is not None
        else None
    )

    if kind == "github":
        repo = validate_github_repo(
            raw_source.get("repo"),
            field_name=f"{field_name}.source.repo",
        )
        return MarketplaceSourceSpec(
            kind="github",
            raw=repo,
            repo=repo,
            url=f"https://github.com/{repo}.git",
            ref=validated_ref,
        )

    if kind in {"git", "url"}:
        url = validate_git_url(
            raw_source.get("url"),
            allow_local=False,
            field_name=f"{field_name}.source.url",
        )
        return MarketplaceSourceSpec(
            kind="git",
            raw=url,
            url=url,
            ref=validated_ref,
        )

    if kind in {"directory", "local"}:
        return _resolve_project_local_marketplace(
            raw_source.get("path"),
            project_root=project_root,
            ref=validated_ref,
            field_name=f"{field_name}.source.path",
        )

    raise PluginValidationError(
        f"{field_name}.source.source must be 'github', 'git', 'url', 'directory', or 'local'"
    )


def _parse_project_source_string(
    raw: str,
    *,
    project_root: Path,
    ref: str | None,
    field_name: str,
) -> MarketplaceSourceSpec:
    candidate = raw.strip()
    if not candidate:
        raise PluginValidationError(f"{field_name} must not be empty")
    if candidate.startswith("-"):
        raise PluginSecurityError(
            f"{field_name} must not start with '-': {redact_url_credentials(candidate)!r}"
        )
    if any(ord(ch) < 32 or ord(ch) == 127 for ch in candidate):
        raise PluginSecurityError(f"{field_name} contains control characters")
    if candidate.lower().startswith("file://") or candidate.startswith(("~", "/")):
        raise PluginSecurityError(f"{field_name} must not reference host paths or file:// URLs")
    if candidate in {".", "./"} or candidate.startswith(("./", "../")) or "\\" in candidate:
        return _resolve_project_local_marketplace(
            candidate,
            project_root=project_root,
            ref=ref,
            field_name=field_name,
        )
    if ":" not in candidate and _GITHUB_SHORTHAND_PATTERN.fullmatch(candidate):
        repo = validate_github_repo(candidate, field_name=field_name)
        return MarketplaceSourceSpec(
            kind="github",
            raw=repo,
            repo=repo,
            url=f"https://github.com/{repo}.git",
            ref=ref,
        )
    url = validate_git_url(candidate, allow_local=False, field_name=field_name)
    return MarketplaceSourceSpec(kind="git", raw=url, url=url, ref=ref)


def _resolve_project_local_marketplace(
    raw_path: object,
    *,
    project_root: Path,
    ref: str | None,
    field_name: str,
) -> MarketplaceSourceSpec:
    if isinstance(raw_path, str):
        trimmed = raw_path.strip()
        if trimmed.lower().startswith("file://") or trimmed.startswith("~"):
            raise PluginSecurityError(
                f"{field_name} must be a relative path inside the project root"
            )
    else:
        raise PluginValidationError(f"{field_name} must be a string path")

    rel = validate_relative_subpath(raw_path.strip(), field_name=field_name, allow_dot=True)
    target = resolve_contained_path(project_root, rel, field_name=field_name)
    if not target.is_dir():
        raise PluginValidationError(f"{field_name} directory does not exist: {rel}")
    display_raw = "." if rel == "." else f"./{rel}"
    return MarketplaceSourceSpec(
        kind="local",
        raw=display_raw,
        local_path=str(target),
        ref=ref,
    )


def _consume_project_enabled_plugins(
    raw_plugins: object,
    *,
    source_file: str,
    out: dict[str, ProjectPluginDeclaration],
    diagnostics: list[PluginDiagnostic],
) -> None:
    if raw_plugins is None:
        return
    if not isinstance(raw_plugins, Mapping):
        diagnostics.append(
            PluginDiagnostic(
                code="invalid-project-settings",
                severity="warning",
                message="enabledPlugins must be a JSON object",
                path=source_file,
            )
        )
        return
    if len(raw_plugins) > MAX_MARKETPLACE_PLUGINS:
        diagnostics.append(
            PluginDiagnostic(
                code="invalid-project-settings",
                severity="warning",
                message=f"enabledPlugins exceeds maximum {MAX_MARKETPLACE_PLUGINS} entries",
                path=source_file,
            )
        )
        return

    for raw_key, raw_enabled in raw_plugins.items():
        if not isinstance(raw_key, str) or "@" not in raw_key:
            diagnostics.append(
                PluginDiagnostic(
                    code="invalid-project-settings",
                    severity="warning",
                    message=(
                        f"enabledPlugins key {raw_key!r} must use '<plugin>@<marketplace>' syntax"
                    ),
                    path=source_file,
                )
            )
            continue
        if type(raw_enabled) is not bool:
            diagnostics.append(
                PluginDiagnostic(
                    code="invalid-project-settings",
                    severity="warning",
                    message=f"enabledPlugins[{raw_key!r}] must be a boolean",
                    path=source_file,
                )
            )
            continue
        raw_plugin, raw_marketplace = raw_key.split("@", 1)
        try:
            plugin_name = validate_plugin_identifier(raw_plugin, kind="plugin")
            marketplace_name = validate_plugin_identifier(raw_marketplace, kind="marketplace")
        except PluginError as exc:
            diagnostics.append(
                PluginDiagnostic(
                    code="invalid-project-settings",
                    severity="warning",
                    message=redact_url_credentials(str(exc)),
                    path=source_file,
                )
            )
            continue
        plugin_id = f"{plugin_name}@{marketplace_name}"
        out[plugin_id.lower()] = ProjectPluginDeclaration(
            plugin_id=plugin_id,
            name=plugin_name,
            marketplace=marketplace_name,
            enabled=raw_enabled,
            source_file=source_file,
        )


__all__ = [
    "PROJECT_PLUGIN_SETTINGS_FILES",
    "canonical_project_key",
    "load_project_plugin_declarations",
    "resolve_project_local_plugins",
    "resolve_project_local_state",
]
