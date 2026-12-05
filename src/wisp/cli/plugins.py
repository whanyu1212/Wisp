"""`wisp plugin`: manage Claude Code marketplace plugins and marketplaces."""

from __future__ import annotations

import shlex
import sys
import unicodedata
from collections.abc import Sequence
from pathlib import Path
from typing import TYPE_CHECKING, Annotated, Any, NoReturn
from urllib.parse import urlsplit

import typer

if TYPE_CHECKING:
    from wisp.mcp.config import McpServerConfig
    from wisp.plugins.manager import PluginManager
    from wisp.plugins.mcp import PluginMcpServerSpec
    from wisp.plugins.models import (
        InstalledPluginRecord,
        PluginDiagnostic,
        ProjectLocalPlugin,
        ProjectPluginApprovalsRegistry,
        ProjectPluginStatus,
    )

plugin_app = typer.Typer(
    help="Manage Claude Code marketplace plugins.",
    no_args_is_help=True,
)
marketplace_app = typer.Typer(
    help="Manage plugin marketplaces.",
    no_args_is_help=True,
)
mcp_app = typer.Typer(
    help="Manage plugin-bundled MCP servers.",
    no_args_is_help=True,
)
project_app = typer.Typer(
    help="Inspect and sync trust-gated project-scoped plugins and marketplaces.",
    no_args_is_help=True,
)
plugin_app.add_typer(marketplace_app, name="marketplace")
plugin_app.add_typer(mcp_app, name="mcp")
plugin_app.add_typer(project_app, name="project")


def _home_dir() -> Path:
    return Path.home()


def _manager() -> PluginManager:
    from wisp.plugins.manager import PluginManager

    return PluginManager(home_dir=_home_dir())


def _project_context() -> tuple[Path, bool]:
    from wisp.coding.prompt import resolve_project_context_root
    from wisp.trust.records import trusted_noninteractive

    project_root = resolve_project_context_root(Path.cwd())
    return project_root, trusted_noninteractive(project_root)


def _display(value: object) -> str:
    cleaned = "".join(
        " " if (not ch.isprintable() or unicodedata.category(ch) in {"Cc", "Cf"}) else ch
        for ch in str(value)
    )
    return " ".join(cleaned.split())


def _interactive() -> bool:
    return sys.stdin.isatty()


def _require_terminal() -> None:
    if not _interactive():
        _fail("confirmation needs a terminal; pass --yes to skip it")


def _confirm(*, yes: bool, question: str) -> None:
    if yes:
        return
    _require_terminal()
    if not typer.confirm(question, default=False):
        raise typer.Exit(1)


def _describe_server(server: McpServerConfig) -> list[str]:
    from wisp.mcp.config import header_template_variable

    if server.url is not None:
        lines = [f"connects to: {_display(server.url)}"]
    else:
        assert server.command is not None
        lines = [f"runs: {_display(shlex.join([server.command, *server.args]))}"]
    if server.env:
        names = ", ".join(_display(name) for name, _ in server.env)
        lines.append(f"sets: {names} (values hidden)")
    if server.env_from:
        lines.append(f"forwards: {', '.join(_display(name) for name in server.env_from)}")
    if server.headers:
        names = ", ".join(_display(name) for name, _ in server.headers)
        lines.append(f"sends headers: {names} (values hidden)")
    if server.headers_from:
        host = _display(urlsplit(server.url or "").netloc)
        for header_name, template in server.headers_from:
            _scheme, variable = header_template_variable(template)
            lines.append(f"sends ${_display(variable)} to {host} in header {_display(header_name)}")
    return lines


def _render_plugin_mcp_status(record: InstalledPluginRecord) -> None:
    from wisp.plugins.mcp import (
        inspect_installed_plugin_mcp_servers,
        is_plugin_mcp_server_approved,
    )
    from wisp.plugins.models import PluginError

    try:
        specs, invalid, _diagnostics = inspect_installed_plugin_mcp_servers(record)
    except PluginError as exc:
        typer.echo(f"  MCP inspection failed: {_display(exc)}")
        return

    specs_by_name = {spec.server_name: spec for spec in specs}
    all_names = sorted({*specs_by_name, *invalid, *record.inventory.mcp_server_names})
    if not all_names:
        typer.echo("  no MCP servers bundled.")
        return

    for name in all_names:
        spec = specs_by_name.get(name)
        if spec is not None:
            status = (
                "approved"
                if is_plugin_mcp_server_approved(record, spec)
                else "pending confirmation"
            )
            typer.echo(f"  {_display(name)}  ({status})")
            for line in _describe_server(spec.config):
                typer.echo(f"    {line}")
        else:
            err = invalid.get(name, "invalid MCP server configuration")
            typer.echo(f"  {_display(name)}  (invalid: {_display(err)})")


