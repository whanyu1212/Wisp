"""Bounded, advisory check diagnostics. Only process status decides success."""

from __future__ import annotations

import re
from dataclasses import dataclass

# Keep locations and test identifiers, never parameters, source excerpts or error payloads.
_PATH = r"(?:[A-Za-z0-9_][A-Za-z0-9_./-]{0,119}\.[A-Za-z0-9]{1,8})"
_POS = _PATH + r":\d{1,8}(?::\d{1,8})?"
_SGR = re.compile(r"\x1b\[[0-9;]*m")
_PYTEST = re.compile(
    rf"^(?:FAILED|ERROR) ({_PATH}(?:::[a-zA-Z_][\w]{{0,60}}){{0,3}})(?=\[|\s|$)", re.M | re.ASCII
)
_CARGO_PANIC = re.compile(
    rf"^thread '([\w:.-]{{1,90}})' (?:\(\d+\) )?panicked at ({_POS})", re.M | re.ASCII
)
_RUST_ERROR = re.compile(r"^error(?:\[(E\d{4})\])?:", re.M)
_RUST_LOCATION = re.compile(rf"^ *--> ({_POS})", re.M)
_RUFF = re.compile(rf"^({_POS}): ([A-Z]{{1,6}}\d{{2,5}})\b", re.M)
_RUFF_BLOCK = re.compile(rf"^([A-Z]{{1,6}}\d{{2,5}}) [^\n]*\n *--> ({_POS})", re.M)
_FORMAT = re.compile(rf"^Would reformat: ({_PATH})$", re.M)
_MYPY = re.compile(rf"^({_POS}): error: [^\n]*?  \[([a-z0-9-]{{1,40}})\]$", re.M)
_BROWSER = re.compile(rf"^ *\d+\) \[([\w.-]{{1,32}})\] › ({_POS})(?: ›|$)", re.M | re.ASCII)


@dataclass(frozen=True, slots=True)
class CheckDiagnostic:
    """Selected fields from a failing tool's output, never a verdict."""

    tool: str
    location: str
    reason: str = ""
    counts: str = ""

    def summary(self) -> str:
        fields = self.tool, self.counts, self.location, self.reason
        return " · ".join(field for field in fields if field)

    def recovery(self) -> str:
        """Suggest a focused next check without turning output into shell arguments."""
        if self.tool == "ruff":
            if self.reason == "E501":
                return "Inspect and wrap the long line manually. Formatting alone may leave it."
            if self.reason == "formatting":
                return "Format only your own edits if authorized, then lint changed files."
        if self.tool == "cargo" and (self.reason.startswith("panic in ") or not self.reason):
            return "Narrow by package and test filter. Confirm the test ran before the full suite."
        return ""


def _check_commands(words: list[str]) -> list[str]:
    """Only recognize chains consisting entirely of checks and known wrappers."""
    if words[:4] == ["set", "-o", "pipefail", ";"]:
        words = words[4:]
        if "|" in words:
            tail = words[words.index("|") + 1 :]
            if not re.fullmatch(r"tail(?: -(?:n ?)?[0-9]+)?", " ".join(tail)):
                return []
            words = words[: words.index("|")]
    elif words[:3] == ["set", "-e", ";"]:
        words = words[3:]
    if any(w in {"|", "||", "&", "|&", "<", ">", ">>", "<<"} for w in words):
        return []
    tools: list[str] = []
    start = 0
    for i, token in enumerate([*words, ";"]):
        if token in {";", "&&"}:
            tool = _runner(words[start:i])
            if tool is None or tool in tools:
                return []
            tools.append(tool)
            start = i + 1
    return tools


def _runner(words: list[str]) -> str | None:
    if words[:1] in (["timeout"], ["gtimeout"]) and len(words) >= 2:
        if not re.fullmatch(r"\d+[smhd]?", words[1]):
            return None
        words = words[2:]
    if words[:2] == ["uv", "run"]:
        words = words[2:]
        while words and words[0] in {"--no-sync", "--offline", "--locked", "--frozen"}:
            words = words[1:]
    if words[:2] in (["python", "-m"], ["python3", "-m"]):
        words = words[2:]
    return _tool_name(words)


