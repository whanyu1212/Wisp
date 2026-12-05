"""Discovery, variable expansion, validation, and approval gating for plugin MCP servers."""

from __future__ import annotations

import hashlib
import json
import logging
import re
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from wisp.config.mcp_servers import (
    McpSettingsError,
    load_user_mcp_servers,
    validate_mcp_server_entry,
)
from wisp.mcp.config import MAX_MCP_SERVERS, McpServerConfig, header_template_variable
from wisp.plugins.manifests import _read_bounded_json, is_link_like, resolve_contained_path
from wisp.plugins.models import (
    InstalledPluginRecord,
    PluginDiagnostic,
    PluginError,
    PluginMcpHeaderFrom,
    PluginMcpLaunchFingerprint,
    ProjectLocalPlugin,
    ProjectPluginApprovalsRegistry,
)
from wisp.plugins.project import (
    canonical_project_key,
    load_project_plugin_declarations,
    resolve_project_local_plugins,
)
from wisp.plugins.store import PluginStore

_logger = logging.getLogger(__name__)
_PLUGIN_MCP_VAR_PATTERN = re.compile(r"\$\{(CLAUDE_PLUGIN_ROOT|CLAUDE_PLUGIN_DATA)\}")


@dataclass(frozen=True, slots=True)
class PluginMcpServerSpec:
    """Validated plugin-bundled MCP server alongside its launch fingerprint and digest."""

    plugin_id: str
    server_name: str
    config: McpServerConfig
    launch: PluginMcpLaunchFingerprint
    config_sha256: str
    source_path: str


def expand_plugin_mcp_vars(value: str, *, plugin_root: Path, data_dir: Path) -> str:
    """Substitute only ``${CLAUDE_PLUGIN_ROOT}`` and ``${CLAUDE_PLUGIN_DATA}`` in ``value``.

    Arbitrary ``${VAR}`` expressions such as header forwarding templates
    (``"Bearer ${API_KEY}"``) are left intact and never expanded from process env.
    """

    mapping = {
        "CLAUDE_PLUGIN_ROOT": str(plugin_root),
        "CLAUDE_PLUGIN_DATA": str(data_dir),
    }
    return _PLUGIN_MCP_VAR_PATTERN.sub(lambda match: mapping[match.group(1)], value)


def plugin_mcp_launch_fingerprint(server: McpServerConfig) -> PluginMcpLaunchFingerprint:
    """Build the sanitized launch fingerprint a user sees before confirming a plugin MCP server."""

    return PluginMcpLaunchFingerprint(
        command=server.command,
        args=server.args,
        url=server.url,
        env_names=tuple(name for name, _value in server.env),
        env_from=server.env_from,
        header_names=tuple(name for name, _value in server.headers),
        headers_from=tuple(
            PluginMcpHeaderFrom(header=header, variable=variable, scheme=scheme)
            for header, (scheme, variable) in (
                (header, header_template_variable(template))
                for header, template in server.headers_from
            )
        ),
    )


def plugin_mcp_config_sha256(server: McpServerConfig) -> str:
    """Return a canonical SHA-256 digest covering launch settings and literal secret values."""

    payload = {
        "command": server.command,
        "args": list(server.args),
        "url": server.url,
        "env": sorted((name, value.get_secret_value()) for name, value in server.env),
        "env_from": list(server.env_from),
        "headers": sorted((name, value.get_secret_value()) for name, value in server.headers),
        "headers_from": sorted((header, template) for header, template in server.headers_from),
    }
    canonical = json.dumps(payload, sort_keys=True, ensure_ascii=False, separators=(",", ":"))
    return hashlib.sha256(canonical.encode("utf-8")).hexdigest()


