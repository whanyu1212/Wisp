from __future__ import annotations

import errno
import fcntl
import os
import pty
import select
import signal
import struct
import sys
import termios
import time
from pathlib import Path

import pytest

from tests.tui_e2e.support import (
    complete_logged_commands,
    context_stats_ready,
    footer_identity_shows,
    frame_cursor,
    reap,
    run_settled,
    screen_rows,
    screen_shows,
    welcome_ready,
)


def _frame(body: bytes) -> bytes:
    return b"\x1b[?2026h" + body + b"\x1b[?2026l"


def test_run_settled_ignores_partial_frame() -> None:
    """A frame cut off after the response but before its status cells is not idle.

    This is the CI failure on main 194e3d3a: the test saw the response with the
    welcome frame's ``idle`` still last, sent Ctrl+C while the prompt was running,
    and the TUI cancelled instead of quitting.
    """

    welcome = _frame("Ask Wisp anything\x1b[2;1H ◖• idle◗ ◖Ask◗ build ◖ctx ~30%◗".encode())
    running = _frame("fake response to: hi\x1b[2;1H ◖● working◗".encode())
    partial = welcome + running[: running.index(b"working")]

    assert not run_settled(partial, len(welcome), b"fake", b"response", b"to:")
    assert not run_settled(welcome + running, len(welcome), b"fake", b"response", b"to:")
    settled = welcome + running + _frame("\x1b[2;1H ◖• idle◗   ".encode())
    assert run_settled(settled, len(welcome), b"fake", b"response", b"to:")


def test_screen_rows_skip_terminal_control_output() -> None:
    # The title, a notification and the bell are written between frames; a terminal
    # shows none of them on the screen, even at the cursor the frame left on the footer.
    control = b"\x1b]0;Wisp \xc2\xb7 working \xc2\xb7 app\x07\x1b]9;Wisp finished\x1b\\\x07"
    output = _frame("\x1b[2;1H◖• idle◗".encode()) + control + _frame(b"")
    assert screen_rows(output) == ["", "◖• idle◗"]
    assert run_settled(output, 0)


def test_screen_rows_join_partial_repaints() -> None:
    # The second frame rewrites only the cells that differ, as Ratatui does.
    output = _frame(b"\x1b[2;3Hworking") + _frame(b"\x1b[2;3Hidle\x1b[2;7H\x1b[K")
    assert screen_rows(output) == ["", "  idle"]

    reused = _frame("\x1b[2;1H◖• idea◗".encode()) + _frame(b"\x1b[2;6Hl\x1b[2;7He")
    assert screen_rows(reused)[-1] == "◖• idle◗"
    assert run_settled(reused + _frame(b""), 0, b"l")


@pytest.mark.parametrize(
    "panel", ["", "  │ panel", "      Click filter to search", "      ◖• idle◗"]
)
@pytest.mark.parametrize(
    ("start_cap", "end_cap", "join"), [("◖", "◗", "❯"), ("\ue0b6", "\ue0b4", "\ue0b0")]
)
def test_wide_footer_uses_activity_badge(
    panel: str, start_cap: str, end_cap: str, join: str
) -> None:
    # The branch says idle in both frames. The state badge to its right settles the run.
    identity = f"\x1b[1;1H fake · build{join} Ask{join} /srv/wisp · fix/idle "
    telemetry = f"\x1b[2;1H {start_cap}ctx ~30%{end_cap}     Ctrl+G help{panel}"
    working = _frame(f"{identity}    {start_cap}● working{end_cap}{panel}{telemetry}".encode())
    approval = _frame(
        f"{identity}    {start_cap}● approval needed{end_cap}{panel}{telemetry}".encode()
    )
    idle = _frame(f"{identity}       {start_cap}• idle{end_cap}{panel}{telemetry}".encode())

    assert not run_settled(working, 0, b"fix/idle")
    assert not run_settled(approval, 0, b"fix/idle")
    assert run_settled(idle, 0, b"fix/idle")