def _approve_unapproved_servers(
    manager: PluginManager,
    record: InstalledPluginRecord,
    *,
    target_server: str | None = None,
    yes: bool,
) -> None:
    from wisp.plugins.mcp import (
        inspect_installed_plugin_mcp_servers,
        is_plugin_mcp_server_approved,
    )

    specs, invalid, _diagnostics = inspect_installed_plugin_mcp_servers(record)
    if target_server is not None:
        if target_server in invalid:
            _fail(invalid[target_server])
        matching = [item for item in specs if item.server_name == target_server]
        if not matching:
            _fail(f"Plugin {record.plugin_id!r} has no MCP server named {target_server!r}")
        candidates = matching
    else:
        if invalid:
            details = "; ".join(f"{name}: {msg}" for name, msg in sorted(invalid.items()))
            _fail(f"Plugin {record.plugin_id!r} has invalid MCP configuration: {details}")
        candidates = [item for item in specs if not is_plugin_mcp_server_approved(record, item)]
        if not candidates:
            if target_server is None and specs:
                typer.echo(
                    f"All bundled MCP servers for {_display(record.plugin_id)} "
                    "are already approved."
                )
            elif target_server is None:
                typer.echo(f"Plugin {_display(record.plugin_id)} has no bundled MCP servers.")
            return

    if target_server is not None and is_plugin_mcp_server_approved(record, candidates[0]):
        typer.echo(
            f"MCP server {_display(target_server)} for {_display(record.plugin_id)} "
            "is already approved."
        )
        return

    for candidate in candidates:
        typer.echo(
            f"Approve MCP server {_display(candidate.server_name)} "
            f"from {_display(record.plugin_id)}:"
        )
        for line in _describe_server(candidate.config):
            typer.echo(f"  {line}")
        if candidate.config.command is not None:
            typer.echo("Wisp runs this command while this plugin is enabled.")
        _confirm(yes=yes, question=f"Approve MCP server {_display(candidate.server_name)}?")
        manager.approve_plugin_mcp_server(
            record.plugin_id,
            candidate.server_name,
            expected=candidate.launch,
        )
        typer.echo(
            f"Approved MCP server {_display(candidate.server_name)} "
            f"for {_display(record.plugin_id)}."
        )


def _fail(message: str) -> NoReturn:
    typer.echo(f"error: {_display(message)}", err=True)
    raise typer.Exit(1)


def _render_diagnostics(diagnostics: Sequence[PluginDiagnostic]) -> None:
    if not diagnostics:
        return
    typer.echo("  diagnostics:")
    for diagnostic in diagnostics:
        location = f" ({_display(diagnostic.path)})" if diagnostic.path is not None else ""
        typer.echo(
            f"    - {diagnostic.severity} {diagnostic.code}{location}: "
            f"{_display(diagnostic.message)}"
        )


def _render_plugin_summary(record: InstalledPluginRecord, *, show_diagnostics: bool = True) -> None:
    state = "enabled" if record.enabled else "disabled"
    version = f" v{_display(record.version)}" if record.version else ""
    inv = record.inventory
    typer.echo(f"{_display(record.plugin_id)}{version}  ({state})")
    typer.echo(
        f"  skills: {len(inv.skills)}  commands: {len(inv.commands)}  "
        f"mcp servers: {len(inv.mcp_server_names)}"
    )
    if inv.unsupported_hooks or inv.unsupported_agents or inv.unsupported_lsp:
        skipped: list[str] = []
        if inv.unsupported_hooks:
            skipped.append(f"hooks ({len(inv.unsupported_hooks)})")
        if inv.unsupported_agents:
            skipped.append(f"agents ({len(inv.unsupported_agents)})")
        if inv.unsupported_lsp:
            skipped.append(f"lsp ({len(inv.unsupported_lsp)})")
        typer.echo(f"  skipped unsupported: {', '.join(skipped)}")
    if inv.mcp_server_names:
        from wisp.plugins.mcp import (
            discover_installed_plugin_mcp_servers,
            is_plugin_mcp_server_approved,
        )
        from wisp.plugins.models import PluginError

        approved_names: list[str] = []
        pending_names: list[str] = []
        try:
            specs, _diagnostics = discover_installed_plugin_mcp_servers(record)
            approved_set = {
                spec.server_name for spec in specs if is_plugin_mcp_server_approved(record, spec)
            }
            for name in inv.mcp_server_names:
                if name in approved_set:
                    approved_names.append(_display(name))
                else:
                    pending_names.append(_display(name))
        except PluginError:
            pending_names = [_display(name) for name in inv.mcp_server_names]
        if approved_names:
            typer.echo(f"  approved MCP servers: {', '.join(approved_names)}")
        if pending_names:
            typer.echo("  pending MCP confirmation (not auto-started): " + ", ".join(pending_names))
    if show_diagnostics:
        _render_diagnostics(inv.diagnostics)


