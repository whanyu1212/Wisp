"""Explicit Wisp update checks and installations."""

from __future__ import annotations

import sys
from typing import TYPE_CHECKING, Annotated

import typer

if TYPE_CHECKING:
    from wisp.update_check import get_update_status as get_update_status
    from wisp.update_check import install_update as install_update


def __getattr__(name: str) -> object:
    if name in {"get_update_status", "install_update"}:
        import wisp.update_check as _update_check

        value = getattr(_update_check, name)
        globals()[name] = value
        return value
    raise AttributeError(f"module {__name__!r} has no attribute {name!r}")


def update_command(
    check: Annotated[
        bool,
        typer.Option("--check", help="Check for an update without installing it."),
    ] = False,
    yes: Annotated[
        bool,
        typer.Option("--yes", "-y", help="Install without asking for confirmation."),
    ] = False,
) -> None:
    """Check PyPI now and optionally install the latest compatible Wisp release."""
    import anyio

    from wisp.update_check import UpdateCheckError, UpdateInstallError

    if TYPE_CHECKING:
        fetch_update_status = get_update_status
        apply_update = install_update
    else:
        fetch_update_status = sys.modules[__name__].get_update_status
        apply_update = sys.modules[__name__].install_update

    try:
        status = anyio.run(fetch_update_status)
    except UpdateCheckError as exc:
        typer.echo(f"Update check failed: {exc}", err=True)
        raise typer.Exit(1) from None

    update = status.available
    if update is None:
        typer.echo(f"Wisp {status.current_version} is up to date.")
        return

    typer.echo(f"Wisp {update.latest_version} is available (current {update.current_version}).")
    if check:
        typer.echo(f"Update with: {update.update_command}")
        return
    if not yes and not typer.confirm(f"Install Wisp {update.latest_version} now?"):
        typer.echo("Update cancelled.")
        return

    try:
        anyio.run(apply_update, update)
    except UpdateInstallError as exc:
        typer.echo(f"Update failed: {exc}", err=True)
        raise typer.Exit(1) from None
    typer.echo(f"Updated Wisp to {update.latest_version}. Restart Wisp to use the new version.")


__all__ = ["update_command"]
