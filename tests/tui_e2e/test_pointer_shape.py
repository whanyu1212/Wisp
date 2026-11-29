"""PTY E2E test for the resize pointer over the docked side panel's border."""

from __future__ import annotations

import fcntl
import os
import pty
import struct
import sys
import termios
from pathlib import Path

import pytest

from tests.tui_e2e.support import context_stats_ready, footer_identity_shows
from tests.tui_e2e.test_readiness import _rust_binary, _TuiProcess
from wisp import __version__

_SET = b"\x1b]22;ew-resize\x1b\\"
_RESET = b"\x1b]22;\x1b\\"
_WIDTH = 160
_ROW = 12
# The variables the pointer-shape gate reads, cleared so the developer's own terminal
# cannot turn it on or off.
_NEUTRAL_TERMINAL = {
    "TERM": "xterm-256color",
    "TERM_PROGRAM": "",
    "KITTY_WINDOW_ID": "",
    "REX_SESSION": "",
    "TMUX": "",
}


def _border_column(width: int) -> int:
    """Return the 1-based column of the docked panel's left border.

    Mirrors the panel's automatic width (``side_panel::auto_width``): 44 columns plus
    half of what is left beyond the conversation's 104, at most 52.
    """
    panel = min(44 + max(width - 44 - 104, 0) // 2, 52)
    return width - panel + 1


def _hover(column: int) -> bytes:
    return f"\x1b[<35;{column};{_ROW}M".encode()


def _start_wide_tui(
    tmp_path: Path,
    home: Path,
    *,
    width: int = 160,
    height: int = 36,
    environment: dict[str, str] | None = None,
) -> _TuiProcess:
    backend = tmp_path / "backend.py"
    backend.write_text(
        """import sys
from wisp.cli.application import main

sys.argv = [
    "wisp", "--mode", "rpc", "--provider", "fake", "--all-tools", "--session-dir", sys.argv[1]
]
main()
""",
        encoding="utf-8",
    )
    binary = _rust_binary()
    child, fd = pty.fork()
    if child == 0:
        child_environment = {
            **os.environ,
            "HOME": str(home),
            "USERPROFILE": str(home),
            "WISP_TRUST": "1",
            "WISP_TUI_IMAGES": "halfblock",
            **(environment or {}),
        }
        for key in ("WISP_PROVIDER", "WISP_MODEL", "WISP_FAKE_STREAM_INTERVAL_MS"):
            child_environment.pop(key, None)
        os.execve(
            str(binary),
            [
                str(binary),
                "--expected-backend-version",
                __version__,
                "--",
                sys.executable,
                str(backend),
                str(tmp_path / "sessions"),
            ],
            child_environment,
        )
    fcntl.ioctl(
        fd,
        termios.TIOCSWINSZ,
        struct.pack("HHHH", height, width, 0, 0),
    )
    return _TuiProcess(child, fd, termios.tcgetattr(fd))


@pytest.mark.process
@pytest.mark.parametrize(
    ("terminal_env", "expected_supported"),
    [
        ({"KITTY_WINDOW_ID": "1"}, True),
        ({"TERM_PROGRAM": "rex"}, True),
        ({"REX_SESSION": "1"}, True),
        ({}, False),
    ],
    ids=["kitty", "rex", "rex-session", "unsupported"],
)
def test_border_hover_pointer(
    tmp_path: Path, terminal_env: dict[str, str], expected_supported: bool
) -> None:
    """Supported terminals get the resize pointer across the 3-column seam; others get none."""
    home = tmp_path / "home"
    (home / ".wisp").mkdir(parents=True)
    environment = {**_NEUTRAL_TERMINAL, **terminal_env}
    tui = _start_wide_tui(tmp_path, home, width=_WIDTH, environment=environment)
    try:
        tui.wait_until(
            lambda output: context_stats_ready(output) and footer_identity_shows(output, "fake"),
            timeout=25,
            failure="wide TUI did not finish startup",
        )
        border = _border_column(_WIDTH)
        if expected_supported:
            tui.send(_hover(border - 1))
            tui.wait_until(
                lambda output: _SET in output,
                failure="hovering left of the border seam did not set the resize pointer",
            )
            offset = len(tui.output)
            tui.send(_hover(border - 10))
            tui.wait_until(
                lambda output: _RESET in output[offset:],
                failure="leaving the border did not reset the pointer",
            )
            offset = len(tui.output)
            tui.send(_hover(border + 1))
            tui.wait_until(
                lambda output: _SET in output[offset:],
                failure="hovering inside the border seam did not set the resize pointer",
            )
            offset = len(tui.output)
            tui.send(_hover(border - 2))
            tui.wait_until(
                lambda output: _RESET in output[offset:],
                failure="moving two columns left of the seam did not reset the pointer",
            )
            offset = len(tui.output)
            tui.send(_hover(border))
            tui.wait_until(
                lambda output: _SET in output[offset:],
                failure="hovering the border column did not set the resize pointer",
            )
        else:
            tui.send(_hover(border))
        tui.quit()
        output = bytes(tui.output)
        if expected_supported:
            assert output.rfind(_RESET) > output.rfind(_SET)
        else:
            assert b"\x1b]22;" not in output
    finally:
        tui.close()