@marketplace_app.command("add")
def marketplace_add_command(
    source: Annotated[
        str,
        typer.Argument(help="GitHub owner/repo, git URL, or local directory path."),
    ],
    name: Annotated[
        str | None,
        typer.Option("--name", help="Override the marketplace name from its manifest."),
    ] = None,
    ref: Annotated[
        str | None,
        typer.Option("--ref", help="Optional git branch or tag to check out."),
    ] = None,
) -> None:
    """Register a plugin marketplace."""
    from wisp.plugins.models import PluginError

    manager = _manager()
    try:
        record = manager.add_marketplace(source, name=name, ref=ref)
        manifest = manager.get_marketplace_manifest(record.name)
    except PluginError as exc:
        _fail(str(exc))

    rev = _display(record.commit_sha[:12]) if record.commit_sha else "local"
    typer.echo(
        f"Added marketplace {_display(record.name)} ({len(manifest.plugins)} plugin(s), rev {rev})."
    )
    _render_diagnostics(manifest.diagnostics)


@marketplace_app.command("list")
def marketplace_list_command() -> None:
    """List registered plugin marketplaces."""
    from wisp.plugins.manifests import redact_url_credentials
    from wisp.plugins.models import PluginError

    manager = _manager()
    try:
        records = manager.list_marketplaces()
    except PluginError as exc:
        _fail(str(exc))

    if not records:
        typer.echo("No plugin marketplaces registered.")
        return

    for record in records:
        rev = _display(record.commit_sha[:12]) if record.commit_sha else "local"
        typer.echo(f"{_display(record.name)}  [{record.source.kind}]  (rev {rev})")
        typer.echo(f"  source: {_display(redact_url_credentials(record.source.raw))}")


@marketplace_app.command("update")
def marketplace_update_command(
    name: Annotated[
        str | None,
        typer.Argument(help="Marketplace name to update. Omit to update all marketplaces."),
    ] = None,
) -> None:
    """Update one or all registered plugin marketplaces."""
    from wisp.plugins.models import PluginError

    manager = _manager()
    try:
        targets = (
            [name] if name is not None else [record.name for record in manager.list_marketplaces()]
        )
        if not targets:
            typer.echo("No plugin marketplaces registered.")
            return
        for target in targets:
            updated = manager.update_marketplace(target)
            rev = _display(updated.commit_sha[:12]) if updated.commit_sha else "local"
            typer.echo(f"Updated marketplace {_display(updated.name)} (rev {rev}).")
    except PluginError as exc:
        _fail(str(exc))


@marketplace_app.command("remove")
def marketplace_remove_command(
    name: Annotated[str, typer.Argument(help="Registered marketplace name to remove.")],
    force: Annotated[
        bool,
        typer.Option("--force", help="Remove even while installed plugins reference it."),
    ] = False,
) -> None:
    """Remove a registered plugin marketplace."""
    from wisp.plugins.models import PluginError

    manager = _manager()
    try:
        removed = manager.remove_marketplace(name, force=force)
    except PluginError as exc:
        _fail(str(exc))

    typer.echo(f"Removed marketplace {_display(removed.name)}.")


@plugin_app.command("install")
def plugin_install_command(
    spec: Annotated[
        str,
        typer.Argument(help="Plugin specifier: <plugin>@<marketplace> or <plugin>."),
    ],
    yes: Annotated[
        bool,
        typer.Option("--yes", "-y", help="Approve bundled MCP servers without prompting."),
    ] = False,
) -> None:
    """Install a plugin from a registered marketplace."""
    from wisp.plugins.models import PluginError

    manager = _manager()
    try:
        record = manager.install_plugin(spec)
    except PluginError as exc:
        _fail(str(exc))

    typer.echo(f"Installed {_display(record.plugin_id)}.")
    if yes and record.inventory.mcp_server_names:
        try:
            _approve_unapproved_servers(manager, record, yes=True)
            record = manager.get_installed_plugin(record.plugin_id)
        except PluginError as exc:
            _fail(str(exc))
    _render_plugin_summary(record, show_diagnostics=True)


