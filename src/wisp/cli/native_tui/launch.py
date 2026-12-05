"""Native TUI launch options and trust-safe RPC subprocess arguments."""

from __future__ import annotations

import json
import os
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING

from wisp.cli.startup_pipe import PreviewWorkspace
from wisp.providers.names import BUILTIN_PROVIDER_NAMES

if TYPE_CHECKING:
    from wisp.config.runtime import WispConfig
    from wisp.runtime.extensions import build_runtime as build_runtime


def __getattr__(name: str) -> object:
    if name == "build_runtime":
        from wisp.runtime.extensions import build_runtime

        globals()[name] = build_runtime
        return build_runtime
    raise AttributeError(f"module {__name__!r} has no attribute {name!r}")


@dataclass(frozen=True)
class TuiOptions:
    """Options used to start the Wisp TUI shell.

    ``config`` is the parent's startup view of configuration, used for preflight
    validation. It is deliberately **not** serialized into the
    RPC subprocess's arguments: the subprocess owns config resolution and receives
    the trust decision resolved by the parent before TUI startup, so a trusted
    project's ``.wisp/settings.json`` can set provider / model / session dir / auth
    file consistently in both processes. Only values the *user* set
    explicitly on the command (``user_provider`` / ``user_model`` / ``user_session_dir``
    / ``user_auth_file``) are forwarded, since those are legitimate highest-precedence
    overrides the subprocess cannot re-derive.

    ``config.effort``, unlike ``config.provider``/``config.model``/``config.session_dir``/
    ``config.auth_path`` above, IS forwarded to the subprocess (as a ``WISP_EFFORT``
    env var, in ``_rpc_env``) -- effort is never trust-gated (see
    ``resolve_settings``), so it already resolves identically in both processes
    regardless of trust, and carries none of the precedence-inversion risk
    forwarding a trust-gated field would. Without this, a caller that sets
    ``config.effort`` directly (bypassing ``WISP_EFFORT``/the settings file
    entirely -- e.g. an embedder constructing
    ``TuiOptions(config=WispConfig(effort=...))``) would leave the subprocess
    without the selected effort for prompts.

    ``config.openai_compatible`` is also forwarded through a dedicated structured
    environment value. The endpoint is user-only, so forwarding the resolved value is
    safe and ensures direct embedders configure the RPC subprocess consistently.

    ``project_trusted`` carries the parent CLI's already-resolved decision into the
    child process. It remains optional for direct launcher callers so the RPC
    backend can request trust when no parent decision was supplied.
    """

    config: WispConfig
    all_tools: bool = False
    allow_read_tools: bool = False
    allowed_tools: tuple[str, ...] = ()
    resume: str | None = None
    continue_latest: bool = False
    approve_unsafe_tools: bool = False
    max_tool_iterations: int | None = None
    project_trusted: bool | None = None
    user_provider: str | None = None
    user_model: str | None = None
    user_session_dir: Path | None = None
    user_auth_file: Path | None = None
    auto_command_read_dir: Path | None = None
    preview_workspace: PreviewWorkspace | None = None


async def _preflight_tui_options(options: TuiOptions) -> Path | None:
    compatible = options.config.openai_compatible
    known_providers = (
        BUILTIN_PROVIDER_NAMES | {compatible.provider_name}
        if compatible is not None
        else BUILTIN_PROVIDER_NAMES
    )
    needs_runtime_check = (
        bool(options.allowed_tools) or options.config.provider not in known_providers
    )
    if needs_runtime_check:
        from wisp.runtime.registry import UnknownProviderError, UnknownToolError

        if TYPE_CHECKING:
            runtime_builder = build_runtime
        else:
            runtime_builder = sys.modules[__name__].build_runtime
        runtime = await runtime_builder(
            auth_path=options.config.auth_path,
            retry_policy=options.config.retry_policy,
            codex_read_timeout_seconds=options.config.codex_read_timeout_seconds,
            openai_compatible=options.config.openai_compatible,
        )
        try:
            if not runtime.providers.is_registered(options.config.provider):
                raise UnknownProviderError(options.config.provider)
            effective_mcp_servers = options.config.mcp_servers
            if any(tool_name.startswith("mcp__") for tool_name in options.allowed_tools):
                from functools import partial

                import anyio

                from wisp.coding.prompt import resolve_project_context_root
                from wisp.plugins.mcp import load_effective_mcp_servers
                from wisp.plugins.models import PluginError

                project_root = (
                    resolve_project_context_root(Path.cwd()) if options.project_trusted else None
                )
                try:
                    effective_mcp_servers = await anyio.to_thread.run_sync(
                        partial(
                            load_effective_mcp_servers,
                            user_servers=options.config.mcp_servers,
                            project_root=project_root,
                            trusted=bool(options.project_trusted),
                        )
                    )
                except (PluginError, OSError):
                    effective_mcp_servers = options.config.mcp_servers
            prefixes = tuple(f"mcp__{server.name}__" for server in effective_mcp_servers)
            for tool_name in set(options.allowed_tools):
                try:
                    runtime.tools.get(tool_name)
                except UnknownToolError:
                    if not tool_name.startswith(prefixes):
                        raise
        finally:
            await runtime.aclose()

    if options.resume is None and not options.continue_latest:
        return None

    from wisp.sessions.jsonl import JsonlSessionStore
    from wisp.tools.selection import select_session

    session = select_session(
        JsonlSessionStore(options.config.session_dir),
        resume=options.resume,
        continue_latest=options.continue_latest,
    )
    return session.path if session is not None else None


