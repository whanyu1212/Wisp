"""Fixed, advisory explanations for ambiguous shell results."""

from __future__ import annotations

import re
import shlex
from enum import StrEnum
from itertools import pairwise

TIMEOUT_RECOVERY = (
    "The result is inconclusive. Inspect partial output (read_output for a saved output_id) "
    "and any side effects before repeating work. For safe long checks, if available, "
    "use operation=start "
    "with lifetime_seconds and notify_on_exit=true. Respect the user's deadline."
)


class ExitHint(StrEnum):
    """Only static text can cross from the supervisor to the model as a hint."""

    WRAPPER = (
        "[The command may have timed out. Exit 124 alone is not proof. Inspect partial output "
        "and side effects, then check the wrapper and Wisp deadlines before any retry.]"
    )
    LIFETIME = (
        "[Result inconclusive. Inspect partial output and side effects before retrying. "
        "Check lifetime_seconds against the user's deadline. Longer polls cannot extend it.]"
    )
    HEREDOC = (
        "[The shell could not parse a heredoc inside $(...): bash 3.2, the macOS /bin/bash, "
        "misreads quotes in its text. Write the text to a file instead{where}, and pass the "
        "file (gh pr create --body-file, git commit -F).]"
    )
    LAUNCH = (
        "[If a command could not start, check its name, PATH, permissions and local "
        "alternatives before retrying. Programs can also return this code themselves.]"
    )
    PIPE = (
        "[A downstream reader may have closed early (broken pipe or SIGPIPE). "
        "For finite checks, capture output directly instead of piping to head. "
        "This does not establish that the producer succeeded.]"
    )
    EMPTY = "[Standalone rg or grep normally exits 1 for no matches. Check the pattern and scope.]"
    PATH = "[A path may be missing. Verify the working directory and file name before retrying.]"
    MASKED_PATH = (
        "[A missing path was reported. Exit 0 may hide a problem in an earlier step. "
        "Verify the working directory and inspect the affected step separately.]"
    )
    MASKED_CHECK = (
        "[Exit 0 may describe the final command only. Verify the check directly "
        "before reporting success. Wisp captures output without a pipeline.]"
    )
    SYNTAX = "[Check shell syntax, quoting and the selected shell before retrying.]"


def command_exit_hint(
    command: str, exit_code: int, stdout: str, stderr: str, *, incomplete: bool = False
) -> ExitHint | None:
    """Select a hint without changing command status, streams, or execution."""
    if exit_code == 0:
        return _composition_hint(command, stderr)
    if (
        "<<" in command
        and "$(" in command
        and "unexpected EOF while looking for matching" in stderr
    ):
        return ExitHint.HEREDOC
    if exit_code == 124 and _has_deadline_wrapper(command):
        return ExitHint.WRAPPER
    if exit_code in (126, 127):
        return ExitHint.LAUNCH
    if exit_code == 2 and "syntax error" in stderr.lower():
        return ExitHint.SYNTAX
    if "No such file or directory" in stderr:
        return ExitHint.PATH
    if exit_code not in (1, 141) or stderr or incomplete or len(command) > 2048:
        return None
    return _pipeline_or_search(command, exit_code, stdout)


def _chain_words(command: str) -> list[str]:
    if any(c in command for c in "\n`()#\\"):
        return []
    # POSIX tokenization handles quotes within an option value, but strips
    # quotes from a literal separator. Skip that ambiguous case.
    if re.search(r"""['"](?:[|&]{1,2}|;)['"]""", command):
        return []
    lexer = shlex.shlex(command, posix=True, punctuation_chars="|;&<>")
    lexer.whitespace_split = True
    try:
        return list(lexer)
    except ValueError:
        return []


def _has_deadline_wrapper(command: str) -> bool:
    """Recognize a simple final timeout command, including common pipefail checks."""
    if len(command) > 2048:
        return False
    words = _chain_words(command)
    if "&" in words:
        return False
    if words[-1:] == [";"]:
        words.pop()
    # Only the final pipeline supplies the status. Under pipefail, a wrapper
    # upstream of a successful output filter can supply it too.
    start = max((i + 1 for i, word in enumerate(words) if word in {";", "&&", "||"}), default=0)
    last = words[start:]
    if "|" in last:
        if words[:4] != ["set", "-o", "pipefail", ";"]:
            return False
        last = last[: last.index("|")]
    if len(last) < 3 or last[0] not in {"timeout", "gtimeout"}:
        return False
    duration = last[1]
    return bool(
        re.fullmatch(r"[0-9]+(?:\.[0-9]+)?[smhd]?", duration) and re.search("[1-9]", duration)
    )


def _composition_hint(command: str, stderr: str) -> ExitHint | None:
    """Recognize simple chains only. Never use this heuristic to authorize execution."""
    if len(command) > 2048 or ("|" not in command and ";" not in command):
        return None
    # A real path diagnostic can survive a complex chain full of quoted
    # patterns. No need to interpret that shell syntax to flag the discrepancy.
    if "No such file or directory" in stderr and any(
        line.startswith(("ls:", "cat:", "rg:", "grep:", "sed:", "find:"))
        and "No such file or directory" in line
        for line in stderr.splitlines()
    ):
        return ExitHint.MASKED_PATH
    if "$" in command:
        return None
    words = _chain_words(command)
    steps = [(sep, nxt) for sep, nxt in pairwise(words) if sep in {"|", ";"}]
    if len(steps) != 1 or any(token in words for token in ("&&", "||", "&")):
        return None
    _, last = steps[0]
    if last in {"head", "tail", "sed", "tee", "echo", "printf"} and _starts_check(words):
        return ExitHint.MASKED_CHECK
    return None


def _starts_check(words: list[str]) -> bool:
    if words[:2] == ["uv", "run"]:
        words = words[3:] if words[2:3] == ["--no-sync"] else words[2:]
    if words[:2] in (["python", "-m"], ["python3", "-m"]):
        words = words[2:]
    if not words:
        return False
    if words[0] == "cargo":
        return words[1:2] in (["test"], ["check"], ["clippy"], ["build"])
    if words[0] in {"npm", "pnpm", "yarn"}:
        return words[1:2] == ["test"] or words[1:3] in (["run", "test"], ["run", "build"])
    return words[0] in {"pytest", "ruff", "mypy"}


def _pipeline_or_search(command: str, exit_code: int, stdout: str) -> ExitHint | None:
    # Avoid attributing the status of another command to grep. Quoted regex alternation
    # is common, so tokenize rather than treating every pipe in the input as a pipeline.
    if any(c in command for c in "\n`()"):
        return None
    lexer = shlex.shlex(command, posix=True, punctuation_chars=True)
    lexer.whitespace_split = True
    try:
        words = list(lexer)
    except ValueError:
        return None
    # Some producers report an early close as exit 1 instead of dying with SIGPIPE.
    if "|" in words and (exit_code == 141 or (stdout and ("|", "head") in pairwise(words))):
        return ExitHint.PIPE
    if exit_code != 1 or stdout or len(words) < 2 or words[0] not in {"rg", "grep"}:
        return None
    if any(word and not word.strip(lexer.punctuation_chars) for word in words):
        return None
    return ExitHint.EMPTY
