"""Typer application, root callback, and print/TUI entry points for the Wisp CLI."""

from __future__ import annotations

import inspect
import stat
import sys
from functools import partial
from pathlib import Path
from typing import TYPE_CHECKING, Annotated, Any, Literal, NoReturn

import typer
from rich.console import Console

from wisp import __version__
from wisp.cli.auth import auth_app
from wisp.cli.mcp import mcp_app
from wisp.cli.plugins import plugin_app
from wisp.cli.startup_pipe import PreviewWorkspace, StartupPreviewPipe

from . import options as _cli_options
from . import output as _cli_output
from . import skills as _cli_skills
from . import trust as _cli_trust
from . import update as _cli_update
from .types import OutputMode

if TYPE_CHECKING:
    from wisp.cli.deadline import RunDeadline
    from wisp.config.runtime import WispConfig
    from wisp.events import WispEvent
    from wisp.rpc.host import build_runtime_for_config as build_runtime_for_config
    from wisp.runtime.api import WispRuntime
    from wisp.tools.approval import ToolApprovalDecision

__all__ = ["ToolApprovalDecision", "app", "main"]


def __getattr__(name: str) -> object:
    if name == "ToolApprovalDecision":
        from wisp.tools.approval import ToolApprovalDecision

        globals()[name] = ToolApprovalDecision
        return ToolApprovalDecision
    if name == "build_runtime_for_config":
        from wisp.rpc.host import build_runtime_for_config

        globals()[name] = build_runtime_for_config
        return build_runtime_for_config
    raise AttributeError(f"module {__name__!r} has no attribute {name!r}")


# Module-level bindings for sibling helpers. Tests monkeypatch several of these on this module
# (for example `_terminal_is_interactive` and `_resolve_cli_trust`), so the command bodies below
# must keep reading them by bare name rather than through the sibling module.
_resolve_cli_trust = _cli_trust.resolve_cli_trust
_has_callback_cli_args = _cli_options._has_callback_cli_args
_option_was_provided = _cli_options._option_was_provided
_resolve_cli_mode = _cli_options._resolve_cli_mode
_terminal_is_interactive = _cli_options._terminal_is_interactive

_format_usage_cost = _cli_output._format_usage_cost
_print_event_line = _cli_output._print_event_line
_render_json_events = _cli_output._render_json_events
_render_print_event = _cli_output._render_print_event
_write_json_event = _cli_output._write_json_event
_writes_json_events = _cli_output._writes_json_events


def _exit_with_error(message: str, *, mode: OutputMode, console: Console) -> NoReturn:
    if mode is OutputMode.rpc:
        from . import rpc as _cli_rpc

        _cli_rpc._write_startup_error(message)
        raise typer.Exit(1)
    _cli_output._exit_with_error(message, mode=mode, console=console)


def _version_callback(value: bool) -> None:
    if value:
        typer.echo(f"wisp {__version__}")
        raise typer.Exit()


_AutoCommandReadDirs = Annotated[
    list[Path] | None,
    typer.Option(
        "--auto-command-read-dir",
        metavar="PATH",
        help="Allow sandboxed ls and cat to read one external directory in Auto commands (macOS).",
    ),
]


app = typer.Typer(
    add_completion=False,
    help="Wisp: a terminal-first coding agent. Run without arguments to launch the TUI.",
    invoke_without_command=True,
    no_args_is_help=False,
)
app.add_typer(auth_app, name="auth")
app.add_typer(_cli_trust.trust_app, name="trust")
app.add_typer(mcp_app, name="mcp")
app.add_typer(plugin_app, name="plugin")
app.command("skills")(_cli_skills.skills_command)
app.command("update")(_cli_update.update_command)


_Profile = Annotated[
    Literal["quick", "default", "research", "deep", "hardest"] | None,
    typer.Option("--profile", help="Temporary OpenAI Codex model and effort for this launch."),
]


def _profile_selection(profile: str) -> tuple[str, str]:
    """Choose model and reasoning effort without modifying saved settings or tool access."""
    if profile == "quick":
        return "gpt-6.2-sol", "medium"
    return "gpt-6.3-astra", {"deep": "xhigh", "hardest": "max"}.get(profile, "high")