@pytest.mark.parametrize("left,right", [("◖", "◗"), ("\ue0b6", "\ue0b4")])
def test_adaptive_footer_tracks_settlement(left: str, right: str) -> None:
    model = f"{left}fake{right} Ask "
    ctx = f"{left}ctx ~30%{right} "
    idle = _frame(f"{model}fix/idle  {ctx}Ctrl+G help │ F6 browse".encode())
    running = _frame(f"\x1b[1;1H{model}fix/idle  {ctx}Esc interrupt\x1b[K".encode())
    assert run_settled(idle)
    assert run_settled(_frame(f"╰────╯\x1b[2;1H   {ctx}Ctrl+G help │ F6 browse".encode()))
    assert not run_settled(idle + running)
    assert not run_settled(_frame(f"{model}approval {ctx}n deny".encode()))
    assert not run_settled(_frame(f"{model}stopping fix/idle {ctx}Ctrl+G help".encode()))
    assert not run_settled(running + idle[:-1])


@pytest.mark.parametrize("cost", ["", "<$0.0001 ", "≥<$0.0001 "])
def test_idle_with_branch_and_cost(cost: str) -> None:
    footer = f"◖fake◗ Ask ⑂ trust   ◖ctx ~30%◗ {cost}Ctrl+G help"
    assert run_settled(_frame(footer.encode()))


def test_quiet_footer_tracks_settlement_across_partial_repaints() -> None:
    idle = _frame("\x1b[23;1H› Ask Wisp anything…\x1b[24;1Hfake · high   ctx ~30% Ask".encode())
    running = _frame(
        "\x1b[8;1Hfake response to: hello\x1b[23;1H› Steer Wisp…\x1b[K"
        "\x1b[24;1Hfake · high   ctx ~30% Esc interrupt Ask".encode()
    )
    settled = _frame(
        "\x1b[23;1H› Ask Wisp anything…\x1b[24;1Hfake · high   ctx ~30% Ask\x1b[K".encode()
    )
    assert run_settled(idle)
    assert not run_settled(idle + running, len(idle), b"response")
    assert not run_settled(idle + running + settled[:-1], len(idle), b"response")
    assert run_settled(idle + running + settled, len(idle), b"response")


@pytest.mark.parametrize(
    ("footer", "settled"),
    [
        ("fake ⑂ stopping   ctx ~30% Ask", True),
        ("fake   ctx ~30% ↑↓ menu │ Ctrl+G help", True),
        ("fake   ctx ~30%", True),
        ("fake stopping    ctx ~30% Ctrl+G help Ask", False),
        ("fake configuring   ctx ~30% Ask", False),
        ("fake approval   ctx ~30% n deny Ask", False),
        ("fake trust   ctx ~30% Ctrl+G help Ask", False),
        ("fake ✗ error   ctx ~30% Ask", False),
        ("fake   ctx ~30% Esc Ask", False),
        ("ctx ~30%", False),
        ("Read the current ctx ~30%", False),
        ("│ fake response to: ctx ~30% Ask", False),
    ],
)
def test_quiet_footer_understands_attention(footer: str, settled: bool) -> None:
    assert run_settled(_frame(footer.encode())) is settled


def test_providerless_footer_needs_the_idle_composer() -> None:
    context = "\x1b[24;91Hctx ~30%"
    assert run_settled(_frame(("\x1b[22;4H› Ask Wisp anything…" + context).encode()))
    assert not run_settled(_frame(("\x1b[22;4H› Steer Wisp…" + context).encode()))
    assert not run_settled(_frame(("A transcript message" + context).encode()))


def test_quiet_footer_identity_and_scope() -> None:
    model = "custom-model · effort"
    footer = _frame(f"\x1b[24;1H{model} ⑂ plan   ctx ~30% Ask".encode())
    assert footer_identity_shows(footer, model)
    assert not footer_identity_shows(footer, "custom-models")
    assert not footer_identity_shows(footer, "plan")
    assert footer_identity_shows(_frame(f"{model}   ctx ~30% Ask plan".encode()), "plan")
    assert not footer_identity_shows(_frame(f"{model} (last confirmed)   ctx ~30%".encode()), model)
    assert not footer_identity_shows(_frame(f"{model} response in the transcript".encode()), model)


