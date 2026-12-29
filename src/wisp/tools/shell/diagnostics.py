"""Fixed, advisory explanations for ambiguous shell results."""

from __future__ import annotations

import shlex
from enum import StrEnum
from itertools import pairwise


class ExitHint(StrEnum):
    """Only static text can cross from the supervisor to the model as a hint."""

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
    SYNTAX = "[Check shell syntax, quoting and the selected shell before retrying.]"


def command_exit_hint(
    command: str, exit_code: int, stdout: str, stderr: str, *, incomplete: bool = False
) -> ExitHint | None:
    """Select a hint without changing command status, streams, or execution."""
    if exit_code == 0:
        return None
    if (
        "<<" in command
        and "$(" in command
        and "unexpected EOF while looking for matching" in stderr
    ):
        return ExitHint.HEREDOC
    if exit_code in (126, 127):
        return ExitHint.LAUNCH
    if exit_code == 2 and "syntax error" in stderr.lower():
        return ExitHint.SYNTAX
    if "No such file or directory" in stderr:
        return ExitHint.PATH
    if exit_code not in (1, 141) or stderr or incomplete or len(command) > 2048:
        return None
    return _pipeline_or_search(command, exit_code, stdout)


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