@app.callback()
def cli_callback(
    ctx: typer.Context,
    version: Annotated[
        bool,
        typer.Option(
            "--version",
            callback=_version_callback,
            is_eager=True,
            help="Show the installed Wisp version and exit.",
        ),
    ] = False,
    prompt: Annotated[
        str | None,
        typer.Option("--prompt", "-p", help="Run one prompt and exit."),
    ] = None,
    provider: Annotated[
        str | None,
        typer.Option(help="Provider to use, e.g. fake or openai."),
    ] = None,
    model: Annotated[
        str | None,
        typer.Option(help="Model name for the selected provider."),
    ] = None,
    profile: _Profile = None,
    session_dir: Annotated[
        Path | None,
        typer.Option(help="Directory for JSONL session files."),
    ] = None,
    auth_file: Annotated[
        Path | None,
        typer.Option(help="Path to Wisp's private provider auth JSON file."),
    ] = None,
    mode: Annotated[
        OutputMode,
        typer.Option(
            "--mode",
            help=(
                "Output mode: text, JSONL events, RPC, or TUI. A bare interactive invocation "
                "defaults to TUI; other invocations default to text."
            ),
            show_default=False,
        ),
    ] = OutputMode.text,
    all_tools: Annotated[
        bool,
        typer.Option(
            "--all-tools/--no-all-tools",
            help=(
                "Expose the full tool registry in agent modes (unsafe calls still prompt). "
                "Defaults on for TUI modes, off otherwise."
            ),
        ),
    ] = False,
    allow_read_tools: Annotated[
        bool,
        typer.Option(help="Expose sandboxed read-only tools in agent modes."),
    ] = False,
    allow_tool: Annotated[
        list[str] | None,
        typer.Option(
            "--allow-tool",
            help="Expose a specific tool in agent modes. Can be repeated.",
        ),
    ] = None,
    resume: Annotated[
        str | None,
        typer.Option(
            "--resume", help="Continue a session by JSONL path, filename, id, or id prefix."
        ),
    ] = None,
    continue_latest: Annotated[
        bool,
        typer.Option("--continue", help="Continue the latest session in the session directory."),
    ] = False,
    approve_unsafe_tools: Annotated[
        bool,
        typer.Option(
            "--yes",
            "--allow-unsafe-tool-execution",
            help="Approve non-interactive execution of mutating and command tools.",
        ),
    ] = False,
    max_tool_iterations: Annotated[
        int | None,
        typer.Option(
            "--max-tool-iterations",
            help="Optional cap on model/tool rounds. Defaults to uncapped.",
        ),
    ] = None,
    auto_command_read_dirs: _AutoCommandReadDirs = None,
    cwd: Annotated[
        Path | None,
        typer.Option(
            "--cwd",
            "--project-dir",
            metavar="PATH",
            help="Working directory for the RPC workspace.",
        ),
    ] = None,
    timeout: Annotated[
        float | None,
        typer.Option(
            "--timeout",
            help=(
                "Stop a --prompt run after this many seconds; it still reports its "
                "totals and exits with status 124."
            ),
        ),
    ] = None,
) -> None:
    """Run Wisp through its selected or interactive-default interface."""

    if ctx.invoked_subcommand is not None:
        if profile is not None:
            raise typer.BadParameter(
                "use 'wisp tui --profile' or omit the subcommand", param_hint="--profile"
            )
        if auto_command_read_dirs:
            raise typer.BadParameter(
                "pass this option after 'wisp tui' or with --mode tui/rpc",
                param_hint="--auto-command-read-dir",
            )
        if cwd is not None:
            raise typer.BadParameter(
                "pass this option with --mode rpc",
                param_hint="--cwd",
            )
        return

    effort = None
    if profile is not None:
        if model is not None or provider not in {None, "openai", "openai-codex"}:
            raise typer.BadParameter(
                "choose a profile without --model and use only openai-codex or openai",
                param_hint="--profile",
            )
        provider = provider or "openai-codex"
        model, effort = _profile_selection(profile)

    console = Console(stderr=True)
    # Explicit CLI/env modes still win; only a bare interactive terminal defaults
    # to the Rust TUI before trust and project config are resolved.
    mode_was_provided = _option_was_provided(ctx, "mode")
    bare_interactive_invocation = (
        prompt is None
        and (profile is not None or not _has_callback_cli_args(ctx))
        and _terminal_is_interactive()
    )
    resolved_mode = _resolve_cli_mode(
        OutputMode.tui if bare_interactive_invocation else mode,
        prompt=prompt,
        mode_was_provided=mode_was_provided,
        console=console,
    )
    resolved_all_tools = all_tools
    if resolved_mode is OutputMode.tui:
        # Every interactive TUI path defaults to the full toolset, matching the
        # dedicated `tui` command. An explicit --all-tools/--no-all-tools still wins.
        if not _option_was_provided(ctx, "all_tools"):
            resolved_all_tools = True

    rpc_handshake_complete = False
    rpc_negotiated_capabilities: tuple[str, ...] = ()
    if resolved_mode is OutputMode.rpc:
        import anyio

        from wisp.rpc.protocol import RpcHandshakeAccepted

        from . import rpc as _cli_rpc

        handshake = anyio.run(_cli_rpc._negotiate_rpc_connection)
        if not handshake:
            return
        rpc_handshake_complete = True
        if isinstance(handshake, RpcHandshakeAccepted):
            rpc_negotiated_capabilities = handshake.capabilities

    auto_command_read_dir = _select_auto_command_read_dir(
        auto_command_read_dirs, mode=resolved_mode, console=console
    )
    if cwd is not None and resolved_mode is not OutputMode.rpc:
        _exit_with_error(
            "--cwd applies only to --mode rpc",
            mode=resolved_mode,
            console=console,
        )
    if (
        prompt is None
        and resolved_mode not in {OutputMode.rpc, OutputMode.tui}
        and not _has_callback_cli_args(ctx)
    ):
        typer.echo(ctx.get_help())
        raise typer.Exit(0)

    if resolved_mode is OutputMode.rpc:
        if prompt is not None:
            _exit_with_error(
                "--prompt is not used with --mode rpc; send prompt commands on stdin",
                mode=resolved_mode,
                console=console,
            )
    elif resolved_mode is OutputMode.tui:
        if prompt is not None:
            _exit_with_error(
                "--prompt is not used with --mode tui; enter prompts in the TUI",
                mode=resolved_mode,
                console=console,
            )
    elif prompt is None:
        # Keep direct calls to the callback friendly in tests or embedded usage.
        raise typer.Exit(0)

    _validate_session_and_iteration_options(
        resume=resume,
        continue_latest=continue_latest,
        max_tool_iterations=max_tool_iterations,
        mode=resolved_mode,
        console=console,
    )
    if timeout is not None:
        if resolved_mode in {OutputMode.rpc, OutputMode.tui}:
            _exit_with_error(
                "--timeout applies only to --prompt runs",
                mode=resolved_mode,
                console=console,
            )
        if not timeout > 0:
            _exit_with_error("--timeout must be positive", mode=resolved_mode, console=console)

    # Resolve project trust and gate project-local config (the .wisp/settings.json
    # layer) on it: an untrusted repo must not be able to redirect the credential
    # file or override user defaults. Trust is read from safe sources only — the
    # global store and the real-env WISP_TRUST — never from project-controlled files.
    # Print/JSON and TUI resolve interactively here (the prompt goes to stderr,
    # keeping JSON stdout clean and ensuring TUI trust is decided before the UI or
    # RPC subprocess starts). Standalone RPC prompts out-of-band.
    from wisp.coding.prompt.project_root import resolve_project_context_root
    from wisp.config.runtime import WispConfig

    resolved_cwd = _resolve_startup_cwd(cwd, mode=resolved_mode, console=console)
    try:
        project_context_root = resolve_project_context_root(resolved_cwd)
    except (OSError, ValueError) as exc:
        _exit_with_error(str(exc), mode=resolved_mode, console=console)
    startup_preview = (
        ctx.find_object(StartupPreviewPipe) if resolved_mode is OutputMode.rpc else None
    )
    preview_workspace = None
    if startup_preview is not None or (
        resolved_mode is OutputMode.tui and (resume is not None or continue_latest)
    ):
        preview_workspace = PreviewWorkspace.capture(project_context_root, resolved_cwd)
    if resolved_mode is OutputMode.rpc:
        trusted = _cli_trust.trusted_noninteractive(project_context_root)
    else:
        trusted = _resolve_cli_trust(project_context_root).trusted

    try:
        config = WispConfig.from_env(
            provider=provider,
            model=model,
            effort=effort,
            session_dir=session_dir,
            auth_path=auth_file,
            project_dir=project_context_root,
            trusted=trusted,
        )
    except (OSError, ValueError) as exc:
        _exit_with_error(str(exc), mode=resolved_mode, console=console)
    try:
        if resolved_mode is OutputMode.rpc:
            from wisp.rpc.configuration import _ConfigOverrides

            from . import rpc as _cli_rpc

            config_overrides = _ConfigOverrides(
                provider=provider,
                model=model,
                effort=effort,
                session_dir=session_dir,
                auth_path=auth_file,
            )
            if startup_preview is not None and (
                not startup_preview.matches_workspace(preview_workspace)
                or preview_workspace != PreviewWorkspace.current()
            ):
                startup_preview.stream.close()
                startup_preview = None
            anyio.run(
                partial(
                    _cli_rpc._run_rpc,
                    config,
                    resolved_all_tools,
                    allow_read_tools,
                    tuple(allow_tool or ()),
                    resume,
                    continue_latest,
                    approve_unsafe_tools,
                    max_tool_iterations,
                    trusted,
                    config_overrides,
                    project_context_root,
                    handshake_complete=rpc_handshake_complete,
                    negotiated_capabilities=rpc_negotiated_capabilities,
                    startup_preview=startup_preview,
                    auto_command_read_dir=auto_command_read_dir,
                    cwd=resolved_cwd,
                )
            )
        elif resolved_mode is OutputMode.tui:
            _run_tui_from_cli_options(
                config=config,
                all_tools=resolved_all_tools,
                allow_read_tools=allow_read_tools,
                allowed_tools=tuple(allow_tool or ()),
                resume=resume,
                continue_latest=continue_latest,
                approve_unsafe_tools=approve_unsafe_tools,
                max_tool_iterations=max_tool_iterations,
                project_trusted=trusted,
                preview_workspace=preview_workspace if trusted else None,
                auto_command_read_dir=auto_command_read_dir,
                # Forward the user's explicit --provider/--model/--session-dir/--auth-file
                # (each None unless set) so `--mode tui` honors them; the launcher
                # does not launder the resolved config into flags.
                user_provider=provider,
                user_model=model,
                user_session_dir=session_dir,
                user_auth_file=auth_file,
            )
        else:
            import anyio

            from wisp.cli.deadline import DEADLINE_EXIT_CODE, RunDeadline

            assert prompt is not None
            deadline = (
                RunDeadline(
                    timeout,
                    report=partial(_report_deadline, mode=resolved_mode, console=console),
                )
                if timeout is not None
                else None
            )
            anyio.run(
                partial(
                    _run_print,
                    prompt,
                    config,
                    resolved_all_tools,
                    allow_read_tools,
                    tuple(allow_tool or ()),
                    resume,
                    continue_latest,
                    approve_unsafe_tools,
                    max_tool_iterations,
                    resolved_mode,
                    trusted,
                    project_context_root,
                    deadline=deadline,
                )
            )
            if deadline is not None and deadline.stopped:
                raise typer.Exit(DEADLINE_EXIT_CODE)
    except Exception as exc:
        if isinstance(exc, typer.Exit):
            raise
        from wisp.auth.storage import AuthStorageError
        from wisp.events import ErrorEvent
        from wisp.providers.base import ProviderError
        from wisp.rpc.errors import RpcOutputAlreadyReportedError
        from wisp.runtime.registry import UnknownProviderError, UnknownToolError
        from wisp.sessions.errors import SessionError
        from wisp.tools.result import ToolError

        from .types import _RenderedPrintError

        if isinstance(exc, RpcOutputAlreadyReportedError):
            raise typer.Exit(1) from exc
        handled_errors: tuple[type[Exception], ...] = (
            AuthStorageError,
            ProviderError,
            SessionError,
            ToolError,
            UnknownProviderError,
            UnknownToolError,
        )
        if resolved_mode is OutputMode.rpc:
            handled_errors = (*handled_errors, ValueError)
        if not isinstance(exc, handled_errors):
            raise
        if isinstance(exc, _RenderedPrintError):
            pass
        elif resolved_mode is OutputMode.rpc:
            from . import rpc as _cli_rpc

            _cli_rpc._write_startup_error(str(exc))
        elif _writes_json_events(resolved_mode):
            _write_json_event(ErrorEvent(message=str(exc)))
        else:
            console.print(f"[red]error:[/red] {exc}")
        raise typer.Exit(1) from exc


