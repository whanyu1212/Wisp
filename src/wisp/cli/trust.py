"""Entrypoint helpers for resolving project trust.

Each output mode resolves trust the same way — consult the store, prompt on a
first run — but surfaces the prompt differently (a ``typer.confirm`` before text/TUI
startup or an RPC command over stdin). This module holds the
shared, mode-agnostic pieces: the environment override and the text-mode prompter.
The resolved decision is threaded into :meth:`wisp.config.WispConfig.from_env`, which
gates the project-local settings file on it.
"""

from __future__ import annotations

import sys
from pathlib import Path
from typing import TYPE_CHECKING, Annotated

import typer

if TYPE_CHECKING:
    from wisp.trust.flow import TrustDecision

trust_app = typer.Typer(help="Manage Wisp project trust decisions.")


def _canonical_project(project_path: Path) -> str:
    from wisp.trust.records import _canonical_key

    return _canonical_key(project_path)


def _selected_project_root(project: Path | None) -> Path:
    from wisp.coding.prompt.project_root import resolve_project_context_root

    selected = project or Path(".")
    return resolve_project_context_root(selected.expanduser())


@trust_app.command("status")
def trust_status(
    project: Annotated[
        Path | None,
        typer.Argument(help="Project path to inspect. Defaults to the current directory."),
    ] = None,
) -> None:
    """Show the persisted trust decision for a project."""
    from wisp.trust.records import ignored_broad_root_trust, is_trusted
    from wisp.trust.scope import BROAD_FOLDER_DESCRIPTION, is_broad_root

    selected = _selected_project_root(project)
    canonical = _canonical_project(selected)
    if is_broad_root(selected):
        typer.echo(f"asked each session ({BROAD_FOLDER_DESCRIPTION}): {canonical}")
        if ignored_broad_root_trust(selected):
            typer.echo(
                "an earlier Wisp saved a decision for it, which is ignored; "
                "`wisp trust forget` removes it"
            )
        return
    trusted = is_trusted(selected)
    if trusted is True:
        typer.echo(f"trusted: {canonical}")
    elif trusted is False:
        typer.echo(f"untrusted: {canonical}")
    else:
        typer.echo(f"undecided: {canonical}")


@trust_app.command("allow")
def trust_allow(
    project: Annotated[
        Path | None,
        typer.Argument(help="Project path to trust. Defaults to the current directory."),
    ] = None,
) -> None:
    """Persistently trust a project."""

    selected = _selected_project_root(project)
    _record_or_exit(selected, True)
    typer.echo(f"trusted: {_canonical_project(selected)}")


@trust_app.command("revoke")
def trust_revoke(
    project: Annotated[
        Path | None,
        typer.Argument(help="Project path to mark untrusted. Defaults to the current directory."),
    ] = None,
) -> None:
    """Persistently mark a project as untrusted."""

    selected = _selected_project_root(project)
    _record_or_exit(selected, False)
    typer.echo(f"untrusted: {_canonical_project(selected)}")


def _record_or_exit(project: Path, trusted: bool) -> None:
    from wisp.trust.records import BroadRootTrustError, record_trust

    try:
        record_trust(project, trusted)
    except BroadRootTrustError as exc:
        typer.echo(
            f"wisp trust: {exc}. Set WISP_TRUST=1 to trust it for one run, or run Wisp "
            "in a project folder.",
            err=True,
        )
        raise typer.Exit(1) from None


@trust_app.command("forget")
def trust_forget(
    project: Annotated[
        Path | None,
        typer.Argument(help="Project path whose trust decision should be forgotten."),
    ] = None,
) -> None:
    """Forget a persisted trust decision so Wisp can prompt again later."""
    from wisp.trust.records import forget_trust

    selected = _selected_project_root(project)
    canonical = _canonical_project(selected)
    if forget_trust(selected):
        typer.echo(f"forgot trust decision: {canonical}")
    else:
        typer.echo(f"no trust decision: {canonical}")


def trust_override_from_env() -> bool | None:
    """Return a forced trust decision from ``WISP_TRUST``, or None if unset.

    Lets non-interactive/CI runs opt in (``WISP_TRUST=1``) or explicitly out
    (``WISP_TRUST=0``) without a prompt. Unrecognized values are ignored.
    """
    from wisp.trust.records import trust_override_from_env as _trust_override_from_env

    return _trust_override_from_env()


def trusted_noninteractive(project_path: Path, *, trust_path: Path | None = None) -> bool:
    """Return the trust decision from non-interactive, project-safe signals only.

    For entrypoints (standalone RPC and embedded clients) that surface trust asynchronously or
    out-of-band, config must still be built at startup with *some* trust value. This
    consults only signals that a project cannot forge — a ``WISP_TRUST`` override or a
    stored decision — and returns ``True`` only when they say trusted. An undecided
    project is treated as untrusted here (the safe default), so its local settings are
    not applied at startup; the out-of-band prompt still runs and, once answered,
    governs project-local resource loading for the rest of the session.
    """
    from wisp.trust.records import trusted_noninteractive as _trusted_noninteractive

    return _trusted_noninteractive(project_path, trust_path=trust_path)


def resolve_cli_trust(project_path: Path, *, trust_path: Path | None = None) -> TrustDecision:
    """Resolve trust for the text/JSON CLI.

    Honors ``WISP_TRUST`` first, then a stored decision, then an interactive
    ``typer.confirm`` when stdin is a TTY. A non-interactive first run with no
    override resolves to untrusted (safe) without persisting.
    """
    from wisp.trust.flow import TrustDecision, resolve_trust

    override = trust_override_from_env()
    if override is not None:
        return TrustDecision(project_path=project_path, trusted=override)

    prompter = _text_trust_prompter if sys.stdin.isatty() else None
    return resolve_trust(project_path, prompter=prompter, trust_path=trust_path)


def _text_trust_prompter(project_path: Path) -> bool | None:
    """Prompt for trust on the text CLI; None if the answer can't be read.

    The prompt is written to stderr (``err=True``) so it never contaminates
    stdout — which in ``--mode json`` carries the machine-readable JSONL event
    stream that clients parse.
    """

    try:
        return typer.confirm(
            f"Do you trust the files in {project_path}?\n"
            "Trusting lets Wisp load this project's local configuration "
            "(its .wisp/settings.json, context files, skills, and project extensions). "
            "You can still use Wisp either way.",
            default=False,
            err=True,
        )
    except EOFError:
        return None