@pytest.mark.parametrize("reading", [" Context    ~30%", "~3K · 30% context  /context"])
def test_quiet_footer_with_docked_context(reading: str) -> None:
    output = _frame(
        f"\x1b[5;110H{reading}\x1b[24;1Hfake · high ⑂ plan"
        "\x1b[24;91HAsk plan\x1b[24;110HTab focus · Ctrl+P hide".encode()
    )
    assert context_stats_ready(output)
    assert run_settled(output)
    assert footer_identity_shows(output, "fake")
    assert footer_identity_shows(output, "plan")


@pytest.mark.parametrize(
    ("footer", "settled", "plan"),
    [
        ("fake /repo ⑂ main Esc interrupt Ask", False, False),
        ("fake /repo ⑂ main Ask plan", True, True),
        ("fake /repo ⑂ Esc Ask", True, False),
        ("fake /repo ⑂ plan", True, False),
    ],
)
def test_packed_quiet_footer_with_docked_context(footer: str, settled: bool, plan: bool) -> None:
    output = _frame(
        f"\x1b[5;110H Context    ~30%\x1b[22;4H› draft\x1b[24;1H{footer}"
        "     F8 focus · Ctrl+P hide".encode()
    )
    assert run_settled(output) is settled
    assert footer_identity_shows(output, "plan") is plan


def test_quiet_footer_with_active_composer() -> None:
    output = _frame("\x1b[23;1H› Steer Wisp…\x1b[24;1Hfake   ctx ~30% Ask".encode())
    assert not run_settled(output)


def test_welcome_requires_a_complete_frame() -> None:
    welcome = _frame(b"Browse commands")
    assert not welcome_ready(welcome[:-1])
    assert welcome_ready(welcome)


def test_run_settled_respects_offset() -> None:
    output = _frame("fake response to: old\x1b[2;1H◖• idle◗".encode())

    assert not run_settled(output, len(output), b"response")
    assert run_settled(output, 0, b"response")


@pytest.mark.parametrize(
    ("footer", "settled"),
    [
        ("idle YOLO (session) ctx ~…", True),
        ("idle edits/session build", True),
        ("working Ask ctx ~30% · idle", False),
        ("◖• idle ctx ~30%", False),
        ("idle text", False),
    ],
)
def test_compact_status_without_badge(footer: str, settled: bool) -> None:
    assert run_settled(_frame(footer.encode())) is settled