@app.command("tui")
def tui_command(
    profile: _Profile = None,
    session_dir: Annotated[
        Path | None,
        typer.Option(help="Directory for JSONL session files."),
    ] = None,
    auth_file: Annotated[
        Path | None,
        typer.Option(help="Path to Wisp's private provider auth JSON file."),
    ] = None,
    all_tools: Annotated[
        bool,
        typer.Option(
            "--all-tools/--no-all-tools",
            help="Expose the full tool registry (default on; unsafe calls still prompt).",
        ),
    ] = True,
    allow_read_tools: Annotated[
        bool,
        typer.Option(help="Expose sandboxed read-only tools in agent modes."),
    ] = False,
    allow_tool: Annotated[
        list[str] | None,
        typer.Option(
            "--allow-tool",
            help="Expose a specific tool in agent modes. Can be repeated.",
        ),
    ] = None,
    resume: Annotated[
        str | None,
        typer.Option(
            "--resume", help="Continue a session by JSONL path, filename, id, or id prefix."
        ),
    ] = None,
    continue_latest: Annotated[
        bool,
        typer.Option("--continue", help="Continue the latest session in the session directory."),
    ] = False,
    approve_unsafe_tools: Annotated[
        bool,
        typer.Option(
            "--yes",
            "--allow-unsafe-tool-execution",
            help="Approve non-interactive execution of mutating and command tools.",
        ),
    ] = False,
    max_tool_iterations: Annotated[
        int | None,
        typer.Option(
            "--max-tool-iterations",
            help="Optional cap on model/tool rounds. Defaults to uncapped.",
        ),
    ] = None,
    auto_command_read_dirs: _AutoCommandReadDirs = None,
) -> None:
    """Start Wisp's terminal interface."""

    from wisp.coding.prompt.project_root import resolve_project_context_root
    from wisp.config.runtime import WispConfig

    console = Console(stderr=True)
    auto_command_read_dir = _select_auto_command_read_dir(
        auto_command_read_dirs, mode=OutputMode.tui, console=console
    )
    # Resolve trust before config, preflight, or terminal UI startup. The persisted
    # decision is then observed by the RPC subprocess, so normal TUI launches never
    # enter the terminal interface with project trust still undecided.
    cwd = Path.cwd()
    project_context_root = resolve_project_context_root(cwd)
    preview_workspace = (
        PreviewWorkspace.capture(project_context_root, cwd)
        if resume is not None or continue_latest
        else None
    )
    trusted = _resolve_cli_trust(project_context_root).trusted
    _validate_session_and_iteration_options(
        resume=resume,
        continue_latest=continue_latest,
        max_tool_iterations=max_tool_iterations,
        mode=OutputMode.text,
        console=console,
    )
    provider = "openai-codex" if profile is not None else None
    model, effort = _profile_selection(profile) if profile is not None else (None, None)
    try:
        config = WispConfig.from_env(
            provider=provider,
            model=model,
            effort=effort,
            session_dir=session_dir,
            auth_path=auth_file,
            project_dir=project_context_root,
            trusted=trusted,
        )
        _run_tui_from_cli_options(
            config=config,
            all_tools=all_tools,
            allow_read_tools=allow_read_tools,
            allowed_tools=tuple(allow_tool or ()),
            resume=resume,
            continue_latest=continue_latest,
            approve_unsafe_tools=approve_unsafe_tools,
            max_tool_iterations=max_tool_iterations,
            project_trusted=trusted,
            preview_workspace=preview_workspace if trusted else None,
            auto_command_read_dir=auto_command_read_dir,
            user_provider=provider,
            user_model=model,
            # These default to None on the `tui` command, so they are non-None only when
            # the user explicitly set them — exactly the values that should override a
            # trusted project's settings in the RPC subprocess.
            user_session_dir=session_dir,
            user_auth_file=auth_file,
        )
    except Exception as exc:
        if isinstance(exc, typer.Exit):
            raise
        from wisp.providers.base import ProviderError
        from wisp.runtime.registry import UnknownProviderError, UnknownToolError
        from wisp.sessions.errors import SessionError
        from wisp.tools.result import ToolError

        if not isinstance(
            exc,
            (
                ProviderError,
                SessionError,
                ToolError,
                UnknownProviderError,
                UnknownToolError,
                ValueError,
            ),
        ):
            raise
        console.print(f"[red]error:[/red] {exc}")
        raise typer.Exit(1) from exc