def _rpc_command(options: TuiOptions, *, preview_fd: int | None = None) -> tuple[str, ...]:
    # Do NOT pass --provider / --model / --session-dir / --auth-file from the resolved
    # config: those are trust-gated (a trusted project's settings.json may set them), and
    # the subprocess resolves them itself using the parent's process-scoped trust decision.
    # Forwarding the parent's resolved values as CLI flags would outrank project settings (CLI is
    # highest precedence) and defeat the whole gate. Only forward the user's explicit
    # overrides, which the subprocess cannot otherwise know about.
    command: list[str] = [
        sys.executable,
        # A backend holding the preview reader must not import a project-local
        # wisp package merely because the project is its working directory.
        *(("-P",) if preview_fd is not None else ()),
        "-m",
        "wisp",
        "--mode",
        "rpc",
    ]
    if preview_fd is not None:
        assert options.preview_workspace is not None
        command.append(options.preview_workspace.fd_argument(preview_fd))
    if options.user_provider is not None:
        command.extend(("--provider", options.user_provider))
    if options.user_model is not None:
        command.extend(("--model", options.user_model))
    if options.user_session_dir is not None:
        command.extend(("--session-dir", str(options.user_session_dir)))
    if options.user_auth_file is not None:
        command.extend(("--auth-file", str(options.user_auth_file)))
    if options.resume is not None:
        command.extend(("--resume", options.resume))
    if options.continue_latest:
        command.append("--continue")
    if options.all_tools:
        command.append("--all-tools")
    if options.allow_read_tools:
        command.append("--allow-read-tools")
    for tool_name in options.allowed_tools:
        command.extend(("--allow-tool", tool_name))
    if options.approve_unsafe_tools:
        command.append("--yes")
    if options.max_tool_iterations is not None:
        command.extend(("--max-tool-iterations", str(options.max_tool_iterations)))
    if options.auto_command_read_dir is not None:
        command.extend(("--auto-command-read-dir", str(options.auto_command_read_dir)))
    return tuple(command)


def _rpc_env(options: TuiOptions | None = None) -> dict[str, str]:
    env = dict(os.environ)
    if options is not None and options.project_trusted is not None:
        env["WISP_TRUST"] = "1" if options.project_trusted else "0"
    if options is not None and options.config.effort is not None:
        # Safe to forward the resolved value directly, unlike provider/model/
        # session_dir/auth_file (never sent as CLI args/env here) -- effort is
        # never trust-gated, so it already resolves identically in both
        # processes regardless of trust (see TuiOptions's docstring).
        env["WISP_EFFORT"] = options.config.effort
    if options is not None:
        if options.config.openai_compatible is not None:
            from wisp.config.runtime import OPENAI_COMPATIBLE_CONFIG_ENV

            env[OPENAI_COMPATIBLE_CONFIG_ENV] = json.dumps(
                options.config.openai_compatible.model_dump(mode="json"),
                separators=(",", ":"),
                sort_keys=True,
            )
        env["WISP_CODEX_READ_TIMEOUT_SECONDS"] = str(options.config.codex_read_timeout_seconds)
        env["WISP_CONTEXT_RESERVE_TOKENS"] = str(options.config.context_reserve_tokens)
        env["WISP_AUTO_COMPACTION"] = "1" if options.config.auto_compaction_enabled else "0"
        env["WISP_WEB_SEARCH"] = "1" if options.config.web_search else "0"
    return env


def _stdin_is_interactive() -> bool:
    isatty = getattr(sys.stdin, "isatty", None)
    return bool(isatty and isatty())


def _stdout_is_interactive() -> bool:
    isatty = getattr(sys.stdout, "isatty", None)
    return bool(isatty and isatty())


def _stdio_is_interactive() -> bool:
    return _stdin_is_interactive() and _stdout_is_interactive()
