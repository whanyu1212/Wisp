"""Fixed, advisory explanations for ambiguous shell results."""

from __future__ import annotations

import re
import shlex
from enum import StrEnum
from itertools import pairwise

from wisp.tools.shell.verification import CheckDiagnostic, verification_failure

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
    IMPORT = (
        "[Possible incompatible Python import. Check the failing tool's interpreter, "
        "package version and lockfile before changing dependencies.]"
    )
    MODULE = (
        "[Python module unavailable. Check the selected interpreter and project environment "
        "before installing anything.]"
    )
    NODE = (
        "[Node could not resolve a dependency. Check the working directory, local packages, "
        "imports and lockfile before installing anything.]"
    )
    BROWSER = (
        "[Playwright browser unavailable. Check the required revision and "
        "PLAYWRIGHT_BROWSERS_PATH in this environment. A scratch install may have expired. "
        "Get authorization before downloading.]"
    )
    CACHE = (
        "[An offline cache may lack a required build dependency. Check the build requirements "
        "and cache. Do not enable network access or install packages without authorization.]"
    )
    PIPE = (
        "[A downstream reader may have closed early (broken pipe or SIGPIPE). "
        "For finite checks, capture output directly instead of piping to head. "
        "This does not establish that the producer succeeded.]"
    )
    EMPTY = "[The final rg or grep normally exits 1 for no matches. Check the pattern and scope.]"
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


def command_diagnostic(
    command: str, exit_code: int, stdout: str, stderr: str, *, incomplete: bool = False
) -> ExitHint | CheckDiagnostic | None:
    """Prefer known shell and setup explanations over optional check details."""
    hint = command_exit_hint(command, exit_code, stdout, stderr, incomplete=incomplete)
    if hint or exit_code in (0, 124, 137, 141, 143) or len(command) > 2048:
        return hint
    return verification_failure(_status_words(command), stdout, stderr)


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
    if exit_code in (1, 141) and not stderr and not incomplete and len(command) <= 2048:
        if status := _pipeline_or_search(command, exit_code, stdout):
            return status
    return _environment_hint(stdout, stderr)


def has_setup_failure(command: str, code: int, stdout: str, stderr: str) -> bool:
    """Only a selected setup hint qualifies for repeated dependency feedback."""
    return command_exit_hint(command, code, stdout, stderr) in {
        ExitHint.LAUNCH,
        ExitHint.IMPORT,
        ExitHint.MODULE,
        ExitHint.NODE,
        ExitHint.BROWSER,
        ExitHint.CACHE,
    }


def _environment_hint(stdout: str, stderr: str) -> ExitHint | None:
    """Recognize bounded setup evidence, including diagnostics redirected into stdout."""
    for stream in (stderr, stdout):
        tail = stream[-16384:]
        if "browserType.launch: Executable doesn't exist" in tail:
            return ExitHint.BROWSER
        if "not found in the cache" in tail and (
            "build-system.requires" in tail or "network is disabled" in tail
        ):
            return ExitHint.CACHE
        if "ImportError: cannot import name " in tail:
            return ExitHint.IMPORT
        if "ModuleNotFoundError: No module named " in tail:
            return ExitHint.MODULE
        if "Error: Cannot find module " in tail or "Error [ERR_MODULE_NOT_FOUND]:" in tail:
            return ExitHint.NODE
    return None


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


def _status_words(command: str) -> list[str]:
    """Keep separators outside quoted arguments and skip unsupported shell syntax."""
    # Opaque quoted arguments cannot turn into operators or a command name.
    command = re.sub(r"""(?:'[^'\n]*'|"[^"\\\n]*")""", "ARG", command.strip())
    if any(c in command for c in "'\"\\"):
        return []
    return _chain_words(command.replace("\n", ";"))


def _pipeline_or_search(command: str, exit_code: int, stdout: str) -> ExitHint | None:
    words = _status_words(command)
    if words[-1:] == [";"]:
        words.pop()
    producer = words[-3:] == [";", "exit", "${PIPESTATUS[0]}"]
    if producer or words[-3:] == [";", "exit", "$?"]:
        words = words[:-3]
    if any(token in words for token in ("&&", "||", "&", "|&", ";;", "!", "trap")):
        return None
    # The streams can contain output from every step. Only an unconditional
    # final command can explain the status without evaluating shell control flow.
    start = max((i + 1 for i, word in enumerate(words) if word == ";"), default=0)
    pipefail = words[:start] == ["set", "-o", "pipefail", ";"]
    if not pipefail and any(word in {"exit", "exec", "set", "return"} for word in words[:start]):
        return None
    last = words[start:]
    if len(last) < 2 or any("<" in word or ">" in word for word in last):
        return None
    if "|" not in last:
        if exit_code == 1 and last[0] in {"rg", "grep"} and (start or not stdout):
            return ExitHint.EMPTY
        return None
    if not (producer or pipefail) or (start and not pipefail):
        return None
    return _pipeline_hint(last, exit_code, stdout)


def _pipeline_hint(words: list[str], exit_code: int, stdout: str) -> ExitHint | None:
    # Only use stdout as evidence when earlier steps cannot have contributed.
    if words.count("|") != 1:
        return None
    if exit_code == 141 or (stdout and ("|", "head") in pairwise(words)):
        return ExitHint.PIPE
    return None