def main() -> None:
    """Console-script entry point."""

    app()


def _resolve_startup_cwd(requested_cwd: Path | None, *, mode: OutputMode, console: Console) -> Path:
    """Resolve and validate the startup workspace directory without mutating OS cwd."""

    if requested_cwd is None:
        try:
            return Path.cwd()
        except OSError as exc:
            _exit_with_error(
                f"Could not resolve working directory: {exc}",
                mode=mode,
                console=console,
            )
    candidate = requested_cwd.expanduser()
    if not candidate.is_absolute():
        try:
            candidate = Path.cwd() / candidate
        except OSError as exc:
            _exit_with_error(
                f"Could not resolve working directory: {exc}",
                mode=mode,
                console=console,
            )
    try:
        info = candidate.stat()
    except OSError:
        _exit_with_error(
            f"Working directory does not exist or is unreadable: {requested_cwd}",
            mode=mode,
            console=console,
        )
    if not stat.S_ISDIR(info.st_mode):
        _exit_with_error(
            f"Working directory is not a directory: {requested_cwd}",
            mode=mode,
            console=console,
        )
    try:
        return candidate.resolve(strict=True)
    except OSError as exc:
        _exit_with_error(
            f"Working directory could not be resolved: {requested_cwd} ({exc})",
            mode=mode,
            console=console,
        )


