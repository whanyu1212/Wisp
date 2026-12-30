"""Small sanitized excerpts from verification tools, no runtime dependencies."""

from pathlib import Path

import anyio
import pytest

from wisp.tools.context import ToolContext
from wisp.tools.shell.diagnostics import command_diagnostic
from wisp.tools.shell.tool import BashTool
from wisp.tools.shell.verification import CheckDiagnostic


@pytest.mark.process
@pytest.mark.parametrize("operation", ["run", "start"])
def test_failure_summary_preserves_raw_output(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, operation: str
) -> None:
    tool = tmp_path / "pytest"
    tool.write_text(
        "#!/bin/sh\necho 'FAILED tests/a.py::test_a - AssertionError: detail'\n"
        "echo '1 failed, 12 passed in 1s'\nexit 1\n"
    )
    tool.chmod(0o700)
    monkeypatch.setenv("PATH", str(tmp_path) + ":/usr/bin:/bin")

    async def run() -> None:
        shell = BashTool()
        args: dict[str, object] = {"operation": operation, "command": "pytest -q"}
        if operation == "start":
            args.update(yield_seconds=5, until="exit")
        try:
            result = await shell.run(args, ToolContext(cwd=tmp_path))
            assert result.data["exit_code"] == 1
            assert result.data["stdout"] == (
                "FAILED tests/a.py::test_a - AssertionError: detail\n1 failed, 12 passed in 1s\n"
            )
            assert (
                "[pytest · 1 failed · 12 passed · tests/a.py::test_a · AssertionError]"
                in result.text
            )
        finally:
            await shell.aclose()

    anyio.run(run)


@pytest.mark.parametrize(
    ("command", "output", "expected"),
    [
        (
            'set -o pipefail; "$WISP_SCRATCH_DIR/env/bin/python" -m pytest -q 2>&1 | tail -16',
            "FAILED tests/a.py::test_x",
            "pytest · tests/a.py::test_x",
        ),
        (
            '"$WISP_SCRATCH_DIR/env/bin/mypy" tests',
            "tests/a.py:11: error: private  [arg-type]",
            "mypy · tests/a.py:11 · arg-type",
        ),
        (
            "uv run --no-sync pytest",
            "\x1b[31mFAILED\x1b[0m tests/x.py::test_x[private] - AssertionError: private"
            "\n2 failed, 4 passed in 0.4s",
            "pytest · 2 failed · 4 passed · tests/x.py::test_x · AssertionError",
        ),
        (
            "cargo test",
            "test unit::test_x ... FAILED\n"
            "thread 'unit::test_x' panicked at src/lib.rs:9:3:\nprivate"
            "\ntest result: FAILED. 8 passed; 1 failed;",
            "cargo · 1 failed · 8 passed · src/lib.rs:9:3 · panic in unit::test_x",
        ),
        (
            "set -e; uv run --no-sync ruff check .; timeout 120 uv run --no-sync pytest",
            "FAILED tests/a.py::test_b\n1 failed, 3 passed",
            "pytest · 1 failed · 3 passed · tests/a.py::test_b",
        ),
        ("cargo test", "test net::connect ... FAILED\n", "cargo · net::connect"),
        (
            "cargo check",
            "error[E0308]: private\n  --> src/lib.rs:11:4",
            "cargo · src/lib.rs:11:4 · E0308",
        ),
        (
            "cargo clippy",
            "error: private\n --> src/x.rs:1:1",
            "cargo · src/x.rs:1:1 · compiler error",
        ),
        ("ruff check .", "E501 private\n  --> src/x.py:2:7", "ruff · src/x.py:2:7 · E501"),
        ("ruff check .", "src/x.py:5:2: F401 private", "ruff · src/x.py:5:2 · F401"),
        ("ruff format --check", "Would reformat: src/x.py", "ruff · src/x.py · formatting"),
        (
            "python -m mypy",
            "src/x.py:55: error: private  [assignment]",
            "mypy · src/x.py:55 · assignment",
        ),
        (
            "npm run test:browser",
            "  1) [mobile] › tests/a.spec.ts:43:1 › private\nTimeoutError: private\n1 failed",
            "Playwright · 1 failed · tests/a.spec.ts:43:1 · mobile · timeout",
        ),
    ],
)
def test_summary_selects_only_bounded_fields(command: str, output: str, expected: str) -> None:
    diagnostic = command_diagnostic(command, 1, "", output)
    assert isinstance(diagnostic, CheckDiagnostic)
    assert diagnostic.summary() == expected