def _expand_entry_mapping(
    raw: object,
    *,
    server_name: object,
    plugin_root: Path,
    data_dir: Path,
) -> dict[str, object]:
    if not isinstance(raw, Mapping):
        raise McpSettingsError(f"server {server_name!r} must be a JSON object")

    expanded: dict[str, object] = {}
    for key, value in raw.items():
        if key in {"command", "url"}:
            if value is not None and not isinstance(value, str):
                raise McpSettingsError(f"server {server_name!r} {key} must be a string")
            expanded[key] = (
                expand_plugin_mcp_vars(value, plugin_root=plugin_root, data_dir=data_dir)
                if isinstance(value, str)
                else value
            )
        elif key == "args":
            if isinstance(value, str | bytes) or not isinstance(value, Sequence):
                raise McpSettingsError(f"server {server_name!r} args must be a list of strings")
            items: list[str] = []
            for item in value:
                if not isinstance(item, str):
                    raise McpSettingsError(f"server {server_name!r} args must be strings")
                items.append(
                    expand_plugin_mcp_vars(item, plugin_root=plugin_root, data_dir=data_dir)
                )
            expanded["args"] = items
        elif key in {"env", "headers"}:
            if not isinstance(value, Mapping):
                raise McpSettingsError(f"server {server_name!r} {key} must be a JSON object")
            mapped: dict[str, str] = {}
            for sub_key, sub_value in value.items():
                if not isinstance(sub_key, str) or not isinstance(sub_value, str):
                    raise McpSettingsError(
                        f"server {server_name!r} {key} must map names to strings"
                    )
                mapped[sub_key] = expand_plugin_mcp_vars(
                    sub_value, plugin_root=plugin_root, data_dir=data_dir
                )
            expanded[key] = mapped
        else:
            expanded[key] = value
    return expanded


def inspect_plugin_mcp_servers(
    plugin_root: Path,
    *,
    data_dir: Path,
    declared_files: tuple[str, ...],
    inline_mcp: Mapping[str, Mapping[str, Any]],
    plugin_id: str,
) -> tuple[tuple[PluginMcpServerSpec, ...], dict[str, str], tuple[PluginDiagnostic, ...]]:
    """Parse and validate bundled MCP servers for one plugin.

    Returns:
        tuple: ``(valid_specs, invalid_errors_by_server_name, diagnostics)`` with
            ``valid_specs`` sorted by ``server_name``.
    """

    if is_link_like(plugin_root) or not plugin_root.is_dir():
        message = f"Plugin root is not a real directory: {plugin_root}"
        return (
            (),
            {},
            (PluginDiagnostic(code="invalid-mcp-config", severity="error", message=message),),
        )
    if is_link_like(data_dir):
        message = f"Plugin data directory must not be a symlink: {data_dir}"
        return (
            (),
            {},
            (PluginDiagnostic(code="invalid-mcp-config", severity="error", message=message),),
        )

    try:
        root_resolved = plugin_root.resolve(strict=True)
    except OSError as exc:
        message = f"Plugin root is not readable: {exc}"
        return (
            (),
            {},
            (PluginDiagnostic(code="invalid-mcp-config", severity="error", message=message),),
        )
    specs: dict[str, PluginMcpServerSpec] = {}
    invalid_servers: dict[str, str] = {}
    diagnostics: list[PluginDiagnostic] = []

    def _consume_mapping(raw_servers: Mapping[Any, Any], *, source_label: str) -> None:
        for server_name, server_cfg in raw_servers.items():
            try:
                expanded = _expand_entry_mapping(
                    server_cfg,
                    server_name=server_name,
                    plugin_root=plugin_root,
                    data_dir=data_dir,
                )
                config = validate_mcp_server_entry(
                    server_name,
                    expanded,
                    allow_forwarding_keys=True,
                    reject_placeholder_headers=True,
                )
            except McpSettingsError as exc:
                message = str(exc)
                if isinstance(server_name, str) and server_name:
                    specs.pop(server_name, None)
                    invalid_servers[server_name] = message
                diagnostics.append(
                    PluginDiagnostic(
                        code="invalid-mcp-config",
                        severity="error",
                        message=message,
                        path=None if source_label == "inline:mcpServers" else source_label,
                    )
                )
                continue

            invalid_servers.pop(config.name, None)
            specs[config.name] = PluginMcpServerSpec(
                plugin_id=plugin_id,
                server_name=config.name,
                config=config,
                launch=plugin_mcp_launch_fingerprint(config),
                config_sha256=plugin_mcp_config_sha256(config),
                source_path=source_label,
            )

    candidates: list[tuple[str, bool]] = [
        (".mcp.json", False),
        *((path, True) for path in declared_files),
    ]
    seen_files: set[str] = set()
    for rel, explicit in candidates:
        try:
            target = resolve_contained_path(plugin_root, rel, field_name="mcpServers")
        except PluginError as exc:
            diagnostics.append(
                PluginDiagnostic(
                    code="invalid-mcp-config",
                    severity="error",
                    message=str(exc),
                    path=rel,
                )
            )
            continue
        if not target.exists():
            if explicit:
                diagnostics.append(
                    PluginDiagnostic(
                        code="missing-component-path",
                        severity="warning",
                        message=f"Declared MCP config path does not exist: {rel}",
                        path=rel,
                    )
                )
            continue
        rel_posix = target.relative_to(root_resolved).as_posix()
        if rel_posix in seen_files:
            continue
        seen_files.add(rel_posix)
        try:
            payload = _read_bounded_json(target, field_name=rel_posix)
        except PluginError as exc:
            diagnostics.append(
                PluginDiagnostic(
                    code="invalid-mcp-config",
                    severity="error",
                    message=str(exc),
                    path=rel_posix,
                )
            )
            continue

        raw_servers = payload.get("mcpServers") if "mcpServers" in payload else payload
        if not isinstance(raw_servers, Mapping):
            diagnostics.append(
                PluginDiagnostic(
                    code="invalid-mcp-config",
                    severity="error",
                    message=f"MCP config {rel_posix} must map server names to objects",
                    path=rel_posix,
                )
            )
            continue
        _consume_mapping(raw_servers, source_label=rel_posix)

    if inline_mcp:
        _consume_mapping(inline_mcp, source_label="inline:mcpServers")

    ordered_specs = tuple(specs[name] for name in sorted(specs))
    return ordered_specs, invalid_servers, tuple(diagnostics)