@plugin_app.command("uninstall")
def plugin_uninstall_command(
    spec: Annotated[
        str,
        typer.Argument(help="Installed plugin specifier: <plugin>@<marketplace> or <plugin>."),
    ],
    purge_data: Annotated[
        bool,
        typer.Option("--purge-data", help="Also delete the plugin's persistent data directory."),
    ] = False,
) -> None:
    """Uninstall an installed plugin."""
    from wisp.plugins.models import PluginError

    manager = _manager()
    try:
        removed = manager.uninstall_plugin(spec, purge_data=purge_data)
    except PluginError as exc:
        _fail(str(exc))

    suffix = " and purged persistent data" if purge_data else ""
    typer.echo(f"Uninstalled {_display(removed.plugin_id)}{suffix}.")


def _set_plugin_enabled(spec: str, *, enabled: bool) -> None:
    from wisp.plugins.models import PluginError

    manager = _manager()
    try:
        record = manager.set_plugin_enabled(spec, enabled)
    except PluginError as exc:
        _fail(str(exc))

    verb = "Enabled" if enabled else "Disabled"
    typer.echo(f"{verb} {_display(record.plugin_id)}.")


@plugin_app.command("enable")
def plugin_enable_command(
    spec: Annotated[
        str,
        typer.Argument(help="Installed plugin specifier: <plugin>@<marketplace> or <plugin>."),
    ],
) -> None:
    """Enable an installed plugin."""
    _set_plugin_enabled(spec, enabled=True)


@plugin_app.command("disable")
def plugin_disable_command(
    spec: Annotated[
        str,
        typer.Argument(help="Installed plugin specifier: <plugin>@<marketplace> or <plugin>."),
    ],
) -> None:
    """Disable an installed plugin without deleting cached files."""
    _set_plugin_enabled(spec, enabled=False)


@plugin_app.command("update")
def plugin_update_command(
    spec: Annotated[
        str | None,
        typer.Argument(help="Installed plugin to update. Omit to update all installed plugins."),
    ] = None,
    yes: Annotated[
        bool,
        typer.Option("--yes", "-y", help="Approve bundled MCP servers without prompting."),
    ] = False,
) -> None:
    """Update one or all installed plugins."""
    from wisp.plugins.models import PluginError

    manager = _manager()
    try:
        targets = (
            [spec]
            if spec is not None
            else [record.plugin_id for record in manager.list_installed_plugins()]
        )
        if not targets:
            typer.echo("No plugins installed.")
            return
        for target in targets:
            updated = manager.update_plugin(target)
            typer.echo(f"Updated {_display(updated.plugin_id)}.")
            if yes and updated.inventory.mcp_server_names:
                _approve_unapproved_servers(manager, updated, yes=True)
                updated = manager.get_installed_plugin(updated.plugin_id)
            _render_plugin_summary(updated, show_diagnostics=True)
    except PluginError as exc:
        _fail(str(exc))


@plugin_app.command("list")
def plugin_list_command(
    enabled_only: Annotated[
        bool,
        typer.Option("--enabled-only", help="Show only enabled plugins."),
    ] = False,
) -> None:
    """List installed plugins and active project-scoped plugins."""
    from wisp.plugins.models import PluginError

    manager = _manager()
    project_root, trusted = _project_context()
    try:
        all_user_records = manager.list_installed_plugins(enabled_only=False)
        status: ProjectPluginStatus | None = (
            manager.inspect_project_plugins(project_root, trusted=True) if trusted else None
        )
    except PluginError as exc:
        _fail(str(exc))

    overrides = status.declarations.enabled_overrides() if status is not None else {}
    user_records: list[InstalledPluginRecord] = []
    for record in all_user_records:
        override = overrides.get(record.plugin_id.lower())
        effective_enabled = record.enabled if override is None else override
        if enabled_only and not effective_enabled:
            continue
        user_records.append(record)

    local_plugins = status.local_plugins if status is not None else ()
    if not user_records and not local_plugins:
        typer.echo("No plugins installed.")
        return

    for record in user_records:
        _render_plugin_summary(record, show_diagnostics=True)
        override = overrides.get(record.plugin_id.lower())
        if override is False and record.enabled:
            typer.echo("  project override: disabled in project settings")
        elif override is True and not record.enabled:
            typer.echo("  project override: enabled in project settings")

    approvals = manager.store.load_project_approvals() if local_plugins else None
    for local_plugin in local_plugins:
        _render_project_local_summary(
            local_plugin,
            project_root=project_root,
            approvals=approvals,
            show_diagnostics=True,
        )


