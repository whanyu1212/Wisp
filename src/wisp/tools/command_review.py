"""Conservative command-review eligibility, not a shell sandbox or safe-prefix grant."""

from __future__ import annotations

import math
import os
import re
from collections.abc import Callable, Mapping
from copy import deepcopy
from functools import cache
from pathlib import Path
from typing import TYPE_CHECKING, Protocol

from wisp.tools.context import ToolContext
from wisp.tools.files.paths import is_protected_path
from wisp.tools.result import ToolError
from wisp.tools.shell.command_syntax import (
    ShellSyntaxRejection,
    is_read_only_git,
    is_read_only_inspection,
    is_read_only_pipe_filter,
    parse_shell_pipelines,
    unwrap_python_runner,
)
from wisp.tools.shell.external_reads import ExternalCommandRead, is_private_command_path
from wisp.tools.shell.tool import BashTool
from wisp.tools.shell.working_directory import command_context
from wisp.trust.scope import is_broad_root

if TYPE_CHECKING:
    from jsonschema import Draft202012Validator

    from wisp.events import ToolApprovalReviewed

MAX_REVIEW_COMMAND_CHARS = 4_000
MAX_REVIEW_REQUEST_CHARS = 12_000
# Capture the built-in contract before tools are exposed to extensions.
_BASH_INPUT_SCHEMA = deepcopy(BashTool.input_schema)
_REVIEW_ARGUMENTS = frozenset(
    {
        "operation",
        "command",
        "cwd",
        "timeout",
        "lifetime_seconds",
        "yield_seconds",
        "notify_on_exit",
        "until",
    }
)
_CREDENTIAL_OPTION = re.compile(r"password|token|secret|api[-_]?key|credential|authorization", re.I)
_SCRIPTS = frozenset(
    {"test", "build", "lint", "check", "typecheck", "format:check", "verify:browser"}
)
# These options can redirect execution, disclose private configuration, write to
# an unexpected destination, or turn an otherwise ordinary invocation into code.
_SENSITIVE_OPTIONS = frozenset(
    {
        "-c",
        "-g",
        "-o",
        "--config",
        "--config-file",
        "--config-env",
        "--exec-path",
        "--git-dir",
        "--work-tree",
        "--output",
        "--output-file",
        "--prefix",
        "--global",
        "--script-shell",
        "--ext-diff",
        "--no-verify",
        "--eval",
        "--exec",
        "--execute",
        "--require",
        "--import",
        "--install-types",
        "--publish",
        "--upload",
    }
)
_LONG_SENSITIVE_OPTIONS = tuple(option for option in _SENSITIVE_OPTIONS if option.startswith("--"))
# Per-runner allowlists for short option clusters (zero-argument boolean flags only)
# and strict value-taking short options that cannot pass paths or config overrides.
_SAFE_SHORT_FLAG_CLUSTERS: dict[str, frozenset[str]] = {
    "pytest": frozenset("qvxls"),
    "unittest": frozenset("vqf"),
    "cargo": frozenset("qv"),
    "ruff": frozenset("qvs"),
    "mypy": frozenset("v"),
    "ty": frozenset("qv"),
    "pyright": frozenset("v"),
    "git_status": frozenset("sb"),
    "git_log": frozenset("p"),
    "git_grep": frozenset("nEiFwvlhq"),
    "git_branch": frozenset("arv"),
    "head": frozenset("qv"),
    "tail": frozenset("qv"),
    "wc": frozenset("lwmL"),
    "cut": frozenset("s"),
    "sort": frozenset("rnufVhbisMd"),
    "uniq": frozenset("dDui"),
    "tr": frozenset("dst"),
    "grep": frozenset("EFinvlLwxqsh"),
    "rg": frozenset("nNiFwlvqSs"),
    "jq": frozenset("resSM"),
    "ls": frozenset("laAh1RtrSdF"),
    "cat": frozenset("nbsvet"),
    "diff": frozenset("uqswbiy"),
    "file": frozenset("biI"),
}
_SAFE_SHORT_VALUE_OPTIONS: dict[str, tuple[re.Pattern[str], ...]] = {
    "pytest": (
        re.compile(r"^-r[fEsxXpPwaAN]+$"),
        re.compile(r"^-n(?:[0-9]+|auto|logical)$"),
    ),
    "cargo": (re.compile(r"^-j[0-9]+$"),),
    "git_log": (re.compile(r"^-n[0-9]+$"),),
    "git_grep": (re.compile(r"^-[ABCm][0-9]+$"),),
    "head": (re.compile(r"^-[0-9]+$"), re.compile(r"^-n[0-9]+$")),
    "tail": (re.compile(r"^-[0-9]+$"), re.compile(r"^-n\+?[0-9]+$")),
    "cut": (
        re.compile(r"^-f[0-9,-]+$"),
        re.compile(r"^-b[0-9,-]+$"),
        re.compile(r"^-d[^/]$"),
    ),
    "sort": (re.compile(r"^-k[0-9.,a-zA-Z]+$"),),
    "grep": (re.compile(r"^-[ABCm][0-9]+$"),),
    "rg": (re.compile(r"^-[ABCm][0-9]+$"),),
    "diff": (re.compile(r"^-U[0-9]+$"),),
}