def _tool_name(words: list[str]) -> str | None:
    if not words:
        return None
    if words[0] == "cargo" and words[1:2] in (["test"], ["check"], ["build"], ["clippy"]):
        return "cargo"
    if words[0] in {"npx", "pnpm"}:
        words = words[1:]
    if words[:2] == ["playwright", "test"] or words[:3] in (
        ["npm", "run", "test:browser"],
        ["npm", "run", "verify:browser"],
    ):
        return "Playwright"
    return words[0] if words and words[0] in {"pytest", "mypy", "ruff"} else None


_TOTALS = {
    "pytest": re.compile(
        r"^=* *[1-9]\d{0,7} failed(?:, \d{1,8} (?:passed|skipped|"
        r"xfailed|xpassed|warnings?|errors?|deselected)){0,8}"
        r"(?: in \d+(?:\.\d+)?s)? *=*$",
        re.M,
    ),
    "cargo": re.compile(r"^test result: FAILED\. \d{1,8} passed; [1-9]\d{0,7} failed;", re.M),
    "Playwright": re.compile(r"^ *[1-9]\d{0,7} failed *$", re.M),
}


def _counts(tool: str, output: str) -> str:
    lines = _TOTALS[tool].findall(output)
    if len(lines) != 1:
        return ""
    counts = {
        kind: count for count, kind in re.findall(r"\b([0-9]{1,8}) (failed|passed)\b", lines[0])
    }
    return " · ".join(f"{counts[k]} {k}" for k in ("failed", "passed") if k in counts)


def _cargo(output: str) -> CheckDiagnostic | None:
    if error := _RUST_ERROR.search(output):
        if location := _RUST_LOCATION.search(output, error.end()):
            return CheckDiagnostic("cargo", location[1], error[1] or "compiler error")
    if failed := re.search(r"^test ([a-zA-Z0-9_:.-]{1,120}) \.\.\. FAILED$", output, re.M):
        # With --no-capture even passing should_panic tests print panic locations.
        matching = [m for m in _CARGO_PANIC.finditer(output) if m[1] == failed[1]]
        if len(matching) == 1:
            return CheckDiagnostic(
                "cargo", matching[0][2], f"panic in {failed[1]}", _counts("cargo", output)
            )
        return CheckDiagnostic("cargo", failed[1], counts=_counts("cargo", output))
    return None


def _lint(tool: str, output: str) -> CheckDiagnostic | None:
    if tool == "mypy":
        if match := _MYPY.search(output):
            return CheckDiagnostic(tool, match[1], match[2])
    elif match := _RUFF.search(output):
        return CheckDiagnostic(tool, match[1], match[2])
    elif block := _RUFF_BLOCK.search(output):
        return CheckDiagnostic(tool, block[2], block[1])
    elif formatting := _FORMAT.search(output):
        return CheckDiagnostic(tool, formatting[1], "formatting")
    return None


def verification_failure(words: list[str], stdout: str, stderr: str) -> CheckDiagnostic | None:
    """Extract one compact diagnostic from a recognized, already failed check.

    Args:
        words (list[str]): Bounded shell tokens.
        stdout (str): Captured standard output.
        stderr (str): Captured standard error.

    Returns:
        CheckDiagnostic | None: Selected evidence or None for ambiguous output.
    """
    tools = _check_commands(words)
    if not tools:
        return None
    for stream in (stderr, stdout):
        output = _SGR.sub("", stream[-16384:]).replace("\r\n", "\n")
        for tool in tools:
            if diagnostic := _extract(tool, output):
                return diagnostic
    return None


def _extract(tool: str, output: str) -> CheckDiagnostic | None:
    if tool == "cargo":
        return _cargo(output)
    if tool in {"ruff", "mypy"}:
        return _lint(tool, output)
    if tool == "pytest" and (failed := _PYTEST.search(output)):
        line = output[failed.end() :].partition("\n")[0]
        reason = "AssertionError" if re.match(r"^(?:\[[^\]]*\])? - AssertionError\b", line) else ""
        return CheckDiagnostic(tool, failed[1], reason, _counts(tool, output))
    if tool == "Playwright" and (test := _BROWSER.search(output)):
        block = output[test.end() :].split("\n", 1)
        first = block[1].lstrip() if len(block) > 1 else ""
        reason = "timeout" if first.startswith("TimeoutError:") else "test failure"
        return CheckDiagnostic(tool, test[2], f"{test[1]} · {reason}", _counts(tool, output))
    return None
