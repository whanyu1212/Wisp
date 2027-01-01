"""Quote-aware POSIX shell parsing and read-only command classifiers for sandboxed review.

This module has no internal Wisp dependencies so both command-review eligibility
and Seatbelt workspace-profile selection share one exact grammar and read-only
command definition.
"""

from __future__ import annotations

import re
import unicodedata
from dataclasses import dataclass

MAX_CHAIN_PIPELINES = 4
MAX_PIPELINE_STAGES = 4
MAX_TOTAL_STAGES = 8

_BIDI_CATEGORIES = frozenset({"RLO", "LRO", "RLE", "LRE", "PDF", "RLI", "LRI", "FSI", "PDI"})
# Unquoted metacharacters other than bounded `&&` and single `|` always fail closed.
_UNQUOTED_DISALLOWED = frozenset(";<>$`\\#*?[]{}~()")
# Inside POSIX double quotes, `$`, backticks, and backslashes remain active.
_DOUBLE_QUOTED_DISALLOWED = frozenset("$`\\")

_READ_ONLY_GIT_SIMPLE = frozenset(
    {
        "status",
        "diff",
        "log",
        "show",
        "ls-files",
        "rev-parse",
        "rev-list",
        "merge-base",
        "describe",
    }
)
_GIT_DISALLOWED_FLAGS = frozenset(
    {
        "-O",
        "-c",
        "--open-files-in-pager",
        "--ext-diff",
        "--textconv",
        "--no-index",
        "--output",
        "--config-env",
        "--exec-path",
        "--git-dir",
        "--work-tree",
    }
)
_GIT_GREP_DISALLOWED_FLAGS = frozenset(
    {
        "-O",
        "-c",
        "--open-files-in-pager",
        "--ext-diff",
        "--textconv",
        "--no-index",
        "--output",
        "--config-env",
        "--exec-path",
        "--git-dir",
        "--work-tree",
        "--untracked",
        "-f",
        "--file",
    }
)
_GIT_BRANCH_READ_ONLY_FLAGS = frozenset(
    {
        "-a",
        "--all",
        "-r",
        "--remotes",
        "-v",
        "-vv",
        "--verbose",
        "--show-current",
        "--list",
        "--merged",
        "--no-merged",
        "--color=never",
    }
)
_GIT_TAG_READ_ONLY_FLAGS = frozenset(
    {
        "--merged",
        "--no-merged",
        "--color=never",
    }
)
_RUFF_MUTATING_FLAGS = frozenset(
    {
        "--fix",
        "--fix-only",
        "--unsafe-fixes",
        "--add-noqa",
        "--watch",
        "-w",
        "-o",
        "--output-file",
    }
)
_SED_LINE_PRINT_SCRIPT = re.compile(r"^[0-9]+(?:,[0-9]+|,\$)?p\Z")
_TAIL_DISALLOWED_FLAGS = frozenset({"-f", "-F", "--follow", "--retry"})
_WC_DISALLOWED_FLAGS = frozenset({"--files0-from"})
_UNIQ_VALUE_FLAGS = frozenset({"-f", "-s", "-w", "--skip-fields", "--skip-chars", "--check-chars"})
_SORT_DISALLOWED_FLAGS = frozenset(
    {
        "-o",
        "--output",
        "--compress-program",
        "--files0-from",
        "--random-source",
        "-T",
        "--temporary-directory",
    }
)
_GREP_DISALLOWED_FLAGS = frozenset(
    {
        "-f",
        "--file",
        "--exclude-from",
        "--include-from",
        "-r",
        "-R",
        "--recursive",
        "--dereference-recursive",
        "-d",
        "--directories",
        "-D",
        "--devices",
        "-a",
        "--text",
        "--binary-files",
    }
)
_RG_DISALLOWED_FLAGS = frozenset(
    {
        "--pre",
        "--pre-glob",
        "--hostname-bin",
        "--hyperlink-format",
        "-z",
        "--search-zip",
        "-f",
        "--file",
        "--ignore-file",
        "--ignore-file-case-insensitive",
        "-u",
        "--unrestricted",
        "--no-ignore",
        "--hidden",
        "-.",
        "-L",
        "--follow",
        "-a",
        "--text",
        "--binary",
    }
)
_JQ_DISALLOWED_FLAGS = frozenset(
    {
        "-f",
        "--from-file",
        "--rawfile",
        "--slurpfile",
        "--argfile",
        "-L",
        "--library-path",
        "--run-tests",
    }
)
_FILE_DISALLOWED_FLAGS = frozenset(
    {
        "-f",
        "--files-from",
        "-m",
        "--magic-file",
        "-M",
        "-C",
        "--compile",
        "-z",
        "--uncompress",
        "-Z",
        "--uncompress-noreport",
        "-S",
        "--no-sandbox",
        "-d",
        "--debug",
        "-L",
        "--dereference",
    }
)
_DIFF_DISALLOWED_FLAGS = frozenset(
    {
        "-r",
        "--recursive",
        "-N",
        "--new-file",
        "--unidirectional-new-file",
        "--to-file",
        "--from-file",
        "-a",
        "--text",
    }
)
_PYRIGHT_DISALLOWED_FLAGS = frozenset({"-w", "--watch", "--createstub"})

