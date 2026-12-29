"""CLI inspection for trust-aware Agent Skills metadata."""

from __future__ import annotations

from pathlib import Path
from typing import TYPE_CHECKING, Annotated

import typer

if TYPE_CHECKING:
    from wisp.skills import SkillCatalog, SkillDiagnostic


def skills_command(
    project: Annotated[
        Path | None,
        typer.Argument(help="Project path to inspect. Defaults to the current project."),
    ] = None,
) -> None:
    """List valid Agent Skills and isolated discovery diagnostics."""
    from wisp.cli.trust import resolve_cli_trust
    from wisp.coding.prompt.project_root import resolve_project_context_root
    from wisp.config.runtime import WispConfig
    from wisp.skills import SkillCatalog, SkillDiagnostic, discover_skills
    from wisp.skills.package import bundled_skills_root

    selected = project or Path(".")
    resolution_diagnostics: tuple[SkillDiagnostic, ...] = ()
    try:
        selected = selected.expanduser()
        project_root = resolve_project_context_root(selected)
    except (OSError, RuntimeError) as exc:
        project_root = None
        message = str(exc) or type(exc).__name__
        resolution_diagnostics = (
            SkillDiagnostic(
                code="root-unreadable",
                severity="error",
                message=f"cannot resolve project root: {message}",
                source="project:wisp",
                path=selected / ".wisp" / "skills",
            ),
            SkillDiagnostic(
                code="root-unreadable",
                severity="error",
                message=f"cannot resolve project root: {message}",
                source="project:agents",
                path=selected / ".agents" / "skills",
            ),
        )

    trust = resolve_cli_trust(project_root) if project_root is not None else None
    trusted = trust.trusted if trust is not None else False
    config = WispConfig.from_env(project_dir=project_root, trusted=trusted)
    catalog = discover_skills(
        home_dir=_home_dir(),
        project_root=project_root if trusted else None,
        protected_paths=config.protected_paths,
        package_root=bundled_skills_root(),
    )
    if resolution_diagnostics:
        catalog = SkillCatalog(
            entries=catalog.entries,
            diagnostics=(*resolution_diagnostics, *catalog.diagnostics),
            aliases=catalog.aliases,
            commands=catalog.commands,
        )
    _render_catalog(catalog)
    if project_root is None:
        typer.echo(
            f"Project skills skipped because {_display_text(selected)} could not be resolved."
        )
    elif not trusted:
        typer.echo(f"Project skills skipped because {_display_text(project_root)} is not trusted.")


def _home_dir() -> Path:
    return Path.home()


def _render_catalog(catalog: SkillCatalog) -> None:
    if catalog.entries:
        typer.echo(f"Skills ({len(catalog.entries)}):")
        for entry in catalog.entries:
            description = _display_text(entry.description)
            alias = catalog.alias_for(entry.name)
            alias_suffix = f" (alias: {alias})" if alias is not None else ""
            typer.echo(f"{entry.name} [{entry.source}]{alias_suffix}")
            typer.echo(f"  {description}")
            if checks := entry.prerequisites:
                if checks.invalid:
                    typer.echo("  Invalid wisp-requires-bins: expected 1–8 command names.")
                for label, names in (
                    ("On PATH", checks.found),
                    ("Missing from PATH", checks.missing),
                    ("Command hints on PATH", checks.hints_found),
                    ("Command hints not on PATH", checks.hints_missing),
                ):
                    if names:
                        typer.echo(f"  {label}: {_display_text(', '.join(names))}")
    else:
        typer.echo("No skills found.")

    if catalog.commands:
        typer.echo(f"Plugin commands ({len(catalog.commands)}):")
        for command in catalog.commands:
            hint_suffix = (
                f" {_display_text(command.argument_hint)}" if command.argument_hint else ""
            )
            typer.echo(f"/{command.name}{hint_suffix} [{command.source}]")
            typer.echo(f"  {_display_text(command.description)}")

    if catalog.diagnostics:
        typer.echo("Diagnostics:")
        for diagnostic in catalog.diagnostics:
            location = f" ({_display_text(diagnostic.path)})" if diagnostic.path is not None else ""
            typer.echo(
                f"- {diagnostic.severity} {diagnostic.code} [{diagnostic.source}]"
                f"{location}: {_display_text(diagnostic.message)}"
            )


def _display_text(value: object) -> str:
    printable = "".join(character if character.isprintable() else " " for character in str(value))
    return " ".join(printable.split())