def _render_project_local_summary(
    local_plugin: ProjectLocalPlugin,
    *,
    project_root: Path,
    approvals: ProjectPluginApprovalsRegistry | None,
    show_diagnostics: bool = True,
) -> None:
    from wisp.plugins.mcp import inspect_plugin_mcp_servers, is_project_mcp_server_approved
    from wisp.plugins.models import PluginError

    version = f" v{_display(local_plugin.version)}" if local_plugin.version else ""
    inv = local_plugin.inventory
    typer.echo(f"{_display(local_plugin.plugin_id)}{version}  (enabled, project)")
    typer.echo(
        f"  skills: {len(inv.skills)}  commands: {len(inv.commands)}  "
        f"mcp servers: {len(inv.mcp_server_names)}"
    )
    if inv.mcp_server_names:
        approved_names: list[str] = []
        pending_names: list[str] = []
        try:
            specs, _invalid, _diags = inspect_plugin_mcp_servers(
                Path(local_plugin.plugin_dir),
                data_dir=Path(local_plugin.data_dir),
                declared_files=inv.mcp_config_files,
                inline_mcp=inv.inline_mcp_servers,
                plugin_id=local_plugin.plugin_id,
            )
            approved_set = {
                spec.server_name
                for spec in specs
                if approvals is not None
                and is_project_mcp_server_approved(
                    approvals,
                    project_root=project_root,
                    plugin_id=local_plugin.plugin_id,
                    spec=spec,
                )
            }
            for name in inv.mcp_server_names:
                if name in approved_set:
                    approved_names.append(_display(name))
                else:
                    pending_names.append(_display(name))
        except PluginError:
            pending_names = [_display(name) for name in inv.mcp_server_names]
        if approved_names:
            typer.echo(f"  approved MCP servers (project): {', '.join(approved_names)}")
        if pending_names:
            typer.echo(
                "  pending project MCP confirmation (not auto-started): " + ", ".join(pending_names)
            )
    if show_diagnostics:
        _render_diagnostics(inv.diagnostics)


@project_app.command("status")
def plugin_project_status_command() -> None:
    """Show trust-gated project-scoped marketplaces, plugins, and pending confirmations."""
    from wisp.plugins.models import PluginError

    project_root, trusted = _project_context()
    if not trusted:
        typer.echo(
            f"Project {_display(project_root)} is untrusted; "
            "project plugin declarations are ignored."
        )
        return

    manager = _manager()
    try:
        status = manager.inspect_project_plugins(project_root, trusted=True)
        approvals = manager.store.load_project_approvals()
    except PluginError as exc:
        _fail(str(exc))

    typer.echo(f"Project: {_display(project_root)}  (trusted)")
    if status.local_marketplaces:
        typer.echo("Local marketplaces:")
        for local_market in status.local_marketplaces:
            typer.echo(
                f"  {_display(local_market.name)}  [{local_market.source.kind}]  "
                f"({len(local_market.manifest.plugins)} plugin(s), "
                f"{_display(local_market.source.raw)})"
            )
    if status.local_plugins:
        typer.echo("Active project-local plugins:")
        for local_plugin in status.local_plugins:
            _render_project_local_summary(
                local_plugin,
                project_root=project_root,
                approvals=approvals,
                show_diagnostics=True,
            )
    if status.pending_marketplaces:
        typer.echo("Pending project marketplaces (require confirmation):")
        for pm in status.pending_marketplaces:
            ref = f" (ref {_display(pm.ref)})" if pm.ref else ""
            typer.echo(f"  {_display(pm.name)}  [{pm.source_kind}]  {_display(pm.source)}{ref}")
    if status.pending_plugins:
        typer.echo("Pending project plugins:")
        for pp in status.pending_plugins:
            note = "requires confirmation" if pp.requires_confirmation else "ready to install"
            typer.echo(f"  {_display(pp.plugin_id)}  ({note}, {_display(pp.source_file)})")
    if status.disabled_plugin_ids:
        typer.echo("User plugins disabled in project: " + ", ".join(status.disabled_plugin_ids))
    if status.enabled_user_plugin_ids:
        typer.echo(
            "Globally-disabled plugins enabled in project: "
            + ", ".join(status.enabled_user_plugin_ids)
        )
    if (
        not status.local_marketplaces
        and not status.local_plugins
        and not status.pending_marketplaces
        and not status.pending_plugins
        and not status.disabled_plugin_ids
        and not status.enabled_user_plugin_ids
    ):
        typer.echo("No project-scoped plugins or marketplaces declared.")
    _render_diagnostics(status.diagnostics)