READ_ONLY_PIPE_FILTERS = frozenset(
    {"head", "tail", "grep", "rg", "wc", "cut", "sort", "uniq", "tr", "sed", "jq"}
)
READ_ONLY_STANDALONE_TOOLS = frozenset({"ls", "cat", "stat", "file", "diff", "which", "pwd"})


@dataclass(frozen=True, slots=True)
class ParsedShellCommand:
    """Bounded `&&`-chained pipelines parsed without shell expansion.

    Attributes:
        pipelines (tuple[tuple[tuple[str, ...], ...], ...]): Outer sequence is
            `&&`-separated pipelines; each pipeline is a sequence of `|`-separated
            stages; each stage is its parsed argv token tuple.
    """

    pipelines: tuple[tuple[tuple[str, ...], ...], ...]

    @property
    def is_single_command(self) -> bool:
        """Return True when the command has no `&&` chaining or `|` piping."""
        return len(self.pipelines) == 1 and len(self.pipelines[0]) == 1

    @property
    def single_tokens(self) -> tuple[str, ...] | None:
        """Return argv tokens when the command is a single unchained, unpiped stage."""
        return self.pipelines[0][0] if self.is_single_command else None

    def iter_stages(self) -> tuple[tuple[str, ...], ...]:
        """Return all stages across all pipelines in execution order."""
        return tuple(stage for pipeline in self.pipelines for stage in pipeline)


class ShellSyntaxRejection(ValueError):
    """Raised when a shell command fails strict quote-aware review syntax checks."""


