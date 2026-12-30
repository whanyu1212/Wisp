"""Transient transport evidence never grants permission to replay a shell command."""

import pytest

from wisp.tools.shell.diagnostics import ExitHint, command_exit_hint

_TIMEOUT = 'failed to get run: Get "https://example.invalid": read tcp: read: operation timed out'


@pytest.mark.parametrize(
    ("command", "message", "expected"),
    [
        (
            "set -eo pipefail; timeout 60 gh run watch 12 --exit-status "
            '2>&1 | tee "$LOG_DIR/run.log" | tail -40',
            _TIMEOUT,
            "STATUS_READ",
        ),
        (
            "gh pr checks 12",
            'Post "https://example.invalid": connection reset by peer',
            "STATUS_READ",
        ),
        ("gh run watch 12", "failed to get run: HTTP 403: API rate limit exceeded", "RATE_LIMIT"),
        ("gh run watch 12", "failed to get run: HTTP 429", "RATE_LIMIT"),
        ("gh run watch 12", "failed to get run: HTTP 503", "STATUS_READ"),
        ("gh run view 12", "HTTP 503: Service Unavailable", "STATUS_READ"),
        ("gh pr view 12", "GraphQL: API rate limit exceeded", "RATE_LIMIT"),
        ("gh run watch 1", "HTTP 429: Too Many Requests", "RATE_LIMIT"),
        ("gh pr merge 12", 'Post "https://example.invalid": i/o timeout', "REMOTE"),
        ("gh api repos", "HTTP 502: Bad Gateway", "REMOTE"),
        (
            "git push origin topic",
            "fatal: unable to access 'private': Connection timed out",
            "REMOTE",
        ),
        ("curl -X POST url", "curl: (28) Operation timed out", "REMOTE"),
        ("gh run watch 12; gh pr merge 12", _TIMEOUT, "REMOTE"),
        ("gh run watch 12 | sh", _TIMEOUT, "REMOTE"),
    ],
)
def test_remote_failure_advice(command: str, message: str, expected: str) -> None:
    for stdout, stderr in ((message, ""), ("", message)):
        hint = command_exit_hint(command, 1, stdout, stderr)
        assert hint is not None and hint.name == expected
        assert "private" not in hint and "example.invalid" not in hint


@pytest.mark.parametrize(
    ("command", "code", "output"),
    [
        ("git log", 1, _TIMEOUT),
        ("gh run view 1 --log-failed", 1, _TIMEOUT),
        ("gh run view 1 --log", 1, "HTTP 503: unavailable"),
        ("gh run watch 1", 0, _TIMEOUT),
        ("gh run watch 1", 137, _TIMEOUT),
        ("gh run watch 1", 1, "test failure: operation timed out"),
        ("gh run view 123 --log", 1, "Error: test timed out"),
        ("gh pr checks", 1, "CI failed HTTP 502 tests"),
        ("gh pr checks 12", 1, "HTTP 503 handling\tfail\t2s\thttps://example.invalid\n"),
        ("gh pr checks 12", 1, "HTTP 429 handling\tfail\t2s\thttps://example.invalid\n"),
        ("gh pr view", 1, "HTTP 401: Bad credentials"),
        ("gh run view", 1, "HTTP 403: Resource not accessible"),
        ("gh run view", 1, "HTTP 404: Not Found"),
        ("gh run view", 1, 'Get "url": x509: certificate has expired'),
        ("pytest", 1, _TIMEOUT),
        ("echo gh run watch", 1, _TIMEOUT),
        ("gh run watch 1", 1, _TIMEOUT + "\n" + "a" * 18000),
    ],
)
def test_no_guess_from_job_failures_or_unrelated_output(
    command: str, code: int, output: str
) -> None:
    assert command_exit_hint(command, code, output, "") is None


def test_deadline_takes_priority_over_network_evidence() -> None:
    assert command_exit_hint("timeout 30 gh run watch 1", 124, "", _TIMEOUT) is ExitHint.WRAPPER


def test_tee_can_mask_a_watcher_disconnect() -> None:
    command = "gh run watch 12 2>&1 | tee run.log"
    assert command_exit_hint(command, 0, _TIMEOUT, "") is ExitHint.STATUS_READ
    assert command_exit_hint(command, 0, "HTTP 503", "") is None
    assert command_exit_hint("gh run view 1 --log | tail -2", 0, _TIMEOUT, "") is None