@project_app.command("sync")
def plugin_project_sync_command(
    yes: Annotated[
        bool,
        typer.Option("--yes", "-y", help="Confirm fetching remote project marketplaces/plugins."),
    ] = False,
) -> None:
    """Confirm and install pending project-declared marketplaces and plugins."""
    from wisp.plugins.models import PluginError

    project_root, trusted = _project_context()
    if not trusted:
        _fail(f"Project {project_root} is untrusted; trust the project before syncing plugins.")

    manager = _manager()
    try:
        status = manager.inspect_project_plugins(project_root, trusted=True)
        if not status.pending_marketplaces and not status.pending_plugins:
            typer.echo("Project plugins are already synced.")
            return

        for pm in status.pending_marketplaces:
            ref = f" (ref {_display(pm.ref)})" if pm.ref else ""
            typer.echo(
                f"Project declares remote marketplace {_display(pm.name)} "
                f"[{pm.source_kind}]: {_display(pm.source)}{ref}"
            )
            _confirm(
                yes=yes,
                question=f"Fetch and add remote marketplace {_display(pm.name)}?",
            )
            manager.add_project_marketplace(
                project_root,
                pm.name,
                trusted=True,
                confirm_remote=True,
            )
            typer.echo(f"Added marketplace {_display(pm.name)}.")

        refreshed = manager.inspect_project_plugins(project_root, trusted=True)
        for pp in refreshed.pending_plugins:
            if pp.requires_confirmation:
                source_hint = (
                    f" from {_display(pp.marketplace_source)}" if pp.marketplace_source else ""
                )
                typer.echo(f"Project enables remote plugin {_display(pp.plugin_id)}{source_hint}.")
                _confirm(
                    yes=yes,
                    question=f"Fetch and install project plugin {_display(pp.plugin_id)}?",
                )
            installed = manager.install_project_plugin(
                project_root,
                pp.plugin_id,
                trusted=True,
                confirm_remote=True,
            )
            typer.echo(f"Installed {_display(installed.plugin_id)}.")
            if installed.inventory.mcp_server_names:
                typer.echo(
                    "  Bundled MCP servers are not auto-enabled; run "
                    f"`wisp plugin mcp approve {_display(installed.plugin_id)}` to approve."
                )
    except PluginError as exc:
        _fail(str(exc))


def _project_mcp_candidates(
    manager: PluginManager,
    *,
    project_root: Path,
    trusted: bool,
) -> list[tuple[str, str, Path, Path, tuple[str, ...], dict[str, Any]]]:
    if not trusted:
        return []
    status = manager.inspect_project_plugins(project_root, trusted=True)
    installed = manager.store.load_installed_plugins().plugins
    items: list[tuple[str, str, Path, Path, tuple[str, ...], dict[str, Any]]] = []
    for lp in status.local_plugins:
        items.append(
            (
                lp.plugin_id,
                lp.name,
                Path(lp.plugin_dir),
                Path(lp.data_dir),
                lp.inventory.mcp_config_files,
                dict(lp.inventory.inline_mcp_servers),
            )
        )
    for enabled_id in status.enabled_user_plugin_ids:
        rec = installed.get(enabled_id)
        if rec is not None:
            items.append(
                (
                    rec.plugin_id,
                    rec.name,
                    Path(rec.cache_path),
                    Path(rec.data_path),
                    rec.inventory.mcp_config_files,
                    dict(rec.inventory.inline_mcp_servers),
                )
            )
    return items


def _find_project_mcp_candidate(
    manager: PluginManager,
    spec: str,
    *,
    project_root: Path,
    trusted: bool,
) -> tuple[str, str, Path, Path, tuple[str, ...], dict[str, Any]] | None:
    if not trusted:
        return None
    from wisp.plugins.models import PluginValidationError

    plugin_name, marketplace_name = manager.parse_plugin_spec(spec)
    candidates = _project_mcp_candidates(manager, project_root=project_root, trusted=True)
    if marketplace_name is not None:
        wanted = f"{plugin_name}@{marketplace_name}".lower()
        return next((item for item in candidates if item[0].lower() == wanted), None)
    matches = [item for item in candidates if item[1].lower() == plugin_name.lower()]
    all_ids: dict[str, str] = {item[0].lower(): item[0] for item in matches}
    for record in manager.list_installed_plugins():
        if record.name.lower() == plugin_name.lower():
            all_ids.setdefault(record.plugin_id.lower(), record.plugin_id)
    if len(all_ids) > 1:
        ambiguous_ids = ", ".join(sorted(all_ids.values()))
        raise PluginValidationError(
            f"Multiple plugins match {spec!r}; specify one of: {ambiguous_ids}"
        )
    if len(matches) == 1:
        return matches[0]
    return None