@pytest.mark.parametrize(
    ("output", "expected"),
    [
        (_frame(b"idle \xc2\xb7 ctx ~\xe2\x80\xa6"), False),
        (_frame(b"idle \xc2\xb7 ctx ~?"), False),
        (b"\x1b[?2026hidle \xc2\xb7 ctx ~30%", False),
        (
            _frame(
                b"idle \xc2\xb7 ctx \xe2\x96\xb0\xe2\x96\xb0\xe2\x96\xb0"
                b"\xe2\x96\xb1\xe2\x96\xb1\xe2\x96\xb1\xe2\x96\xb1\xe2\x96\xb1"
                b"\xe2\x96\xb1\xe2\x96\xb1 ~30%"
            ),
            True,
        ),
        (_frame(b"idle \xc2\xb7 ctx ~30%"), True),
        (_frame(b"idle \xc2\xb7 ctx 0%"), True),
        (_frame(b"idle \xc2\xb7 ctx ~0"), True),
        (_frame(b"idle \xc2\xb7 ctx ~11.0k"), True),
        (_frame(b"\x1b[2;1Hctx ~\xe2\x80\xa6") + _frame(b"\x1b[2;6H0"), True),
        (_frame(b"\x1b[1;1Hctx ~30%\x1b[2;1Hidle \xc2\xb7 ctx ~\xe2\x80\xa6"), False),
        (_frame(b"\x1b[2;1Hidle \xe2\x94\x82 Ctrl+G help \xe2\x94\x82 Ctrl+P panel"), False),
        (
            _frame(
                b"\x1b[1;1H\xe2\x94\x82 ~3.0K \xc2\xb7 30% context   "
                b"$0.01 \xc2\xb7 /context \xe2\x94\x82\x1b[2;1Hidle \xe2\x94\x82 Ctrl+G help"
            ),
            True,
        ),
        (
            _frame(
                b"\x1b[1;1H\xe2\x94\x82 ~0 context   /context \xe2\x94\x82"
                b"\x1b[2;1Hidle \xe2\x94\x82 Ctrl+G help"
            ),
            True,
        ),
    ],
    ids=[
        "loading-ellipsis",
        "unloaded-question",
        "partial-frame",
        "wide-meter",
        "narrow-percent",
        "exact-percent",
        "token-count-zero",
        "token-count-k",
        "differential-update",
        "resumed-transcript-false-positive",
        "docked-panel-unloaded",
        "docked-panel-percent",
        "docked-panel-no-window",
    ],
)
def test_context_stats_ready_ignores_placeholders(output: bytes, expected: bool) -> None:
    assert context_stats_ready(output) is expected


def test_frame_cursor_reads_only_a_shown_cursor() -> None:
    """Drawing moves in a frame that hides the cursor are not a cursor position."""

    shown = b"\x1b[?2026h\x1b[5;9Hlogo\x1b[?25h\x1b[26;6H\x1b[?2026l"
    hidden = b"\x1b[?2026h\x1b[3;40Hlogo\x1b[?25l\x1b[?2026l"
    straddling = b"\x1b[26;9Htail\x1b[?25h\x1b[26;9H\x1b[?2026l"

    assert frame_cursor(shown) == (26, 6)
    assert frame_cursor(shown + hidden) is None
    assert frame_cursor(straddling) is None


def test_reap_kills_and_reaps_a_pty_child() -> None:
    """Cleanup returns promptly even when the child would never exit by itself."""

    child_pid, terminal_fd = pty.fork()
    if child_pid == 0:
        os.execvp(sys.executable, [sys.executable, "-c", "import time; time.sleep(60)"])
    started = time.monotonic()

    reap(child_pid, terminal_fd, timeout=10)

    assert time.monotonic() - started < 10
    with pytest.raises(ChildProcessError):
        os.waitpid(child_pid, os.WNOHANG)


def test_command_log_ignores_incomplete_records(tmp_path: Path) -> None:
    path = tmp_path / "commands.jsonl"
    assert complete_logged_commands(path) == []
    path.write_bytes(b'{"type":"prompt"}\n{"type":"follow_up"')
    assert complete_logged_commands(path) == [{"type": "prompt"}]
    with path.open("ab") as log:
        log.write(b"}\n")
    assert complete_logged_commands(path) == [{"type": "prompt"}, {"type": "follow_up"}]


