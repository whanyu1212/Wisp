"""Sanitized failures from fourteen shell invocations. Never execute the samples."""

import pytest

from wisp.tools.shell.diagnostics import command_diagnostic, shell_outcome

_EDIT = "python3 - <<'PY'\n" + "# example\n" * 250 + "assert old in text\np.write_text(text)\nPY\n"
_LINT = "E501 Line too long\n  --> tests/example.py:12:101\n"
_TEST = "FAILED tests/test_demo.py::test_case - AssertionError: private\n1 failed, 5 passed in 1s"
_RUST = "test result: FAILED. 12 passed; 1 failed; 0 ignored;"
_TRACE = "Traceback (most recent call last):\n"
_STATUS = '; lint=$?; uv run mypy; types=$?; echo "lint=$lint"; exit $((fmt+lint+types))'


@pytest.mark.parametrize(
    ("command", "code", "output", "label"),
    [
        ("npm ls demo --depth=0", 1, "project@ /work\n└── (empty)\n", "No matches"),
        (
            "printf 'rpc.handshake.request update_settings' | wisp --mode rpc | python3 client.py",
            1,
            "Settings updates are idle-only; wait for active work to finish",
            "RPC busy",
        ),
        (
            "uv run ruff format --check .; fmt=$?; uv run ruff check ." + _STATUS,
            2,
            _LINT,
            "Verification",
        ),
        (
            "set -o pipefail; gh pr checks 123 --watch --interval 25 | tail -24",
            1,
            "test\tfail\t8s\thttps://example.org\t",
            "Verification",
        ),
        (
            "FORCE_COLOR=1 timeout 75 uv run --no-sync pytest -q && git diff --check",
            1,
            "\x1b[31mFAILED\x1b[0m" + _TEST[6:],
            "Verification",
        ),
        ("ruff format a.py && pytest; fmt=$?; ruff check ." + _STATUS, 1, _LINT, "Verification"),
        (
            _EDIT + 'set -o pipefail; timeout 180 cargo test -q > "check.log" 2>&1; '
            'rc=$?; tail -55 "check.log"; exit $rc',
            101,
            _RUST,
            "Verification",
        ),
        (
            _EDIT + "cargo fmt --all && cargo test",
            101,
            _TRACE + "AssertionError: private",
            "Verification",
        ),
        (
            'cargo fmt --all && timeout 140 cargo test -q > "check.log" 2>&1; '
            'rc=$?; if [ -f "check.log" ]; then grep FAILED "check.log"; fi; exit $rc',
            101,
            _RUST,
            "Verification",
        ),
        (
            "set -o pipefail; timeout 360 npm run verify:browser 2>&1 | tail -18",
            1,
            "    [mobile] › tests/demo.spec.ts:21:3 › private",
            "Verification",
        ),
        (
            "python3 -c 'inspect.getsource(len)'",
            1,
            _TRACE + "TypeError: code object was expected, got builtin_function_or_method",
            "Native callable",
        ),
        (
            "python3 check.py",
            1,
            "subprocess.py:123: in _execute_child\n"
            "E   FileNotFoundError: [Errno 2] No such file or directory: 'demo'",
            "Environment",
        ),
        (
            'set -eo pipefail; DEMO_BIN="test" timeout 120 uv run pytest 2>&1 '
            '| tee "check.log" | tail -30',
            1,
            _TEST,
            "Verification",
        ),
        ("set -e; ruff format a.py; pytest; ruff check a.py", 1, _LINT, "Verification"),
    ],
)
def test_replay_exit_evidence(command: str, code: int, output: str, label: str) -> None:
    streams = ("", output) if output.startswith(_TRACE) else (output, "")
    hint = command_diagnostic(command, code, *streams)
    assert shell_outcome(hint, code) == label
    assert "private" not in str(hint)
    assert command_diagnostic(command, 0, *streams) is None


@pytest.mark.parametrize(
    ("command", "code", "output"),
    [
        ("gh pr checks 123", 1, "description fail 1s"),
        ("gh pr checks 123; false", 1, "test\tfail\t8s\turl"),
        ("cat log; false", 101, _RUST),
        ("cargo test", 101, "thread 'test' panicked at src/a.rs:1:2:"),
        ("cargo test; false", 101, _RUST),
        ('cargo test > "a.log" 2>&1; rc=$?; cat "old.log"; exit $rc', 101, _RUST),
        ('cargo test > "a.log" 2>&1; rc=$?; tail -15 "old.log"; exit $rc', 101, _RUST),
        ("pytest && grep -C2 FAILED old.log && git diff --exit-code", 1, _TEST),
        ('ruff check .; a=$?; mypy; b=$?; echo "$(cat old.log)"; exit $((a+b))', 1, _LINT),
        ("pytest && echo done", 1, "all passed"),
        ('pytest && git diff "$(cat old.log >&2)"', 1, _TEST),
        ('pytest && git diff "`cat old.log >&2`"', 1, _TEST),
        ("echo 'ruff check .'; false", 1, _LINT),
        ("set -eo pipefail; pytest 2>&1 | tee log | tail -3 old.log", 1, _TEST),
        ("pytest && git diff", 124, _TEST),
        ("pytest && git diff", 1, "FAILED /private/path.py::test_x"),
    ],
)
def test_keep_unrelated_ambiguous_and_inconclusive_cases(
    command: str, code: int, output: str
) -> None:
    assert command_diagnostic(command, code, output, "") is None