def parse_shell_pipelines(command: str) -> ParsedShellCommand:
    """Parse a POSIX command into bounded `&&` chains of `|` pipelines.

    Allows single-quoted literal strings (where POSIX `/bin/sh` performs no expansion
    or operator splitting) and double-quoted strings containing no `$`, backtick, or
    backslash. Control characters (`Cc`) and bidirectional overrides are rejected
    everywhere, including inside quotes.

    Args:
        command (str): Raw shell command string.

    Returns:
        ParsedShellCommand: Parsed `&&` pipelines and `|` stages.

    Raises:
        ShellSyntaxRejection: The command contains disallowed shell syntax,
            unclosed quotes, empty stages, or exceeds chain/pipeline bounds.
    """
    if any(unicodedata.category(char) == "Cc" for char in command):
        raise ShellSyntaxRejection(
            "Shell composition, expansion, redirection, and control characters need human approval."
        )
    if any(unicodedata.bidirectional(char) in _BIDI_CATEGORIES for char in command):
        raise ShellSyntaxRejection("Bidirectional control characters need human approval.")

    pipelines: list[tuple[tuple[str, ...], ...]] = []
    current_pipeline: list[tuple[str, ...]] = []
    current_stage: list[str] = []
    current_token: list[str] = []
    in_token = False
    quote: str | None = None

    i = 0
    length = len(command)
    while i < length:
        char = command[i]
        if quote == "'":
            if char == "'":
                quote = None
            else:
                current_token.append(char)
            i += 1
        elif quote == '"':
            if char == '"':
                quote = None
            elif char in _DOUBLE_QUOTED_DISALLOWED:
                raise ShellSyntaxRejection(
                    "Shell composition, expansion, redirection, and control characters "
                    "need human approval."
                )
            else:
                current_token.append(char)
            i += 1
        elif char in ("'", '"'):
            quote = char
            in_token = True
            i += 1
        elif char == " ":
            if in_token:
                current_stage.append("".join(current_token))
                current_token.clear()
                in_token = False
            i += 1
        elif char == "&":
            if (
                i + 1 < length
                and command[i + 1] == "&"
                and not (i + 2 < length and command[i + 2] == "&")
            ):
                if in_token:
                    current_stage.append("".join(current_token))
                    current_token.clear()
                    in_token = False
                if not current_stage:
                    raise ShellSyntaxRejection(
                        "Shell composition, expansion, redirection, and control characters "
                        "need human approval."
                    )
                current_pipeline.append(tuple(current_stage))
                current_stage = []
                pipelines.append(tuple(current_pipeline))
                current_pipeline = []
                i += 2
            else:
                raise ShellSyntaxRejection(
                    "Shell composition, expansion, redirection, and control characters "
                    "need human approval."
                )
        elif char == "|":
            if i + 1 < length and command[i + 1] in ("|", "&"):
                raise ShellSyntaxRejection(
                    "Shell composition, expansion, redirection, and control characters "
                    "need human approval."
                )
            if in_token:
                current_stage.append("".join(current_token))
                current_token.clear()
                in_token = False
            if not current_stage:
                raise ShellSyntaxRejection(
                    "Shell composition, expansion, redirection, and control characters "
                    "need human approval."
                )
            current_pipeline.append(tuple(current_stage))
            current_stage = []
            i += 1
        elif char in _UNQUOTED_DISALLOWED:
            raise ShellSyntaxRejection(
                "Shell composition, expansion, redirection, and control characters "
                "need human approval."
            )
        else:
            in_token = True
            current_token.append(char)
            i += 1

    if quote is not None:
        raise ShellSyntaxRejection("The shell quoting is not complete enough to review.")
    if in_token:
        current_stage.append("".join(current_token))
    if not current_stage:
        raise ShellSyntaxRejection(
            "Shell composition, expansion, redirection, and control characters need human approval."
        )
    current_pipeline.append(tuple(current_stage))
    pipelines.append(tuple(current_pipeline))

    if (
        len(pipelines) > MAX_CHAIN_PIPELINES
        or any(len(pipeline) > MAX_PIPELINE_STAGES for pipeline in pipelines)
        or sum(len(pipeline) for pipeline in pipelines) > MAX_TOTAL_STAGES
    ):
        raise ShellSyntaxRejection("Long command chains and pipelines need human approval.")
    return ParsedShellCommand(tuple(pipelines))


def _option_name(token: str) -> str:
    return token.partition("=")[0]


def _has_disallowed_flag(args: tuple[str, ...], disallowed: frozenset[str]) -> bool:
    long_disallowed = tuple(flag for flag in disallowed if flag.startswith("--"))
    for arg in args:
        option = _option_name(arg)
        if option in disallowed:
            return True
        if (
            option.startswith("--")
            and len(option) >= 3
            and any(flag.startswith(option) for flag in long_disallowed)
        ):
            return True
    return False


def _has_flag_prefix(args: tuple[str, ...], prefixes: tuple[str, ...]) -> bool:
    return any(_option_name(arg).startswith(prefix) for arg in args for prefix in prefixes)