def _select_auto_command_read_dir(
    paths: list[Path] | None, *, mode: OutputMode, console: Console
) -> Path | None:
    if not paths:
        return None
    if mode not in {OutputMode.tui, OutputMode.rpc}:
        _exit_with_error(
            "--auto-command-read-dir applies only to TUI and RPC",
            mode=mode,
            console=console,
        )
    if len(paths) > 1:
        _exit_with_error(
            "--auto-command-read-dir can only be used once",
            mode=mode,
            console=console,
        )
    return paths[0]


def _validate_session_and_iteration_options(
    *,
    resume: str | None,
    continue_latest: bool,
    max_tool_iterations: int | None,
    mode: OutputMode,
    console: Console,
) -> None:
    """Validate options shared by the callback and the `tui` subcommand."""

    if resume is not None and continue_latest:
        _exit_with_error(
            "use either --resume or --continue, not both",
            mode=mode,
            console=console,
        )
    if max_tool_iterations is not None and max_tool_iterations < 0:
        _exit_with_error(
            "--max-tool-iterations must be non-negative",
            mode=mode,
            console=console,
        )


def _run_tui_from_cli_options(
    *,
    config: WispConfig,
    all_tools: bool,
    allow_read_tools: bool,
    allowed_tools: tuple[str, ...],
    resume: str | None,
    continue_latest: bool,
    approve_unsafe_tools: bool,
    max_tool_iterations: int | None,
    project_trusted: bool,
    preview_workspace: PreviewWorkspace | None = None,
    user_provider: str | None = None,
    user_model: str | None = None,
    user_session_dir: Path | None = None,
    user_auth_file: Path | None = None,
    auto_command_read_dir: Path | None = None,
) -> None:
    from wisp.cli.native_tui.launch import TuiOptions
    from wisp.cli.native_tui.rust_launcher import RustTuiLaunchError, run_rust_tui

    try:
        status = run_rust_tui(
            TuiOptions(
                config=config,
                all_tools=all_tools,
                allow_read_tools=allow_read_tools,
                allowed_tools=allowed_tools,
                resume=resume,
                continue_latest=continue_latest,
                approve_unsafe_tools=approve_unsafe_tools,
                max_tool_iterations=max_tool_iterations,
                project_trusted=project_trusted,
                preview_workspace=preview_workspace,
                user_provider=user_provider,
                user_model=user_model,
                user_session_dir=user_session_dir,
                user_auth_file=user_auth_file,
                auto_command_read_dir=auto_command_read_dir,
            )
        )
    except RustTuiLaunchError as exc:
        typer.echo(f"error: {exc}", err=True)
        raise typer.Exit(1) from exc
    if status != 0:
        typer.echo(f"error: Rust TUI exited with status {status}", err=True)
        raise typer.Exit(status if 1 <= status <= 255 else 1)