@pytest.mark.parametrize(
    ("command", "status", "output"),
    [
        ('echo "$WISP_SCRATCH_DIR/env/bin/pytest"', 1, "FAILED a.py::test_a"),
        ('"$WISP_SCRATCH_DIR/env/bin/python" -m pytest && false', 1, "FAILED a.py::test_a"),
        ("echo pytest", 1, "FAILED a.py::test_a"),
        ("pytest; false", 1, "FAILED a.py::test_a"),
        ("pytest", 0, "FAILED a.py::test_a"),
        ("pytest", 1, "123 passed"),
        ("pytest", 1, "FAILED /private/secret.py::test_a"),
        ("pytest", 1, "FAILED a.py::test_a\n" + "x" * 20000),
        ("pytest", 1, "FAILED /private/x.py::test_a"),
        ("pytest; echo ok", 1, "FAILED a.py::test_a"),
        ("cargo test", 124, "test net::foo ... FAILED"),
    ],
)
def test_no_verdict_from_untrusted_or_unrelated_text(
    command: str, status: int, output: str
) -> None:
    assert command_diagnostic(command, status, output, "") is None


@pytest.mark.parametrize("suffix", ["; false", " || false", " old.log", " -n 10 file"])
def test_rejects_unrelated_tail_input_or_status(suffix: str) -> None:
    assert (
        command_diagnostic("set -o pipefail; pytest | tail" + suffix, 1, "FAILED a.py::test_a", "")
        is None
    )


def test_parameter_is_not_a_failure_reason_or_summary() -> None:
    output = "FAILED tests/a.py::test_a[42 failed, 99 passed, AssertionError] - ValueError"
    result = command_diagnostic("set -o pipefail; pytest | tail -n 10", 1, output, "")
    assert isinstance(result, CheckDiagnostic)
    assert result.summary() == "pytest · tests/a.py::test_a"


def test_browser_failure_requires_evidence_for_this_test() -> None:
    progress = "[mobile] › a.ts:1:1 › first"
    assert command_diagnostic("npx playwright test", 1, progress, "") is None
    output = f"1) {progress}\nError: failed\n2) [mobile] › b.ts:2:2 › second\nTimeoutError: slow"
    result = command_diagnostic("npx playwright test", 1, output, "")
    assert isinstance(result, CheckDiagnostic)
    assert result.summary() == "Playwright · a.ts:1:1 · mobile · test failure"


@pytest.mark.parametrize("split", [True, False])
def test_expected_panic_is_not_a_failure_location(split: bool) -> None:
    panics = (
        "thread 'a_expected' panicked at src/a.rs:1:2:\n"
        "thread 'z_actual' panicked at src/z.rs:3:4:\n"
    )
    results = "test a_expected ... ok\ntest z_actual ... FAILED\n"
    diagnostic = command_diagnostic(
        "cargo test -- --no-capture",
        101,
        results if split else results + panics,
        panics if split else "",
    )
    assert isinstance(diagnostic, CheckDiagnostic)
    assert diagnostic.summary() == (
        "cargo · z_actual" if split else "cargo · src/z.rs:3:4 · panic in z_actual"
    )


def test_unconfirmed_panic_is_not_a_failure_location() -> None:
    assert (
        command_diagnostic("cargo test", 101, "", "thread 'expected' panicked at src/a.rs:1:2:")
        is None
    )


@pytest.mark.parametrize(
    ("command", "output", "advice"),
    [
        ("ruff check", "src/x.py:7:101: E501 private", "wrap"),
        ("ruff format --check", "Would reformat: src/x.py", "changed files"),
        ("cargo test", "test visual_tests::test_x ... FAILED", "test filter"),
        ("cargo check", "error: compiler error\n --> src/x.rs:1:2", ""),
    ],
)
def test_recovery_depends_on_evidence(command: str, output: str, advice: str) -> None:
    result = command_diagnostic(command, 1, output, "")
    assert isinstance(result, CheckDiagnostic)
    if advice:
        assert advice in result.recovery()
    else:
        assert not result.recovery()
    assert "private" not in result.recovery()
