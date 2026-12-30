"""Fixed, advisory explanations for ambiguous shell results."""

from __future__ import annotations

import re
import shlex
from enum import StrEnum
from itertools import pairwise
from typing import TYPE_CHECKING

from wisp.tools.shell.verification import (
    CheckDiagnostic,
    captured_cargo_failure,
    verification_failure,
)

if TYPE_CHECKING:
    from wisp.events import ToolResultReady

TIMEOUT_RECOVERY = (
    "The result is inconclusive. Inspect partial output (read_output for a saved output_id) "
    "and any side effects before repeating work. For safe long checks, if available, "
    "use operation=start "
    "with lifetime_seconds and notify_on_exit=true. Respect the user's deadline."
)


class ExitHint(StrEnum):
    """Only static text can cross from the supervisor to the model as a hint."""

    GH_FLAG = (
        "[The installed gh rejected an option. Check the subcommand's --help "
        "for supported flags before changing the command.]"
    )
    GH_JQ = (
        "[gh could not parse the jq expression. Check quoting and balanced delimiters. "
        "For a read-only query, inspect --json output without the filter first.]"
    )
    CI_FAILED = (
        "[GitHub reported a failed check. Inspect the failed job on the current head "
        "before changing code. A failed check is distinct from a transport failure.]"
    )
    SETTINGS_BUSY = (
        "[Settings require an idle host. Finish active work. On a fresh connection use "
        "get_mcp_status and wait for mcp.status.updated if connecting. Check current "
        "settings before resubmitting a change.]"
    )
    EDIT_ASSERTION = (
        "[A Python edit assertion failed. Inspect the diff for partial writes and re-read "
        "the target before editing again. Run checks only after a successful edit.]"
    )
    NATIVE_SOURCE = (
        "[Python source may be unavailable for this native callable. Try inspect.getdoc "
        "or inspect.signature, handling TypeError and ValueError.]"
    )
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
    STATUS_READ = (
        "[Possible GitHub connection failure. Remote check status is unknown. "
        "If authorized, after backoff make at most one separate read-only status query "
        "(gh run view or gh pr checks) within the original deadline. "
        "Do not replay the pipeline or restart the job.]"
    )
    REMOTE = (
        "[Possible transport failure. The remote operation may have taken effect. "
        "Verify remote state with an authorized read before considering any retry.]"
    )
    RATE_LIMIT = (
        "[Possible rate limit. Respect Retry-After or the reset time and the original "
        "deadline. Verify remote state before retrying. Do not loop or replay writes.]"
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
    EMPTY_PACKAGE = (
        "[No matching top-level package in this npm tree. Exit 1 can be expected for "
        "this probe. Check the workspace and manifest before changing dependencies.]"
    )
    EXECUTABLE = (
        "[A subprocess could not start. Check the executable with shutil.which in "
        "the same environment, then verify cwd and PATH. Ask before installing.]"
    )
    BROWSER_LOG = (
        "[Playwright test output found. The cause is unknown from this summary. "
        "Read the full failure or saved log before retrying or changing browsers.]"
    )
    BROWSER = (
        "[Playwright browser unavailable. Check the required revision and "
        "PLAYWRIGHT_BROWSERS_PATH in this environment. A scratch install may have expired. "
        "Get authorization before downloading.]"
    )
    NATIVE_IMPORT = (
        "[A native Python extension failed to load. Check the interpreter, platform "
        "and installed wheel compatibility before changing dependencies.]"
    )
    CACHE = (
        "[An offline cache may lack a required package. Check the dependency requirements "
        "and cache. Do not enable network access or install packages without authorization.]"
    )
    PIPE = (
        "[A downstream reader may have closed early (broken pipe or SIGPIPE). "
        "For finite checks, capture output directly instead of piping to head. "
        "This does not establish that the producer succeeded.]"
    )
    EMPTY = "[The rg or grep search normally exits 1 for no matches. Check the pattern and scope.]"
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


_PYTHON_STDIN = re.compile(r"""python3?[ \t]+-[ \t]+<<[ \t]*(['"]?)(\w{1,32})\1[ \t]*""")
_FOLLOWING_CHECK = re.compile(
    r"^(?:set -o pipefail;[ \t]*)?(?:g?timeout [0-9]+[smhd]?[ \t]+)?"
    r"(?:uv run (?:--no-sync )?)?"
    r"(?:cargo (?:fmt|test|check|clippy|build)|pytest|ruff|mypy)(?:[ \t\n;&|]|$)"
)


def unguarded_edit_check(command: str) -> bool:
    """Match a standalone Python edit followed immediately by an unconditional check.

    This is a narrow usability guard, not a shell parser. Leave scripts with
    explicit control flow or status handling alone.
    """
    following = _after_python_edit(command)
    return following is not None and bool(_FOLLOWING_CHECK.match(following))


def _after_python_edit(command: str) -> str | None:
    """Return the commands after an edit, including an empty string for a standalone edit."""
    if len(command) > 65536 or not command.startswith("python"):
        return None
    header, _, rest = command.partition("\n")
    match = _PYTHON_STDIN.fullmatch(header)
    if not match:
        return None
    script, delimiter, following = (rest + "\n").partition(f"\n{match[2]}\n")
    if (
        delimiter
        and re.search(r"^[ \t]*assert\b", script, re.M)
        and re.search(r"^[ \t]*\w+\.write_(?:text|bytes)\(", script, re.M)
    ):
        return following.strip()
    return None


def command_diagnostic(
    command: str, exit_code: int, stdout: str, stderr: str, *, incomplete: bool = False
) -> ExitHint | CheckDiagnostic | None:
    """Prefer known shell and setup explanations over optional check details."""
    hint = command_exit_hint(command, exit_code, stdout, stderr, incomplete=incomplete)
    if hint or exit_code in (0, 124, 137, 141, 143):
        return hint
    # An edit can be long. Tokenize only a bounded trailing check, never its Python body.
    following = _after_python_edit(command)
    check = command if following is None else following
    if len(check) > 2048:
        return None
    match = _REMOTE_COMMAND.match(check)
    if (
        exit_code == 1
        and match
        and match["client"] == "gh"
        and check[match.end() :].startswith("pr checks ")
        and _GITHUB_STATUS.fullmatch(check[match.end() :])
        and re.search(r"^[^\t\n]{1,200}\tfail\t[^\t\n]{0,40}\t", stdout[-8192:], re.M)
    ):
        return ExitHint.CI_FAILED
    if exit_code == 101 and (cargo := captured_cargo_failure(check, stdout)):
        return cargo
    return verification_failure(_check_words(check), stdout, stderr)


# Keep only the runner name from a quoted scratch virtualenv. Match at the
# command position before _status_words replaces all quoted arguments.
_SCRATCH_RUNNER = re.compile(
    r'^(?P<prefix>set -o pipefail; +)?"\$WISP_SCRATCH_DIR/[A-Za-z0-9_-]{1,64}/bin/'
    r'(?P<runner>python3?|pytest|mypy|ruff)"(?= |$)'
)


def _check_words(command: str) -> list[str]:
    """Unwrap status sums only when each term was saved from a preceding check."""
    before, separator, total = command.rpartition("; exit $((")
    # Reject substitutions before quoted text collapses to a placeholder. The
    # only admitted arithmetic is a validated sum of saved statuses below.
    if "$(" in (before if separator else command) or "`" in command:
        return []
    if not separator:
        return _status_words(_SCRATCH_RUNNER.sub(r"\g<prefix>\g<runner>", command))
    if not total.endswith("))"):
        return []
    names = total[:-2].split("+")
    if not 2 <= len(names) <= 8 or any(not re.fullmatch(r"[a-zA-Z_]\w{0,31}", n) for n in names):
        return []
    words = _status_words(before)
    if words[-3:] == [";", "echo", "ARG"]:
        # A substitution or literal log excerpt could be the source of the diagnostic.
        if not re.search(r'; echo "[\w]+=\$\w+(?: \w+=\$\w+){0,7}"$', before):
            return []
        words = words[:-3]
    saved: list[str] = []
    checks: list[str] = []
    for word in words:
        if word.endswith("=$?") and checks[-1:] == [";"]:
            saved.append(word[:-3])
            checks.pop()
        else:
            checks.append(word)
    return checks if saved == names else []


_PACKAGE_PROBE = re.compile(
    r"npm (?:ls|list) (?:@[a-z0-9][a-z0-9._-]*/)?[a-z0-9][a-z0-9._-]* --depth=0"
)
_EMPTY_TREE = re.compile(r"[^ \r\n]+@[^ \r\n]* [^\r\n]+\r?\n└── \(empty\)(?:\r?\n){0,2}")
_BROWSER_TAIL = re.compile(
    r"(?:set -o pipefail; +)?(?:g?timeout \d+[smhd]? +)?npm run (?:test|verify):browser"
    r"(?: 2>&1)? \| tail -\d+"
)
_SUBPROCESS_MISSING = re.compile(
    r"""^(?:E +)?FileNotFoundError: \[Errno 2\] No such file or directory: """
    r"""['"][A-Za-z0-9_][A-Za-z0-9_.+-]{0,127}['"]$""",
    re.M,
)


def _missing_executable(stream: str) -> bool:
    """Distinguish a missing program from an ordinary failed file read."""
    tail = stream[-16384:]
    _, frame, detail = tail.rpartition("subprocess.py")
    return bool(
        frame and "_execute_child" in detail[:96] and _SUBPROCESS_MISSING.search(detail[:2048])
    )


_GH_FLAG_ERROR = re.compile(
    r"unknown flag: (--[A-Za-z0-9-]{1,64})\r?\n\r?\nUsage: +gh pr (checks|view) "
)
_GH_JQ_ERROR = re.compile(
    r"failed to parse jq expression \(line [0-9]{1,6}, column [0-9]{1,6}\)\r?(?:\n|$)"
)
_BROWSER_SPAWN_ERROR = re.compile(r"terminal-browser: spawn [A-Za-z0-9_.-]{1,96} ENOENT(?:\r?\n)?")


def _client_hint(command: str, stderr: str) -> ExitHint | None:
    """Match a single client invocation against its own diagnostic.

    Args:
        command (str): Bounded shell input.
        stderr (str): Complete error stream.

    Returns:
        ExitHint | None: Fixed advice for recognized failures of read-only commands.
    """
    if not stderr.startswith(("terminal-browser:", "unknown flag:", "failed to parse jq")):
        return None
    if "$(" in command or "`" in command:
        return None
    words = _status_words(command)
    if not words or any(re.search(r"[|;&<>]", word) for word in words):
        return None
    if words[:2] == ["terminal-browser", "open"] and _BROWSER_SPAWN_ERROR.fullmatch(stderr):
        return ExitHint.EXECUTABLE
    if (
        words[0] in {"timeout", "gtimeout"}
        and len(words) >= 2
        and re.fullmatch(r"[0-9]+[smhd]?", words[1])
    ):
        words = words[2:]
    if words[:3] not in (["gh", "pr", "checks"], ["gh", "pr", "view"]):
        return None
    options = words[3:]
    if "--" in options:
        options = options[: options.index("--")]
    if match := _GH_FLAG_ERROR.match(stderr):
        if match[1] in options and match[2] == words[2]:
            return ExitHint.GH_FLAG
    if _GH_JQ_ERROR.match(stderr) and ("--jq" in options or "-q" in options):
        return ExitHint.GH_JQ
    return None


def command_exit_hint(
    command: str, exit_code: int, stdout: str, stderr: str, *, incomplete: bool = False
) -> ExitHint | None:
    """Select a hint without changing command status, streams, or execution."""
    if exit_code == 0:
        composition = _composition_hint(command, stderr)
        if composition or len(command) > 2048 or "|" not in command:
            return composition
        return _remote_hint(command, stdout, stderr, masked=True)
    if (
        "<<" in command
        and "$(" in command
        and "unexpected EOF while looking for matching" in stderr
    ):
        return ExitHint.HEREDOC
    if (
        exit_code == 1
        and len(command) <= 2048
        # The host exits normally after a rejected command. Only advise on a
        # failed client pipeline that checked the response, never on EOF alone.
        and "rpc.handshake.request" in command
        and "update_settings" in command
        and "wisp --mode rpc |" in command
        and any(
            "Settings updates are idle-only" in part[-4096:]
            or "Settings unchanged: MCP servers are connecting" in part[-4096:]
            for part in (stdout, stderr)
        )
    ):
        return ExitHint.SETTINGS_BUSY
    trace = stderr[-16384:]
    if exit_code not in (124, 137, 141, 143) and "Traceback (most recent call last):" in trace:
        if (
            re.search(r"^AssertionError(?:$|:)", trace, re.M)
            and _after_python_edit(command) is not None
        ):
            return ExitHint.EDIT_ASSERTION
        if "inspect.getsource(" in command[:2048] and re.search(
            r"^TypeError: [^\n]{0,180}expected, got builtin_function_or_method$", trace, re.M
        ):
            return ExitHint.NATIVE_SOURCE
    if exit_code == 124 and _has_deadline_wrapper(command):
        return ExitHint.WRAPPER
    if exit_code in (126, 127):
        return ExitHint.LAUNCH
    if exit_code == 2 and "syntax error" in stderr.lower():
        return ExitHint.SYNTAX
    if exit_code == 1 and not incomplete and len(command) <= 2048:
        if client := _client_hint(command, stderr):
            return client
    if exit_code == 1 and _missing_executable(stderr):
        return ExitHint.EXECUTABLE
    if "No such file or directory" in stderr:
        return ExitHint.PATH
    if exit_code in (1, 141) and not stderr and not incomplete and len(command) <= 2048:
        if status := _pipeline_or_search(command, exit_code, stdout):
            return status
    if exit_code not in (124, 137, 141, 143) and len(command) <= 2048:
        if remote := _remote_hint(command, stdout, stderr):
            return remote
    if exit_code == 1:
        if _missing_executable(stdout):
            return ExitHint.EXECUTABLE
        if (
            not incomplete
            and not stderr
            and len(command) <= 300
            and len(stdout) <= 4096
            and _PACKAGE_PROBE.fullmatch(command.strip())
            and _EMPTY_TREE.fullmatch(stdout)
        ):
            return ExitHint.EMPTY_PACKAGE
    if setup := _environment_hint(command, exit_code, stdout, stderr):
        return setup
    if (
        exit_code == 1
        and len(command) <= 256
        and _BROWSER_TAIL.fullmatch(command.strip())
        and re.search(r"^ +\[[\w.-]{1,32}\] › tests/[^\n]{1,180}:\d+:\d+ › ", stdout[-8192:], re.M)
    ):
        return ExitHint.BROWSER_LOG
    return None


SETUP_HINTS = frozenset(
    {
        ExitHint.LAUNCH,
        ExitHint.EXECUTABLE,
        ExitHint.IMPORT,
        ExitHint.MODULE,
        ExitHint.NODE,
        ExitHint.BROWSER,
        ExitHint.CACHE,
        ExitHint.NATIVE_IMPORT,
    }
)
REMOTE_HINTS = frozenset({ExitHint.STATUS_READ, ExitHint.REMOTE, ExitHint.RATE_LIMIT})


class ShellOutcome(StrEnum):
    """Fixed summaries for shell results. Never derive these from formatted text."""

    EMPTY = "No matches"
    SETUP = "Environment"
    REMOTE = "Transport"
    LIMIT = "Rate limit"
    CHECK = "Verification"
    PIPELINE = "Check pipeline"
    PIPE = "Broken pipe?"
    PATH = "Missing path?"
    WRAPPER = "Possible timeout"
    SYNTAX = "Shell syntax"
    BUSY = "RPC busy"
    NATIVE = "Native callable"


def result_outcome(event: ToolResultReady) -> ShellOutcome | None:
    """Accept only known summaries compatible with a recorded shell exit."""
    if (
        event.name != "bash"
        or event.is_error
        or event.failure_code is not None
        or event.process_state in {"cancelled", "timed_out", "running"}
        or event.exit_code is None
        or event.summary is None
    ):
        return None
    try:
        outcome = ShellOutcome(event.summary)
    except ValueError:
        return None
    if outcome is ShellOutcome.EMPTY and event.exit_code != 1:
        return None
    if (outcome is ShellOutcome.PIPELINE) != (event.exit_code == 0):
        return None
    return outcome


def shell_outcome(hint: ExitHint | CheckDiagnostic | None, code: int) -> ShellOutcome | None:
    """Select a short advisory label independently of the output preview budget."""
    if hint is None or hint is ExitHint.LIFETIME:
        return None
    if code == 0:
        return ShellOutcome.PIPELINE
    if isinstance(hint, CheckDiagnostic):
        return ShellOutcome.CHECK
    if hint in SETUP_HINTS:
        return ShellOutcome.SETUP
    if hint in REMOTE_HINTS:
        return ShellOutcome.LIMIT if hint is ExitHint.RATE_LIMIT else ShellOutcome.REMOTE
    # Client option and jq errors have detailed hints but are not shell syntax errors.
    return {
        ExitHint.EDIT_ASSERTION: ShellOutcome.CHECK,
        ExitHint.CI_FAILED: ShellOutcome.CHECK,
        ExitHint.SETTINGS_BUSY: ShellOutcome.BUSY,
        ExitHint.NATIVE_SOURCE: ShellOutcome.NATIVE,
        ExitHint.EMPTY_PACKAGE: ShellOutcome.EMPTY,
        ExitHint.BROWSER_LOG: ShellOutcome.CHECK,
        ExitHint.EMPTY: ShellOutcome.EMPTY,
        ExitHint.PIPE: ShellOutcome.PIPE,
        ExitHint.PATH: ShellOutcome.PATH,
        ExitHint.WRAPPER: ShellOutcome.WRAPPER,
        ExitHint.SYNTAX: ShellOutcome.SYNTAX,
        ExitHint.HEREDOC: ShellOutcome.SYNTAX,
    }.get(hint)


_REMOTE_COMMAND = re.compile(
    r"^(?:set -e?o pipefail;[ \t]*)?(?:g?timeout [0-9]+[smhd]?[ \t]+)?"
    r"(?P<client>gh|git(?= (?:clone|fetch|pull|push|ls-remote)\b)|curl)[ \t]+"
)
_GITHUB_STATUS = re.compile(
    r"(?:run (?:watch|view)|pr (?:view|checks))"
    r"(?:[ \t]+[a-zA-Z0-9_./:=,-]+)*"
    r"(?:[ \t]+2>&1)?"
    r'(?: *\| *tee +(?:[a-zA-Z0-9_./-]+|"\$[A-Za-z_]\w*/[a-zA-Z0-9_./-]+"))?'
    r"(?: *\| *tail +-?[0-9]+)?"
)
_RATE_LIMIT = re.compile(
    r"^(?:HTTP 429(?=:|$)|(?:gh: |GraphQL: |HTTP 403: )?(?:API rate limit exceeded|"
    r"You have exceeded a secondary rate limit))",
    re.M | re.I,
)
_TRANSPORT = re.compile(
    r"^(?:HTTP (?:502|503|504)(?=:|$)|curl: \((?:7|28|52|56)\) |"
    r"(?:(?:Get|Post|Put|Patch|Delete) \"https?://|"
    r"fatal: unable to access |error connecting to )[^\n]{0,1024}"
    r"(?:timed out|i/o timeout|connection reset by peer|TLS handshake timeout|"
    r"temporary failure in name resolution|connection refused))",
    re.I | re.M,
)


def _remote_hint(
    command: str, stdout: str, stderr: str, *, masked: bool = False
) -> ExitHint | None:
    """Recognize evidence for advice only. Never authorize or replay shell text."""
    command = command.strip()
    match = _REMOTE_COMMAND.match(command)
    if not match:
        return None
    if match["client"] == "gh" and re.search(r"(?:^|\s)--log(?:-failed)?(?:\s|=|$)", command):
        stdout = ""
    args = command[match.end() :]
    status = match["client"] == "gh" and _GITHUB_STATUS.fullmatch(args)
    if masked and not (status and args.startswith("run watch ")):
        return None
    # A job name in a tab-separated check row is not an HTTP response.
    prefix = "failed to get run: "
    output = "\n".join(
        line.removeprefix(prefix)
        for stream in (stderr, stdout)
        for line in stream[-8192:].splitlines()
        if "\t" not in line and (not masked or line.startswith(prefix))
    )
    if _RATE_LIMIT.search(output):
        return ExitHint.RATE_LIMIT
    if not _TRANSPORT.search(output):
        return None
    if status:
        return ExitHint.STATUS_READ
    return ExitHint.REMOTE


def _offline_uv_failure(command: str, stderr: str) -> bool:
    """Require both an offline invocation and uv's explicit registry or cache evidence.

    Args:
        command (str): Bounded shell input.
        stderr (str): Captured error stream.

    Returns:
        bool: Whether uv reported an unavailable package in offline mode.
    """
    if "--offline" not in command or "$(" in command or "`" in command:
        return False
    words = " ".join(_status_words(command))
    # A sync may be followed by read-only package checks on success.
    match = re.fullmatch(
        r"(?:UV_[A-Z_]+=[A-Za-z0-9_./-]+ )*uv (lock|sync) ([A-Za-z0-9_.= -]+)"
        r"( && uv pip check(?: --python ARG)?(?: && ARG --version)?)?",
        words,
    )
    if not match or "--offline" not in match[2].split():
        return False
    tail = " ".join(stderr[-16384:].split())
    if match[1] == "lock":
        return (
            not match[3]
            and "needs to be downloaded from a registry" in tail
            and "Packages were unavailable because the network was disabled." in tail
        )
    return (
        "Failed to download" in tail
        and (
            "Network connectivity is disabled, but the "
            "requested data wasn't found in the cache for:"
        )
        in tail
    )


def _environment_hint(command: str, code: int, stdout: str, stderr: str) -> ExitHint | None:
    """Recognize bounded setup evidence, including diagnostics redirected into stdout.

    Args:
        command (str): Original shell invocation.
        code (int): Nonzero process exit.
        stdout (str): Captured standard output.
        stderr (str): Captured error stream.

    Returns:
        ExitHint | None: Fixed setup guidance if a diagnostic is recognized.
    """
    if len(command) <= 2048:
        if code == 1 and _offline_uv_failure(command, stderr):
            return ExitHint.CACHE
        if code in (1, 2, 4) and re.search(
            r"^(?:E +)?ImportError: dlopen\([^\n]{1,1024}\.so, 0x[0-9a-fA-F]+\):",
            stderr[-16384:],
            re.M,
        ):
            words = _check_words(command)
            if re.fullmatch(r"(?:python3? -m )?pytest(?: [^|;&<>]+)?", " ".join(words)):
                return ExitHint.NATIVE_IMPORT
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
    # A print-only preview reads the entire stream. Do not generalize to
    # arbitrary sed programs, additional inputs, or a failed upstream producer.
    if (
        exit_code == 1
        and not stdout
        and pipefail
        and last[0] in {"rg", "grep"}
        and last.count("|") == 1
        and last[-4:] == ["|", "sed", "-n", "ARG"]
        and "$(" not in command
        and "`" not in command
        and re.search(r"\| *sed +-n +'1,[1-9][0-9]{0,5}p' *$", command)
    ):
        return ExitHint.EMPTY
    return _pipeline_hint(last, exit_code, stdout)


def _pipeline_hint(words: list[str], exit_code: int, stdout: str) -> ExitHint | None:
    # Only use stdout as evidence when earlier steps cannot have contributed.
    if words.count("|") != 1:
        return None
    if exit_code == 141 or (stdout and ("|", "head") in pairwise(words)):
        return ExitHint.PIPE
    return None