def discover_plugin_mcp_servers(
    plugin_root: Path,
    *,
    data_dir: Path,
    declared_files: tuple[str, ...],
    inline_mcp: Mapping[str, Mapping[str, Any]],
    plugin_id: str,
) -> tuple[tuple[PluginMcpServerSpec, ...], tuple[PluginDiagnostic, ...]]:
    """Discover and validate bundled MCP server specs for one plugin."""

    specs, _invalid, diagnostics = inspect_plugin_mcp_servers(
        plugin_root,
        data_dir=data_dir,
        declared_files=declared_files,
        inline_mcp=inline_mcp,
        plugin_id=plugin_id,
    )
    return specs, diagnostics


def discover_installed_plugin_mcp_servers(
    record: InstalledPluginRecord,
) -> tuple[tuple[PluginMcpServerSpec, ...], tuple[PluginDiagnostic, ...]]:
    """Discover and validate bundled MCP server specs from an installed plugin's cache dir."""

    return discover_plugin_mcp_servers(
        Path(record.cache_path),
        data_dir=Path(record.data_path),
        declared_files=record.inventory.mcp_config_files,
        inline_mcp=record.inventory.inline_mcp_servers,
        plugin_id=record.plugin_id,
    )


def inspect_installed_plugin_mcp_servers(
    record: InstalledPluginRecord,
) -> tuple[tuple[PluginMcpServerSpec, ...], dict[str, str], tuple[PluginDiagnostic, ...]]:
    """Inspect bundled MCP server specs plus per-server validation errors for ``record``."""

    return inspect_plugin_mcp_servers(
        Path(record.cache_path),
        data_dir=Path(record.data_path),
        declared_files=record.inventory.mcp_config_files,
        inline_mcp=record.inventory.inline_mcp_servers,
        plugin_id=record.plugin_id,
    )


def is_plugin_mcp_server_approved(
    record: InstalledPluginRecord,
    spec: PluginMcpServerSpec,
) -> bool:
    """Return True only when ``record`` holds an exact matching launch + digest approval."""

    approval = record.approved_mcp_servers.get(spec.server_name)
    if approval is None:
        return False
    return approval.launch == spec.launch and approval.config_sha256 == spec.config_sha256


def is_project_mcp_server_approved(
    approvals: ProjectPluginApprovalsRegistry,
    *,
    project_root: Path,
    plugin_id: str,
    spec: PluginMcpServerSpec,
) -> bool:
    """Return True only when ``approvals`` holds a matching project approval for ``spec``."""

    proj_entries = approvals.projects.get(canonical_project_key(project_root), {})
    plugin_entries = proj_entries.get(plugin_id)
    if plugin_entries is None:
        for existing_id, servers in proj_entries.items():
            if existing_id.lower() == plugin_id.lower():
                plugin_entries = servers
                break
    if plugin_entries is None:
        return False
    approval = plugin_entries.get(spec.server_name)
    if approval is None:
        return False
    return approval.launch == spec.launch and approval.config_sha256 == spec.config_sha256


