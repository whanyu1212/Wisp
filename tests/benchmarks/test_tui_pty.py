"""Shared PTY helpers for the Rust terminal benchmarks."""

from __future__ import annotations

import argparse
import os
import signal

import pytest

from benchmarks import rust_tui_pty

pytestmark = pytest.mark.benchmark


def test_history_sizes_preserve_condition_order() -> None:
    assert rust_tui_pty.parse_history("12, 0, 8") == (12, 0, 8)


@pytest.mark.parametrize("value", ["", "0,", "8,two"])
def test_history_sizes_reject_missing_or_invalid_counts(value: str) -> None:
    with pytest.raises(argparse.ArgumentTypeError, match="comma-separated integers"):
        rust_tui_pty.parse_history(value)


@pytest.mark.parametrize("foreground", [0, os.getpgrp()])
def test_timeout_cleanup_never_signals_the_benchmark_process_group(
    monkeypatch: pytest.MonkeyPatch,
    foreground: int,
) -> None:
    signaled_groups: list[tuple[int, signal.Signals]] = []
    monkeypatch.setattr(os, "tcgetpgrp", lambda _fd: foreground)
    monkeypatch.setattr(os, "killpg", lambda group, sig: signaled_groups.append((group, sig)))

    rust_tui_pty.kill_process_group(123_456, 9)

    assert signaled_groups == [(123_456, signal.SIGKILL)]


def test_terminal_drain_collects_every_buffered_chunk(monkeypatch: pytest.MonkeyPatch) -> None:
    chunks = iter((b"restore-", b"terminal", b""))
    monkeypatch.setattr(rust_tui_pty, "read_available", lambda _fd: next(chunks))

    assert rust_tui_pty.drain_available(9) == b"restore-terminal"


def test_terminal_drain_rejects_a_writer_that_outlives_the_cli(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    timestamps = iter((1.0, 1.2))
    monkeypatch.setattr(rust_tui_pty.time, "monotonic", lambda: next(timestamps))
    monkeypatch.setattr(rust_tui_pty, "read_available", lambda _fd: b"still-writing")

    with pytest.raises(RuntimeError, match="did not quiesce"):
        rust_tui_pty.drain_available(9, timeout_seconds=0.1)
