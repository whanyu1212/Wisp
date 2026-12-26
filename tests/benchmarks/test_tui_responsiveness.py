from __future__ import annotations

import os
import select
import subprocess
import sys
import termios
import time
from collections.abc import Iterator
from pathlib import Path
from unittest.mock import Mock

import psutil
import pytest

from benchmarks import tui_responsiveness as probe
from benchmarks.rust_tui_pty import FRAME_END

pytestmark = pytest.mark.benchmark


def test_blood_negotiates_split_frames(monkeypatch: pytest.MonkeyPatch) -> None:
    terminal = probe.Terminal(42, Mock(), blood=True)
    chunks = iter(
        [
            probe.SYNC_QUERY[:-1],
            b"pType a message Connecting" + probe.SHOW_CURSOR + b"Enter send" + FRAME_END[:-1],
            b"l" + b"You   Zq7Probe" + FRAME_END,
        ]
    )
    send = Mock()
    monkeypatch.setattr(terminal, "send", send)
    monkeypatch.setattr(select, "select", lambda *args: ([42], [], []))
    monkeypatch.setattr(os, "read", lambda *_: next(chunks))
    clock = iter([10, 20, 30])
    monkeypatch.setattr(time, "monotonic_ns", lambda: next(clock))

    assert terminal.startup() == (20, 20, 30)
    assert terminal.prompt_echo() == 30
    send.assert_called_once_with(b"\x1b[?2026;2$y")


def test_echo_excludes_stale_draft() -> None:
    terminal = probe.Terminal(42, Mock(), blood=False)
    terminal.frames = iter([(20, "› Zq7Probe"), (30, "› Zq7Probe"), (40, "▎Zq7Probe\nAx5Begin")])
    assert terminal.wait(probe.PROMPT) == 20
    assert terminal.prompt_echo() == 40
    assert terminal.wait(probe.FIRST) == 40


def test_editor_precedes_submit_readiness() -> None:
    terminal = probe.Terminal(42, Mock(), blood=False)

    def frames() -> Iterator[tuple[int, str]]:
        yield 10, "Loading session history"
        for now, context in [(20, "?"), (30, "100")]:
            terminal.screen.feed(
                f"\x1b[1;1H› Ask Wisp anything…\x1b[2;1Hidle ctx ~{context}".encode() + FRAME_END
            )
            yield now, "\n".join(terminal.screen.rows())

    terminal.frames = frames()
    assert terminal.startup() == (10, 20, 30)


@pytest.mark.process
def test_stalled_backend_is_stopped() -> None:
    # Simulate Blood's separate backend process group and a frontend crash.
    child = """
import os, signal
if os.fork() == 0:
    os.setpgrp()
    print(os.getpid(), flush=True)
    signal.pause()
"""
    with subprocess.Popen(
        [sys.executable, "-c", child], stdout=subprocess.PIPE, start_new_session=True
    ) as frontend:
        assert frontend.stdout is not None
        assert select.select([frontend.stdout], [], [], 5)[0]
        backend = psutil.Process(int(frontend.stdout.readline()))
        try:
            assert frontend.wait(timeout=5) == 0
            probe._stop_session(frontend)
            try:
                backend.wait(timeout=5)
            except psutil.TimeoutExpired:
                # Some container init processes don't reap orphaned children.
                assert backend.status() == psutil.STATUS_ZOMBIE
        finally:
            if backend.is_running():
                backend.kill()


def test_rejects_terminal_echo(monkeypatch: pytest.MonkeyPatch) -> None:
    terminal = probe.Terminal(42, Mock(), blood=False)
    monkeypatch.setattr(termios, "tcgetattr", lambda _: [0, 0, 0, termios.ECHO])
    with pytest.raises(RuntimeError, match="echo"):
        terminal.send(b"probe")


@pytest.mark.parametrize("backend_end", [75, 85])
def test_input_overlaps_backend_stream(
    tmp_path: Path, backend_end: int, monkeypatch: pytest.MonkeyPatch
) -> None:
    terminal = probe.Terminal(42, Mock(), blood=True)
    terminal.frames = iter(
        [
            (10, "Type a message Connecting"),
            (20, "Enter send"),
            (30, probe.PROMPT),
            (50, f"You   {probe.PROMPT}"),
            (60, probe.FIRST),
            (80, probe.DRAFT),
            (90, probe.LAST),
        ]
    )
    monkeypatch.setattr(terminal, "send", Mock(side_effect=[25, 40, 70]))
    monkeypatch.setattr(terminal, "finish", Mock())
    (tmp_path / "times.json").write_text(f'{{"first":55,"last":{backend_end}}}')
    if backend_end < 80:
        with pytest.raises(RuntimeError, match="before the final backend frame"):
            probe._measure(terminal, 0, tmp_path)
    else:
        sample = probe._measure(terminal, 0, tmp_path)
        assert sample.submit_to_first_ms == 20 / 1e6
        assert sample.first_rpc_to_paint_ms == 5 / 1e6
        assert sample.stream_input_ms == 10 / 1e6


@pytest.mark.parametrize("blood", [True, False])
def test_offline_turn_restores_terminal(blood: bool) -> None:
    key = "BLOOD_TUI_BINARY_UNDER_TEST" if blood else "RUST_TUI_BINARY_UNDER_TEST"
    if not (binary := os.environ.get(key)):
        pytest.skip(f"set {key} for a PTY smoke test")
    sample = probe.run_sample(Path(binary), blood=blood)
    assert 0 < sample.launch_to_paint_ms <= sample.launch_to_editor_ms <= sample.launch_to_ready_ms
    assert 0 <= sample.submit_to_echo_ms <= sample.submit_to_first_ms < sample.submit_to_final_ms
