"""Compare release clients in fresh 100x24 PTYs against one offline RPC workload."""

from __future__ import annotations

import argparse
import json
import os
import pty
import select
import subprocess
import sys
import tempfile
import termios
import time
from collections.abc import Iterator
from contextlib import ExitStack, suppress
from dataclasses import asdict, dataclass
from pathlib import Path

import psutil

from benchmarks.rust_tui_pty import (
    FRAME_END,
    PaintedScreen,
    distribution,
    drain_available,
    elapsed_ms,
    footer_idle,
    plain_text,
    welcome_ready,
)
from benchmarks.support import environment
from wisp import __version__

PROMPT = "Zq7Probe"
DRAFT = "Kv9Draft"
FIRST = "Ax5Begin"
LAST = "Wj3Final"
SYNC_QUERY = b"\x1b[?2026$p"
SHOW_CURSOR = b"\x1b[?25h"


@dataclass(frozen=True)
class Sample:
    launch_to_paint_ms: float
    launch_to_editor_ms: float
    launch_to_ready_ms: float
    idle_input_ms: float
    submit_to_echo_ms: float
    submit_to_first_ms: float
    stream_input_ms: float
    submit_to_final_ms: float
    first_rpc_to_paint_ms: float
    final_rpc_to_paint_ms: float


def _environment(root: Path) -> dict[str, str]:
    # Don't inherit credentials, project configuration or provider overrides.
    return {
        "HOME": str(root),
        "PATH": os.defpath,
        "TERM": "xterm-256color",
        "PYTHONPATH": str(Path(__file__).resolve().parents[1] / "src"),
        "PYTHON": sys.executable,
        "PROBE": str(Path(__file__).resolve().with_name("tui_probe_backend.py")),
        "WISP_PROBE_TIMES": str(root / "times.json"),
        "WISP_TRUST": "0",
        "WISP_TUI_MOUSE": "0",
        "WISP_FAKE_RESPONSE_PREFIX": FIRST,
        "WISP_FAKE_RESPONSE_SUFFIX": LAST,
        "WISP_FAKE_STREAM_INTERVAL_MS": "40",
        "WISP_FAKE_RESPONSE_WORDS": "12",
    }


class Terminal:
    """Read complete updates and timestamp the read containing their final byte."""

    def __init__(self, fd: int, process: subprocess.Popen[bytes], *, blood: bool):
        self.fd = fd
        self.process = process
        self.blood = blood
        self.screen = PaintedScreen()
        self.output = bytearray()
        self.last_frame: tuple[int, str] = (0, "")
        self.frames = self._frames()

    def send(self, keys: bytes) -> int:
        if termios.tcgetattr(self.fd)[3] & termios.ECHO:
            raise RuntimeError("PTY echo would invalidate input timing")
        sent = time.monotonic_ns()
        if os.write(self.fd, keys) != len(keys):
            raise RuntimeError("short PTY write")
        return sent

    def _frames(self) -> Iterator[tuple[int, str]]:
        # Blood's initial paint precedes negotiation of synchronized updates.
        end = SHOW_CURSOR if self.blood else FRAME_END
        pending = bytearray()
        answered = False
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            if not select.select([self.fd], [], [], 0.1)[0]:
                if self.process.poll() is not None:
                    break
                continue
            chunk = os.read(self.fd, 65536)
            now = time.monotonic_ns()
            self.output.extend(chunk)
            if len(self.output) > 4 * 1024 * 1024:
                raise RuntimeError("unexpectedly large PTY output")
            pending.extend(chunk)
            if not answered and SYNC_QUERY in self.output:
                self.send(b"\x1b[?2026;2$y")
                answered = True
            while (index := pending.find(end)) >= 0:
                boundary = index + len(end)
                frame = bytes(pending[:boundary])
                del pending[:boundary]
                end = FRAME_END
                if self.blood:
                    # Blood writes these short ASCII markers in one update, using
                    # relative cursor moves outside PaintedScreen's vocabulary.
                    yield now, plain_text(frame)
                else:
                    self.screen.feed(frame)
                    yield now, "\n".join(self.screen.rows())

    def wait(self, marker: str) -> int:
        # A single repaint can contain several milestones.
        if marker in self.last_frame[1]:
            return self.last_frame[0]
        for now, text in self.frames:
            self.last_frame = now, text
            if marker in text:
                return now
        raise RuntimeError(f"no complete update for {marker!r}; exit={self.process.poll()}")

    def prompt_echo(self) -> int:
        # A pending repaint can still show the pre-submit composer draft.
        if self.blood:
            return self.wait(f"You   {PROMPT}")
        return self.wait(f"▎{PROMPT}")

    def startup(self) -> tuple[int, int, int]:
        first = None
        editor = None
        placeholder = "Type a message" if self.blood else "› Ask Wisp anything"
        for now, text in self.frames:
            if first is None and text.strip():
                first = now
            if editor is None and placeholder in text:
                editor = now
            # Ratatui can edit during its context refresh, but submit() rejects
            # a prompt until session_sync_pending() clears. Blood can edit while connecting.
            ready = "Enter send" in text if self.blood else welcome_ready(self.screen.rows())
            if ready and first is not None and editor is not None:
                return first, editor, now
        raise RuntimeError(f"no ready screen; exit={self.process.poll()}")

    def finish(self) -> None:
        # The last word and the idle footer can arrive in the same frame.
        if self.blood:
            self.wait("Completed")
            self.send(b"\x04")
        else:
            while not footer_idle(self.screen.rows()):
                if next(self.frames, None) is None:
                    raise RuntimeError("no idle screen after stream")
            self.send(b"\x15/quit\r")

        # Drain while waiting: the final redraw can exceed the PTY buffer.
        deadline = time.monotonic() + 10
        while self.process.poll() is None:
            if time.monotonic() >= deadline:
                raise RuntimeError("client did not exit")
            if select.select([self.fd], [], [], 0.05)[0]:
                self.output.extend(os.read(self.fd, 65536))
        self.output.extend(drain_available(self.fd))
        if self.process.returncode or b"\x1b[?1049l" not in self.output:
            raise RuntimeError("client did not exit cleanly and leave alternate screen")