async def _run_print(
    prompt: str,
    config: WispConfig,
    all_tools: bool = False,
    allow_read_tools: bool = False,
    allowed_tools: tuple[str, ...] = (),
    resume: str | None = None,
    continue_latest: bool = False,
    approve_unsafe_tools: bool = False,
    max_tool_iterations: int | None = None,
    mode: OutputMode = OutputMode.text,
    trusted: bool = False,
    project_context_root: Path | None = None,
    *,
    deadline: RunDeadline | None = None,
) -> None:
    if TYPE_CHECKING:
        runtime_builder = build_runtime_for_config
    else:
        runtime_builder = sys.modules[__name__].build_runtime_for_config
    runtime_params = inspect.signature(runtime_builder).parameters
    runtime_kwargs: dict[str, Any] = {}
    if "project_root" in runtime_params:
        runtime_kwargs["project_root"] = project_context_root
    if "trusted" in runtime_params:
        runtime_kwargs["trusted"] = trusted
    runtime = await runtime_builder(config, **runtime_kwargs)
    try:
        work = partial(
            _run_print_with_runtime,
            prompt,
            config,
            runtime,
            all_tools=all_tools,
            allow_read_tools=allow_read_tools,
            allowed_tools=allowed_tools,
            resume=resume,
            continue_latest=continue_latest,
            approve_unsafe_tools=approve_unsafe_tools,
            max_tool_iterations=max_tool_iterations,
            mode=mode,
            trusted=trusted,
            project_context_root=project_context_root,
            deadline=deadline,
        )
        if deadline is None:
            await work()
        else:
            await deadline.run(work)
    finally:
        await runtime.aclose()