def load_approved_plugin_mcp_servers(
    *,
    home_dir: Path | None = None,
    plugins_root: Path | None = None,
    project_root: Path | None = None,
    trusted: bool = False,
) -> tuple[McpServerConfig, ...]:
    """Load confirmed, enabled plugin-bundled MCP servers in deterministic ``plugin_id`` order.

    Fails closed per server: re-parses materialized files from disk and rejects any
    server whose stored launch fingerprint or canonical config digest no longer matches.
    When ``trusted`` is True and ``project_root`` is provided, applies project-scoped
    ``enabledPlugins`` overrides and project-approved repo-local plugin MCP servers.
    """

    store = PluginStore(root=plugins_root, home_dir=home_dir)
    registry = store.load_installed_plugins()
    chosen: dict[str, McpServerConfig] = {}

    overrides: dict[str, bool] = {}
    project_approvals = ProjectPluginApprovalsRegistry()
    local_plugins: tuple[ProjectLocalPlugin, ...] = ()
    if trusted and project_root is not None:
        declarations = load_project_plugin_declarations(
            project_root,
            trusted=True,
            home_dir=home_dir,
        )
        overrides = declarations.enabled_overrides()
        project_approvals = store.load_project_approvals()
        local_plugins, _local_diags = resolve_project_local_plugins(
            declarations,
            store=store,
            installed_plugin_ids=registry.plugins.keys(),
        )

    for plugin_id in sorted(registry.plugins):
        record = registry.plugins[plugin_id]
        override = overrides.get(plugin_id.lower())
        if override is False:
            continue
        use_project_approval = not record.enabled and override is True
        if not record.enabled and not use_project_approval:
            continue
        if not use_project_approval and not record.approved_mcp_servers:
            continue
        if use_project_approval and not project_approvals.projects:
            continue
        try:
            specs, _diagnostics = discover_installed_plugin_mcp_servers(record)
        except PluginError as exc:
            _logger.warning("Skipping MCP servers for plugin %s: %s", plugin_id, exc)
            continue
        for spec in specs:
            approved = (
                is_project_mcp_server_approved(
                    project_approvals,
                    project_root=project_root,
                    plugin_id=plugin_id,
                    spec=spec,
                )
                if use_project_approval and project_root is not None
                else is_plugin_mcp_server_approved(record, spec)
            )
            if not approved:
                continue
            if spec.server_name not in chosen:
                chosen[spec.server_name] = spec.config

    if trusted and project_root is not None and local_plugins and project_approvals.projects:
        for local_plugin in local_plugins:
            try:
                specs, _diagnostics = discover_plugin_mcp_servers(
                    Path(local_plugin.plugin_dir),
                    data_dir=Path(local_plugin.data_dir),
                    declared_files=local_plugin.inventory.mcp_config_files,
                    inline_mcp=local_plugin.inventory.inline_mcp_servers,
                    plugin_id=local_plugin.plugin_id,
                )
            except PluginError as exc:
                _logger.warning(
                    "Skipping MCP servers for project plugin %s: %s",
                    local_plugin.plugin_id,
                    exc,
                )
                continue
            for spec in specs:
                if not is_project_mcp_server_approved(
                    project_approvals,
                    project_root=project_root,
                    plugin_id=local_plugin.plugin_id,
                    spec=spec,
                ):
                    continue
                if spec.server_name not in chosen:
                    chosen[spec.server_name] = spec.config

    return tuple(chosen[name] for name in sorted(chosen))


def load_effective_mcp_servers(
    *,
    home_dir: Path | None = None,
    plugins_root: Path | None = None,
    user_servers: Sequence[McpServerConfig] | None = None,
    project_root: Path | None = None,
    trusted: bool = False,
) -> tuple[McpServerConfig, ...]:
    """Merge user MCP servers with approved plugin MCP servers (user config always wins)."""

    resolved_user = (
        tuple(user_servers)
        if user_servers is not None
        else load_user_mcp_servers(home_dir=home_dir)
    )
    merged: dict[str, McpServerConfig] = {server.name: server for server in resolved_user}
    remaining = max(0, MAX_MCP_SERVERS - len(merged))
    if remaining > 0:
        for plugin_server in load_approved_plugin_mcp_servers(
            home_dir=home_dir,
            plugins_root=plugins_root,
            project_root=project_root,
            trusted=trusted,
        ):
            if plugin_server.name in merged:
                continue
            merged[plugin_server.name] = plugin_server
            remaining -= 1
            if remaining == 0:
                break
    return tuple(merged[name] for name in sorted(merged))


__all__ = [
    "PluginMcpServerSpec",
    "discover_installed_plugin_mcp_servers",
    "discover_plugin_mcp_servers",
    "expand_plugin_mcp_vars",
    "inspect_installed_plugin_mcp_servers",
    "inspect_plugin_mcp_servers",
    "is_plugin_mcp_server_approved",
    "is_project_mcp_server_approved",
    "load_approved_plugin_mcp_servers",
    "load_effective_mcp_servers",
    "plugin_mcp_config_sha256",
    "plugin_mcp_launch_fingerprint",
]