def _measure(terminal: Terminal, launched: int, root: Path) -> Sample:
    paint, editor, ready = terminal.startup()
    typed = terminal.send(PROMPT.encode())
    idle = terminal.wait(PROMPT)
    submitted = terminal.send(b"\r")
    echo = terminal.prompt_echo()
    first = terminal.wait(FIRST)
    during = terminal.send(DRAFT.encode())
    draft = terminal.wait(DRAFT)
    final = terminal.wait(LAST)
    terminal.finish()
    rpc = json.loads((root / "times.json").read_text(encoding="utf-8"))
    if not typed <= idle < submitted <= echo <= first < during <= draft < final:
        raise RuntimeError("missing prompt echo or draft outside visible streaming interval")
    if not submitted <= rpc["first"] <= first:
        raise RuntimeError("first word outside RPC timing interval")
    if not draft < rpc["last"] <= final:
        raise RuntimeError("draft must be painted before the final backend frame")
    return Sample(
        elapsed_ms(launched, paint),
        elapsed_ms(launched, editor),
        elapsed_ms(launched, ready),
        elapsed_ms(typed, idle),
        elapsed_ms(submitted, echo),
        elapsed_ms(submitted, first),
        elapsed_ms(during, draft),
        elapsed_ms(submitted, final),
        elapsed_ms(rpc["first"], first),
        elapsed_ms(rpc["last"], final),
    )


def _stop_session(process: subprocess.Popen[bytes]) -> None:
    """Stop a failed run, including Blood's separately grouped RPC child.

    Args:
        process (subprocess.Popen[bytes]): Frontend launched in a fresh POSIX session.
    """
    if process.poll() is None:
        process.terminate()
        with suppress(subprocess.TimeoutExpired):
            process.wait(timeout=2)
        if process.poll() is None:
            process.kill()
    # Both clients keep the backend in their private session, even if its
    # parent has already exited and the backend has been reparented.
    for member in psutil.process_iter():
        with suppress(ProcessLookupError, PermissionError, psutil.NoSuchProcess):
            if os.getsid(member.pid) == process.pid:
                member.kill()


def run_sample(binary: Path, *, blood: bool) -> Sample:
    """Measure one fresh frontend and backend.

    Args:
        binary (Path): Release executable from the backend's revision.
        blood (bool): Select Blood's CLI and frame conventions.

    Returns:
        Sample: Durations in milliseconds for a complete offline turn.

    Raises:
        RuntimeError: A milestone, timing invariant or terminal check failed.
    """
    with tempfile.TemporaryDirectory() as directory, ExitStack() as stack:
        root = Path(directory)
        project = root / "project"
        project.mkdir()
        backend = root / "wisp"
        backend.write_text(
            '#!/bin/sh\nexec "$PYTHON" -B -P "$PROBE" "$@" --provider fake\n', encoding="utf-8"
        )
        backend.chmod(0o700)
        args = (
            ["--rpc", str(backend)]
            if blood
            else ["--expected-backend-version", __version__, "--", str(backend), "--mode", "rpc"]
        )
        master, slave = pty.openpty()
        stack.callback(os.close, master)
        stack.callback(os.close, slave)
        termios.tcsetwinsize(slave, (24, 100))
        original = termios.tcgetattr(slave)
        env = _environment(root)
        command = [str(binary.resolve(strict=True)), *args]
        launched = time.monotonic_ns()
        with subprocess.Popen(
            command,
            stdin=slave,
            stdout=slave,
            stderr=slave,
            cwd=project,
            env=env,
            start_new_session=True,
        ) as process:
            try:
                sample = _measure(Terminal(master, process, blood=blood), launched, root)
            except BaseException:
                _stop_session(process)
                raise
        restored = termios.tcgetattr(slave)
        if sys.platform == "darwin":
            # Darwin can set the transient retype-pending bit on return to cooked mode.
            restored[3] &= ~termios.PENDIN
            original[3] &= ~termios.PENDIN
        if restored != original:
            raise RuntimeError("client did not restore terminal attributes")
        return sample


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--blood", type=Path, required=True)
    parser.add_argument("--ratatui", type=Path, required=True)
    parser.add_argument("--runs", type=int, default=6)
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be positive")
    clients = [("blood", args.blood), ("ratatui", args.ratatui)]
    samples: dict[str, list[dict[str, float]]] = {name: [] for name, _ in clients}
    for _ in range(args.runs):
        for name, binary in clients:
            samples[name].append(asdict(run_sample(binary, blood=name == "blood")))
        clients.reverse()
    summary = {
        name: {key: asdict(distribution([row[key] for row in rows])) for key in rows[0]}
        for name, rows in samples.items()
    }
    print(
        json.dumps({"environment": environment(), "samples": samples, "summary": summary}, indent=2)
    )


if __name__ == "__main__":
    main()