def _report_deadline(message: str, *, mode: OutputMode, console: Console) -> None:
    if _writes_json_events(mode):
        from wisp.events import ErrorEvent

        _write_json_event(ErrorEvent(message=message))
    else:
        console.print(f"error: {message}", markup=False)


async def _run_print_with_runtime(
    prompt: str,
    config: WispConfig,
    runtime: WispRuntime,
    *,
    all_tools: bool = False,
    allow_read_tools: bool = False,
    allowed_tools: tuple[str, ...] = (),
    resume: str | None = None,
    continue_latest: bool = False,
    approve_unsafe_tools: bool = False,
    max_tool_iterations: int | None = None,
    mode: OutputMode = OutputMode.text,
    trusted: bool = False,
    project_context_root: Path | None = None,
    deadline: RunDeadline | None = None,
) -> None:
    from wisp.coding import CodingSession, resolve_coding_session_configuration
    from wisp.events import (
        CompactionCompleted,
        CompactionStarted,
        ErrorEvent,
        MessageCompleted,
        MessageDelta,
    )
    from wisp.providers.base import ProviderError
    from wisp.sessions.jsonl import JsonlSessionStore
    from wisp.skills.lifecycle import discover_skill_catalog
    from wisp.tools.selection import select_session, select_tools, tool_approval_policy

    sessions = JsonlSessionStore(config.session_dir)
    session = select_session(sessions, resume=resume, continue_latest=continue_latest)
    history = session.read_context_messages() if session is not None else ()
    skill_catalog = await discover_skill_catalog(
        project_root=project_context_root,
        trusted=trusted,
        protected_paths=config.protected_paths,
    )
    initial_configuration = resolve_coding_session_configuration(
        config,
        providers=runtime.providers,
        models=runtime.models,
        trusted=trusted,
        project_root=project_context_root,
        skill_catalog=skill_catalog,
    )
    agent = CodingSession.from_configuration(
        initial_configuration,
        sessions=sessions,
        events=runtime.events,
        tool_registry=select_tools(
            runtime.tools,
            all_tools=all_tools,
            allow_read_tools=allow_read_tools,
            allowed_tools=allowed_tools,
            ignored_unknown_prefixes=runtime.unavailable_tool_prefixes,
        ),
        tool_approval_policy=tool_approval_policy(approve_unsafe_tools),
        max_tool_iterations=max_tool_iterations,
        project_context_root=project_context_root,
        mcp_tool_exposure=config.mcp_tool_exposure,
        codemode=config.codemode,
        codemode_presentation=config.codemode_presentation,
        subagents=config.subagents,
        subagent_model=config.subagent_model,
        mcp_server_connected=runtime.mcp_server_connected,
    )
    if deadline is not None:
        deadline.attach(agent)

    async def write_live_event(event: WispEvent) -> None:
        _write_json_event(event)

    # JSON output is the full event stream, transient tool progress included; text
    # output does not show progress.
    events = agent.run(
        prompt,
        session=session,
        history=history,
        live_event_sink=write_live_event if mode is OutputMode.json else None,
    )
    if mode is OutputMode.json:
        for event in runtime.startup_events:
            _write_json_event(event)
        await _render_json_events(events)
        return

    event_console = Console(stderr=True, soft_wrap=True)
    for event in runtime.startup_events:
        if isinstance(event, ErrorEvent):
            event_console.print(f"error: {event.message}", markup=False)
        else:
            _render_print_event(event, event_console)
    wrote_tokens = False
    stdout_line_terminated = False
    streamed_text_for_message = False
    stderr_needs_separator = False
    failure_message: str | None = None
    failure_was_rendered = False
    rendered_overflow_failures: set[str] = set()
    try:
        async for event in events:
            if isinstance(event, MessageDelta) and event.content_kind == "text":
                if event.delta:
                    sys.stdout.write(event.delta)
                    sys.stdout.flush()
                    wrote_tokens = True
                    stdout_line_terminated = False
                    streamed_text_for_message = True
                    stderr_needs_separator = True
            elif isinstance(event, MessageCompleted):
                if not streamed_text_for_message and event.content:
                    sys.stdout.write(event.content)
                    sys.stdout.flush()
                    wrote_tokens = True
                    stdout_line_terminated = False
                    stderr_needs_separator = True
                streamed_text_for_message = False
                cache = _cli_output._format_cache_usage(config.provider, event.usage)
                if event.cost is not None or cache:
                    if stderr_needs_separator:
                        event_console.print()
                        stderr_needs_separator = False
                    if event.cost is not None:
                        event_console.print(_format_usage_cost(event.cost), markup=False)
                    if cache:
                        event_console.print(cache, markup=False)
            elif isinstance(event, ErrorEvent):
                failure_message = event.message
                failure_was_rendered = event.message in rendered_overflow_failures
            else:
                line = _print_event_line(event)
                if stderr_needs_separator and line is not None:
                    if isinstance(event, CompactionStarted) and event.reason in {
                        "threshold",
                        "overflow",
                    }:
                        sys.stdout.write("\n")
                        sys.stdout.flush()
                        stdout_line_terminated = True
                    else:
                        event_console.print()
                    stderr_needs_separator = False
                _render_print_event(event, event_console)
                if (
                    isinstance(event, CompactionCompleted)
                    and event.reason == "overflow"
                    and not event.will_retry
                    and line is not None
                ):
                    rendered_overflow_failures.add(line)
    except Exception:
        if failure_message is None:
            raise

    if wrote_tokens and not stdout_line_terminated:
        sys.stdout.write("\n")
    # A run stopped by its deadline ends as cancelled; the deadline message says why.
    if failure_message is not None and not (deadline is not None and deadline.stopped):
        if failure_was_rendered:
            from .types import _RenderedPrintError

            raise _RenderedPrintError(failure_message)
        raise ProviderError(failure_message)