def _render_project_mcp_status_item(
    plugin_id: str,
    plugin_dir: Path,
    data_dir: Path,
    declared_files: tuple[str, ...],
    inline_mcp: dict[str, Any],
    declared_names: tuple[str, ...],
    *,
    project_root: Path,
    approvals: ProjectPluginApprovalsRegistry,
) -> None:
    from wisp.plugins.mcp import inspect_plugin_mcp_servers, is_project_mcp_server_approved
    from wisp.plugins.models import PluginError

    try:
        specs, invalid, _diags = inspect_plugin_mcp_servers(
            plugin_dir,
            data_dir=data_dir,
            declared_files=declared_files,
            inline_mcp=inline_mcp,
            plugin_id=plugin_id,
        )
    except PluginError as exc:
        typer.echo(f"  MCP inspection failed: {_display(exc)}")
        return

    specs_by_name = {item.server_name: item for item in specs}
    all_names = sorted({*specs_by_name, *invalid, *declared_names})
    if not all_names:
        typer.echo("  no MCP servers bundled.")
        return

    for name in all_names:
        spec_obj = specs_by_name.get(name)
        if spec_obj is not None:
            approved = is_project_mcp_server_approved(
                approvals,
                project_root=project_root,
                plugin_id=plugin_id,
                spec=spec_obj,
            )
            state = "approved (project)" if approved else "pending confirmation"
            typer.echo(f"  {_display(name)}  ({state})")
            for line in _describe_server(spec_obj.config):
                typer.echo(f"    {line}")
        else:
            err = invalid.get(name, "invalid MCP server configuration")
            typer.echo(f"  {_display(name)}  (invalid: {_display(err)})")


def _confirm_and_approve_specs(
    *,
    plugin_id: str,
    specs: Sequence[PluginMcpServerSpec],
    invalid: dict[str, str],
    is_approved: Any,
    approve_fn: Any,
    target_server: str | None,
    yes: bool,
) -> None:
    if target_server is not None:
        if target_server in invalid:
            _fail(invalid[target_server])
        matching = [item for item in specs if item.server_name == target_server]
        if not matching:
            _fail(f"Plugin {plugin_id!r} has no MCP server named {target_server!r}")
        candidates = matching
    else:
        if invalid:
            details = "; ".join(f"{name}: {msg}" for name, msg in sorted(invalid.items()))
            _fail(f"Plugin {plugin_id!r} has invalid MCP configuration: {details}")
        candidates = [item for item in specs if not is_approved(item)]
        if not candidates:
            if specs:
                typer.echo(
                    f"All bundled MCP servers for {_display(plugin_id)} are already approved."
                )
            else:
                typer.echo(f"Plugin {_display(plugin_id)} has no bundled MCP servers.")
            return

    if target_server is not None and is_approved(candidates[0]):
        typer.echo(
            f"MCP server {_display(target_server)} for {_display(plugin_id)} is already approved."
        )
        return

    for candidate in candidates:
        typer.echo(
            f"Approve MCP server {_display(candidate.server_name)} from {_display(plugin_id)}:"
        )
        for line in _describe_server(candidate.config):
            typer.echo(f"  {line}")
        if candidate.config.command is not None:
            typer.echo("Wisp runs this command while this plugin is enabled.")
        _confirm(yes=yes, question=f"Approve MCP server {_display(candidate.server_name)}?")
        approve_fn(candidate)
        typer.echo(
            f"Approved MCP server {_display(candidate.server_name)} for {_display(plugin_id)}."
        )


@mcp_app.command("list")
def plugin_mcp_list_command(
    spec: Annotated[
        str | None,
        typer.Argument(
            help="Plugin specifier (installed or project). Omit to list all MCP plugins."
        ),
    ] = None,
) -> None:
    """List plugin-bundled MCP servers and their approval status."""
    from wisp.plugins.models import PluginError

    manager = _manager()
    project_root, trusted = _project_context()
    try:
        project_candidates = _project_mcp_candidates(
            manager, project_root=project_root, trusted=trusted
        )
        project_ids = {item[0].lower(): item for item in project_candidates}
        if spec is not None:
            proj_match = _find_project_mcp_candidate(
                manager, spec, project_root=project_root, trusted=trusted
            )
            if proj_match is not None:
                approvals = manager.store.load_project_approvals()
                typer.echo(f"{_display(proj_match[0])}  (enabled, project)")
                _render_project_mcp_status_item(
                    proj_match[0],
                    proj_match[2],
                    proj_match[3],
                    proj_match[4],
                    proj_match[5],
                    (),
                    project_root=project_root,
                    approvals=approvals,
                )
                return
            records: tuple[InstalledPluginRecord, ...] = (manager.get_installed_plugin(spec),)
        else:
            records = tuple(
                record
                for record in manager.list_installed_plugins()
                if record.plugin_id.lower() not in project_ids
                and (record.inventory.mcp_server_names or record.approved_mcp_servers)
            )
    except PluginError as exc:
        _fail(str(exc))

    local_with_mcp = [item for item in project_candidates if item[4] or item[5]]
    if not records and not local_with_mcp:
        typer.echo("No plugins bundle MCP servers.")
        return
    for record in records:
        state = "enabled" if record.enabled else "disabled"
        typer.echo(f"{_display(record.plugin_id)}  ({state})")
        _render_plugin_mcp_status(record)
    if local_with_mcp:
        approvals = manager.store.load_project_approvals()
        for item in local_with_mcp:
            typer.echo(f"{_display(item[0])}  (enabled, project)")
            _render_project_mcp_status_item(
                item[0],
                item[2],
                item[3],
                item[4],
                item[5],
                (),
                project_root=project_root,
                approvals=approvals,
            )


