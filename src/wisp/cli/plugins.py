"""`wisp plugin`: manage Claude Code marketplace plugins and marketplaces."""

from __future__ import annotations

from collections.abc import Sequence
from pathlib import Path
from typing import TYPE_CHECKING, Annotated, NoReturn

import typer

if TYPE_CHECKING:
    from wisp.plugins.manager import PluginManager
    from wisp.plugins.models import InstalledPluginRecord, PluginDiagnostic

plugin_app = typer.Typer(
    help="Manage Claude Code marketplace plugins.",
    no_args_is_help=True,
)
marketplace_app = typer.Typer(
    help="Manage plugin marketplaces.",
    no_args_is_help=True,
)
plugin_app.add_typer(marketplace_app, name="marketplace")


def _home_dir() -> Path:
    return Path.home()


def _manager() -> PluginManager:
    from wisp.plugins.manager import PluginManager

    return PluginManager(home_dir=_home_dir())


def _display(value: object) -> str:
    printable = "".join(ch if ch.isprintable() else " " for ch in str(value))
    return " ".join(printable.split())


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
        typer.echo(
            "  pending MCP confirmation (not auto-started): "
            + ", ".join(_display(name) for name in inv.mcp_server_names)
        )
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
) -> None:
    """Install a plugin from a registered marketplace."""
    from wisp.plugins.models import PluginError

    manager = _manager()
    try:
        record = manager.install_plugin(spec)
    except PluginError as exc:
        _fail(str(exc))

    typer.echo(f"Installed {_display(record.plugin_id)}.")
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
    """List installed plugins and component/diagnostic summaries."""
    from wisp.plugins.models import PluginError

    manager = _manager()
    try:
        records = manager.list_installed_plugins(enabled_only=enabled_only)
    except PluginError as exc:
        _fail(str(exc))

    if not records:
        typer.echo("No plugins installed.")
        return

    for record in records:
        _render_plugin_summary(record, show_diagnostics=True)


__all__ = ["marketplace_app", "plugin_app"]