class CommandReviewer(Protocol):
    """Evaluate one exact proposal without running tools or granting future calls."""

    async def review(
        self,
        *,
        call_id: str,
        arguments: Mapping[str, object],
        context: ToolContext,
        still_authorized: Callable[[], bool],
    ) -> ToolApprovalReviewed:
        """Return an auditable Allow, Ask, or Deny for this call only."""
        ...


@cache
def _bash_argument_validator() -> Draft202012Validator:
    from jsonschema import Draft202012Validator

    return Draft202012Validator(_BASH_INPUT_SCHEMA)


def command_review_objection(
    arguments: Mapping[str, object],
    context: ToolContext,
    *,
    external_read: ExternalCommandRead | None = None,
) -> str | None:
    """Return why a proposal needs human approval before any model review.

    Eligibility alone never grants execution. The caller must require containment
    and select either the explicit development fast path or independent model review.
    Development tools can execute arbitrary repository code; these checks do not
    establish filesystem/network containment or prove a program's behavior.

    Args:
        arguments (Mapping[str, object]): Exact built-in bash arguments.
        context (ToolContext): Working directory and existing path restrictions.
        external_read (ExternalCommandRead | None): Validated single-input read grant for this call.

    Returns:
        str | None: A human-approval reason, or None when sandbox preparation may proceed.
    """

    if os.name != "posix":
        return "Command review is supported only on macOS/Linux."
    if context.write_constraint is not None or context.atomic_writes_only:
        return "A restricted write context needs human approval for shell commands."
    if arguments.get("operation", "run") not in ("run", "start"):
        return "Only this session's already-authorized sandboxed jobs allow automatic control."
    if (
        set(arguments) - _REVIEW_ARGUMENTS
        or not _bash_argument_validator().is_valid(dict(arguments))
        or any(
            isinstance(value, float) and not math.isfinite(value) for value in arguments.values()
        )
    ):
        return "Only bounded, valid built-in command arguments can be reviewed."
    command = arguments.get("command")
    if (
        not isinstance(command, str)
        or not command.strip()
        or len(command) > MAX_REVIEW_COMMAND_CHARS
    ):
        return "The command is missing or too large to review completely."
    try:
        parsed = parse_shell_pipelines(command)
    except ShellSyntaxRejection as exc:
        return str(exc)
    try:
        original_boundary = context.boundary()
        if is_broad_root(original_boundary):
            return "Commands in broad or outside-workspace directories need human approval."
        context = command_context(arguments, context)
        cwd = context.cwd.resolve(strict=False)
        boundary = context.boundary()
        if is_broad_root(boundary) or not cwd.is_relative_to(boundary):
            return "Commands in broad or outside-workspace directories need human approval."
    except (OSError, ValueError, RuntimeError, ToolError):
        return "The working directory could not be resolved; human approval required."
    if external_read is not None and external_read.command == command:
        return None
    for pipeline in parsed.pipelines:
        is_piped = len(pipeline) > 1
        for stage_index, stage in enumerate(pipeline):
            objection = _stage_objection(
                stage,
                context,
                cwd,
                boundary,
                is_pipe_target=stage_index > 0,
                is_pipe_source=is_piped and stage_index == 0,
            )
            if objection is not None:
                return objection
    return None


def _stage_objection(
    tokens: tuple[str, ...],
    context: ToolContext,
    cwd: Path,
    boundary: Path,
    *,
    is_pipe_target: bool,
    is_pipe_source: bool = False,
) -> str | None:
    if not tokens:
        return "An empty command cannot be reviewed."
    if tokens[0] == "git" and any(":" in token for token in tokens[1:]):
        return "Git object/revision paths need human approval."
    try:
        objection = _argument_objection(tokens, context, cwd, boundary)
    except (OSError, ValueError, RuntimeError):
        return "A command path could not be resolved; human approval required."
    if objection is not None:
        return objection
    if is_pipe_target:
        if not is_read_only_pipe_filter(tokens):
            return (
                "Pipelines may only pass output into supported read-only filters; "
                "approve it manually."
            )
        return None
    if is_pipe_source:
        if not (is_read_only_git(tokens) or is_read_only_inspection(tokens)):
            return (
                "Piped test, lint, typecheck, and build commands can mask failures without "
                "pipefail; run them unpiped or approve manually."
            )
        return None
    if not _development_command(tokens):
        return "This is not a supported routine development command; approve it manually."
    return None