@mcp_app.command("approve")
def plugin_mcp_approve_command(
    spec: Annotated[str, typer.Argument(help="Installed or project-local plugin specifier.")],
    server_name: Annotated[
        str | None,
        typer.Argument(help="Specific bundled MCP server to approve. Omit to approve all."),
    ] = None,
    yes: Annotated[
        bool,
        typer.Option("--yes", "-y", help="Approve without asking."),
    ] = False,
) -> None:
    """Confirm and approve bundled MCP server launch settings for an installed or project plugin."""
    from wisp.plugins.mcp import inspect_plugin_mcp_servers, is_project_mcp_server_approved
    from wisp.plugins.models import PluginError

    manager = _manager()
    project_root, trusted = _project_context()
    try:
        proj_match = _find_project_mcp_candidate(
            manager, spec, project_root=project_root, trusted=trusted
        )
        if proj_match is not None:
            pid, _pname, pdir, pdata, pfiles, pinline = proj_match
            specs, invalid, _diags = inspect_plugin_mcp_servers(
                pdir,
                data_dir=pdata,
                declared_files=pfiles,
                inline_mcp=pinline,
                plugin_id=pid,
            )
            approvals = manager.store.load_project_approvals()
            _confirm_and_approve_specs(
                plugin_id=pid,
                specs=specs,
                invalid=invalid,
                is_approved=lambda item: is_project_mcp_server_approved(
                    approvals,
                    project_root=project_root,
                    plugin_id=pid,
                    spec=item,
                ),
                approve_fn=lambda item: manager.approve_project_plugin_mcp_server(
                    project_root,
                    pid,
                    item.server_name,
                    trusted=True,
                    expected=item.launch,
                ),
                target_server=server_name,
                yes=yes,
            )
            return

        record = manager.get_installed_plugin(spec)
        _approve_unapproved_servers(manager, record, target_server=server_name, yes=yes)
    except PluginError as exc:
        _fail(str(exc))


@mcp_app.command("revoke")
def plugin_mcp_revoke_command(
    spec: Annotated[str, typer.Argument(help="Installed or project-local plugin specifier.")],
    server_name: Annotated[
        str | None,
        typer.Argument(help="Specific bundled MCP server to revoke. Omit to revoke all approved."),
    ] = None,
) -> None:
    """Revoke saved MCP server approval for an installed or project plugin."""
    from wisp.plugins.models import PluginError
    from wisp.plugins.project import canonical_project_key

    manager = _manager()
    project_root, trusted = _project_context()
    try:
        proj_match = _find_project_mcp_candidate(
            manager, spec, project_root=project_root, trusted=trusted
        )
        if proj_match is not None:
            pid = proj_match[0]
            approvals = manager.store.load_project_approvals()
            saved = approvals.projects.get(canonical_project_key(project_root), {}).get(pid, {})
            targets = [server_name] if server_name is not None else sorted(saved)
            if not targets:
                typer.echo(f"Plugin {_display(pid)} has no project-approved MCP servers.")
                return
            for name in targets:
                manager.revoke_project_plugin_mcp_server(project_root, pid, name)
                typer.echo(f"Revoked project MCP approval for {_display(name)} on {_display(pid)}.")
            return

        record = manager.get_installed_plugin(spec)
        targets = [server_name] if server_name is not None else sorted(record.approved_mcp_servers)
        if not targets:
            typer.echo(f"Plugin {_display(record.plugin_id)} has no approved MCP servers.")
            return
        for name in targets:
            manager.revoke_plugin_mcp_server(record.plugin_id, name)
            typer.echo(
                f"Revoked MCP approval for {_display(name)} on {_display(record.plugin_id)}."
            )
    except PluginError as exc:
        _fail(str(exc))


__all__ = ["marketplace_app", "mcp_app", "plugin_app", "project_app"]