@pytest.mark.process
@pytest.mark.parametrize("mouse_enabled", [False, True], ids=["keyboard", "mouse"])
@pytest.mark.parametrize(
    ("exercise_prompt", "expected_exit"),
    [(True, 0), (False, 1)],
    ids=["prompt-stream-and-quit", "frontend-killed"],
)
def test_rust_tui_cross_language_smoke(
    tmp_path: Path,
    exercise_prompt: bool,
    expected_exit: int,
    mouse_enabled: bool,
) -> None:
    binary_value = os.environ.get("RUST_TUI_BINARY_UNDER_TEST")
    if binary_value is None:
        pytest.skip("set RUST_TUI_BINARY_UNDER_TEST to a built wisp-tui binary")
    binary = Path(binary_value).resolve(strict=True)

    child_pid, terminal_fd = pty.fork()
    if child_pid == 0:
        environment = {
            **os.environ,
            "WISP_PROVIDER": "fake",
            "WISP_MODEL": "",
            "WISP_RUST_TUI_BINARY": str(binary),
            "WISP_TRUST": "1",
            "WISP_TUI_MOUSE": "1" if mouse_enabled else "0",
        }
        os.execve(
            sys.executable,
            [
                sys.executable,
                "-m",
                "wisp",
                "tui",
                "--session-dir",
                str(tmp_path),
            ],
            environment,
        )

    fcntl.ioctl(terminal_fd, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
    initial_terminal = termios.tcgetattr(terminal_fd)
    output = bytearray()
    status: int | None = None
    context_redrawn = False
    deadline = time.monotonic() + 20
    prompt_sent = False
    resubmit_at = 0.0
    response_seen = False
    quit_sent = False
    terminal_output = bytearray()
    rust_process_group: int | None = None
    try:
        while time.monotonic() < deadline:
            readable, _, _ = select.select([terminal_fd], [], [], 0.05)
            if readable:
                try:
                    chunk = os.read(terminal_fd, 65536)
                    output.extend(chunk)
                    terminal_output.extend(chunk)
                except OSError as exc:
                    if exc.errno != errno.EIO:
                        raise
            if not context_redrawn and context_stats_ready(output):
                fcntl.ioctl(terminal_fd, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 81, 0, 0))
                context_redrawn = True
                output.clear()
                continue
            if context_redrawn and not prompt_sent and welcome_ready(output):
                if not exercise_prompt:
                    rust_process_group = os.tcgetpgrp(terminal_fd)
                    os.kill(rust_process_group, signal.SIGKILL)
                    quit_sent = True
                else:
                    os.write(terminal_fd, b"hello rust\r")
                    resubmit_at = time.monotonic() + 0.5
                prompt_sent = True
            # A prompt submitted while the startup context refresh is still
            # running is refused and stays in the composer; send Enter again.
            if (
                exercise_prompt
                and prompt_sent
                and not response_seen
                and time.monotonic() >= resubmit_at
                and screen_shows(terminal_output, "› hello rust")
            ):
                os.write(terminal_fd, b"\r")
                resubmit_at = time.monotonic() + 0.5
            # Streaming can draw "fake" and "response" in separate frames with
            # cursor movements between them; the raw PTY bytes need not be adjacent.
            if exercise_prompt and not response_seen and b"response" in output:
                response_seen = True
            if (
                exercise_prompt
                and response_seen
                and not quit_sent
                and run_settled(output, 0, b"response")
            ):
                # Ctrl-C while the prompt is still running now cancels rather
                # than quitting. Wait until the header returns to idle first.
                os.write(terminal_fd, b"\x03")
                quit_sent = True
            waited_pid, waited_status = os.waitpid(child_pid, os.WNOHANG)
            if waited_pid == child_pid:
                status = waited_status
                break
        if status is None:
            pytest.fail(f"Rust TUI smoke test timed out; output={bytes(output)!r}")
    finally:
        if status is None:
            reap(child_pid, terminal_fd)

    assert prompt_sent, bytes(output)
    assert quit_sent, bytes(output)
    for mode in (1000, 1002, 1003, 1006):
        assert (f"\x1b[?{mode}h".encode() in terminal_output) is mouse_enabled
        if mouse_enabled:
            assert f"\x1b[?{mode}l".encode() in terminal_output
    if exercise_prompt:
        assert response_seen, bytes(output)
        # Ratatui may place cursor-control sequences between adjacent cells, so
        # assert the submitted prompt's words independently in the PTY stream.
        assert b"hello" in output
        assert b"rust" in output
    assert os.waitstatus_to_exitcode(status) == expected_exit, bytes(output)
    assert termios.tcgetattr(terminal_fd) == initial_terminal
    if rust_process_group is not None:
        with pytest.raises(ProcessLookupError):
            os.killpg(rust_process_group, 0)