def is_read_only_git(tokens: tuple[str, ...]) -> bool:
    """Return whether ``tokens`` is a strictly read-only ``git`` inspection command.

    Args:
        tokens (tuple[str, ...]): Parsed argv tokens for a single command stage.

    Returns:
        bool: True for allowlisted read-only git subcommands without mutating or
            external-command flags.
    """
    if len(tokens) < 2 or tokens[0] != "git":
        return False
    if any(":" in token for token in tokens[1:]):
        return False
    subcommand = tokens[1]
    rest = tokens[2:]
    if subcommand in _READ_ONLY_GIT_SIMPLE:
        return not _has_disallowed_flag(rest, _GIT_DISALLOWED_FLAGS)
    if subcommand == "grep":
        return not _has_disallowed_flag(rest, _GIT_GREP_DISALLOWED_FLAGS)
    if subcommand == "worktree":
        return (
            bool(rest) and rest[0] == "list" and set(rest[1:]) <= {"--porcelain", "-v", "--verbose"}
        )
    if subcommand == "branch":
        return all(
            arg in _GIT_BRANCH_READ_ONLY_FLAGS or arg.startswith(("--format=", "--sort="))
            for arg in rest
        )
    if subcommand == "tag":
        if not rest:
            return True
        if rest[0] not in ("-l", "--list"):
            return False
        positional_count = 0
        for arg in rest[1:]:
            if arg in _GIT_TAG_READ_ONLY_FLAGS or arg.startswith(("--format=", "--sort=")):
                continue
            if arg.startswith("-"):
                return False
            positional_count += 1
            if positional_count > 1:
                return False
        return True
    return False


def is_read_only_ruff(tokens: tuple[str, ...]) -> bool:
    """Return whether ``tokens`` runs ``ruff`` in a non-mutating check mode.

    Args:
        tokens (tuple[str, ...]): Parsed argv tokens for a single stage (after unwrapping
            ``uv run --no-sync`` or ``python -m`` if present).

    Returns:
        bool: True for ``ruff check`` without fix/write flags, or ``ruff format``
            with ``--check`` or ``--diff``.
    """
    if len(tokens) < 2 or tokens[0] != "ruff":
        return False
    subcommand = tokens[1]
    rest = tokens[2:]
    if subcommand == "check":
        return not _has_disallowed_flag(rest, _RUFF_MUTATING_FLAGS)
    if subcommand == "format":
        return ("--check" in rest or "--diff" in rest) and not _has_disallowed_flag(
            rest, _RUFF_MUTATING_FLAGS
        )
    return False


def is_read_only_sed(tokens: tuple[str, ...]) -> bool:
    """Return whether ``tokens`` is ``sed -n '<line-range>p' [files...]``.

    Only numeric line-range print scripts are permitted so ``sed`` can never perform
    in-place edits (``-i``), file writes (``w``), file reads (``r``), or command
    execution (``e``).

    Args:
        tokens (tuple[str, ...]): Parsed argv tokens for a single stage.

    Returns:
        bool: True when ``tokens`` is a strictly read-only line-print ``sed`` call.
    """
    if len(tokens) < 3 or tokens[0] != "sed" or tokens[1] != "-n":
        return False
    if _SED_LINE_PRINT_SCRIPT.fullmatch(tokens[2]) is None:
        return False
    return all(not arg.startswith("-") for arg in tokens[3:])


def _is_read_only_uniq(args: tuple[str, ...]) -> bool:
    """Allow ``uniq`` only with at most one positional input (never a second output file)."""
    positionals = 0
    skip_next = False
    after_double_dash = False
    for arg in args:
        if skip_next:
            skip_next = False
            continue
        if after_double_dash:
            positionals += 1
            if positionals > 1:
                return False
            continue
        if arg == "--":
            after_double_dash = True
            continue
        if arg.startswith("-") and arg != "-":
            option = _option_name(arg)
            if option in _UNIQ_VALUE_FLAGS and "=" not in arg:
                skip_next = True
            continue
        positionals += 1
        if positionals > 1:
            return False
    return not skip_next