def _is_sensitive_option(option: str) -> bool:
    if option in _SENSITIVE_OPTIONS:
        return True
    # Reject unique argparse prefix abbreviations of sensitive long flags.
    return (
        option.startswith("--")
        and len(option) >= 3
        and any(sensitive.startswith(option) for sensitive in _LONG_SENSITIVE_OPTIONS)
    )


def _effective_runner(tokens: tuple[str, ...]) -> str | None:
    """Identify the underlying runner for safe short-option checks."""
    if not tokens:
        return None
    python_runner = unwrap_python_runner(tokens)
    if python_runner is not None:
        return python_runner[0]
    executable, *args = tokens
    if executable == "git" and args:
        if args[0] == "status":
            return "git_status"
        if args[0] == "log":
            return "git_log"
        if args[0] == "grep":
            return "git_grep"
        if args[0] == "branch":
            return "git_branch"
        return None
    if executable in {
        "cargo",
        "npm",
        "pnpm",
        "yarn",
        "go",
        "head",
        "tail",
        "wc",
        "cut",
        "sort",
        "uniq",
        "tr",
        "grep",
        "rg",
        "jq",
        "ls",
        "cat",
        "diff",
        "file",
    }:
        return executable
    return None


def _is_allowed_combined_short_option(token: str, runner: str | None) -> bool:
    if runner is None or not token.startswith("-") or token.startswith("--") or len(token) <= 2:
        return False
    allowed_flags = _SAFE_SHORT_FLAG_CLUSTERS.get(runner)
    if allowed_flags is not None and all(char in allowed_flags for char in token[1:]):
        return True
    patterns = _SAFE_SHORT_VALUE_OPTIONS.get(runner, ())
    return any(pattern.fullmatch(token) is not None for pattern in patterns)


def _argument_objection(
    tokens: tuple[str, ...], context: ToolContext, cwd: Path, boundary: Path
) -> str | None:
    runner = _effective_runner(tokens)
    for token in tokens:
        if "://" in token or token.startswith("@"):
            return "Network destinations and response files need human approval."
        option = token.partition("=")[0]
        if (token.startswith("-") and _CREDENTIAL_OPTION.search(option)) or re.search(
            r"(?:password|token|secret|api[-_]?key|credential|authorization)[:=]", token, re.I
        ):
            return "Credential arguments need human approval and are not sent to the reviewer."
        if (
            token.startswith("-")
            and not token.startswith("--")
            and len(token) > 2
            and not _is_allowed_combined_short_option(token, runner)
        ):
            return "Combined or attached short options need human approval."
        if _is_sensitive_option(option):
            return "Execution/configuration overrides and output redirection need human approval."
        has_explicit_value = token.startswith("-") and "=" in token
        value = token.partition("=")[2] if has_explicit_value else token
        if not value or (
            not has_explicit_value
            and value.startswith("-")
            and "/" not in value
            and "::" not in value
        ):
            continue
        if "::" in value:
            parts = value.split("::")
            if any(not part for part in parts):
                return "Outside-workspace and protected paths need human approval."
            # Test node selectors must not disguise the path they would load.
            candidates: tuple[str, ...] = (
                parts[0],
                *(part for part in parts[1:] if "/" in part or ".." in part),
            )
        else:
            candidates = (value,)
        for candidate in candidates:
            path = Path(candidate)
            path = path if path.is_absolute() else cwd / path
            resolved = path.resolve(strict=False)
            if not resolved.is_relative_to(boundary) or is_protected_path(path, context):
                return "Outside-workspace and protected paths need human approval."
            if is_private_command_path(path, resolved):
                return "Credential, Git metadata, and agent-control paths need human approval."
    return None


def _development_command(tokens: tuple[str, ...]) -> bool:
    if unwrap_python_runner(tokens) is not None:
        return True
    if is_read_only_git(tokens) or is_read_only_inspection(tokens):
        return True
    executable, *args = tokens
    if executable == "cargo":
        return bool(args) and args[0] in {"test", "check", "build", "clippy", "fmt"}
    if executable in {"npm", "pnpm", "yarn"}:
        return bool(args) and (
            args[0] == "test" or (len(args) >= 2 and args[0] == "run" and args[1] in _SCRIPTS)
        )
    if executable == "go":
        return bool(args) and args[0] in {"test", "build", "vet"}
    return False