def is_read_only_pipe_filter(tokens: tuple[str, ...]) -> bool:
    """Return whether ``tokens`` is a safe read-only stdout filter usable after ``|``.

    Args:
        tokens (tuple[str, ...]): Parsed argv tokens for a single stage.

    Returns:
        bool: True when the stage is a strictly read-only filter with no write,
            follow, external-command, or file-indirection flags.
    """
    if not tokens:
        return False
    executable = tokens[0]
    args = tokens[1:]
    if executable == "head":
        return True
    if executable == "tail":
        return not _has_disallowed_flag(args, _TAIL_DISALLOWED_FLAGS)
    if executable == "wc":
        return not _has_disallowed_flag(args, _WC_DISALLOWED_FLAGS)
    if executable == "uniq":
        return _is_read_only_uniq(args)
    if executable in ("cut", "tr"):
        return True
    if executable == "sort":
        return not _has_disallowed_flag(args, _SORT_DISALLOWED_FLAGS)
    if executable == "grep":
        return not _has_disallowed_flag(args, _GREP_DISALLOWED_FLAGS)
    if executable == "rg":
        return not _has_disallowed_flag(args, _RG_DISALLOWED_FLAGS) and not _has_flag_prefix(
            args, ("--pre", "--no-ignore", "--hostname-bin", "--hyperlink-format")
        )
    if executable == "sed":
        return is_read_only_sed(tokens)
    if executable == "jq":
        return bool(args) and not _has_disallowed_flag(args, _JQ_DISALLOWED_FLAGS)
    return False


def is_read_only_inspection(tokens: tuple[str, ...]) -> bool:
    """Return whether ``tokens`` is a safe read-only local inspection utility.

    Includes all read-only pipe filters plus standalone local inspection tools
    (``ls``, ``cat``, ``stat``, ``file``, ``diff``, ``which``, ``pwd``).

    Args:
        tokens (tuple[str, ...]): Parsed argv tokens for a single stage.

    Returns:
        bool: True when the stage is an allowlisted read-only inspection command.
    """
    if not tokens:
        return False
    if is_read_only_pipe_filter(tokens):
        return True
    executable = tokens[0]
    args = tokens[1:]
    if executable in ("ls", "cat", "stat"):
        return True
    if executable == "file":
        return not _has_disallowed_flag(args, _FILE_DISALLOWED_FLAGS)
    if executable == "diff":
        return not _has_disallowed_flag(args, _DIFF_DISALLOWED_FLAGS)
    if executable == "which":
        names = [arg for arg in args if arg != "-a"]
        return bool(names) and all(
            not name.startswith("-") and "/" not in name and ".." not in name for name in names
        )
    return executable == "pwd" and not args


def unwrap_python_runner(tokens: tuple[str, ...]) -> tuple[str, tuple[str, ...]] | None:
    """Identify the underlying Python runner and its normalized token slice.

    Args:
        tokens (tuple[str, ...]): Parsed argv tokens for a single stage.

    Returns:
        tuple[str, tuple[str, ...]] | None: ``(runner_name, runner_tokens)`` for
            supported Python test/lint/typecheck runners, or None.
    """
    if not tokens:
        return None
    inner = tokens
    if inner[0] == "uv":
        if len(inner) < 4 or inner[1:3] != ("run", "--no-sync"):
            return None
        inner = inner[3:]
    executable = inner[0]
    args = inner[1:]
    if executable in ("python", "python3"):
        if (
            len(args) >= 2
            and args[0] == "-m"
            and args[1]
            in (
                "pytest",
                "ruff",
                "mypy",
                "pyright",
                "unittest",
            )
        ):
            module_tokens = args[1:]
            if module_tokens[0] == "pyright" and _has_disallowed_flag(
                module_tokens[1:], _PYRIGHT_DISALLOWED_FLAGS
            ):
                return None
            return module_tokens[0], module_tokens
        return None
    if executable == "ty":
        if args[:1] == ("check",) and not _has_disallowed_flag(
            args[1:], frozenset({"-w", "--watch"})
        ):
            return "ty", inner
        return None
    if executable == "pyright":
        if not _has_disallowed_flag(args, _PYRIGHT_DISALLOWED_FLAGS):
            return "pyright", inner
        return None
    if executable in ("pytest", "ruff", "mypy"):
        return executable, inner
    return None
