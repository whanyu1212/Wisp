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
from collections.abc import Callable
from dataclasses import dataclass, field
from pathlib import Path

import pytest

from tests.tui_e2e.support import (
    CONTEXT_STATS_BACKEND,
    context_stats_ready,
    run_settled,
    screen_shows,
    welcome_ready,
)
from wisp import __version__

_PRESSURE_BACKEND = (
    CONTEXT_STATS_BACKEND
    + r"""
import json
import os
import select
import sys
import time
from pathlib import Path

from wisp.events import (
    AgentCompleted,
    AgentStarted,
    MessageCompleted,
    MessageDelta,
    MessageStarted,
    RpcCommandFinished,
    RpcConnectionCatalogReported,
    RpcConnectionCatalogSnapshot,
    RpcConnectionMethodSnapshot,
    RpcConnectionProviderSnapshot,
    RpcMessagesReported,
    ToolCallRequested,
    ToolResultReady,
)


mode = sys.argv[1]
pid_path = Path(sys.argv[2])
release_path = Path(sys.argv[3])
burst_done_path = Path(sys.argv[4])
pid_path.write_text(str(os.getpid()), encoding="utf-8")


def emit(event):
    sys.stdout.write(event.model_dump_json() + "\n")
    sys.stdout.flush()


def emit_fragmented(event):
    frame = event.model_dump_json() + "\n"
    for offset in range(0, len(frame), 7):
        sys.stdout.write(frame[offset:offset + 7])
        sys.stdout.flush()


stdin_fd = sys.stdin.fileno()
stdin_buf = bytearray()
stdin_eof = False
pending_commands = []


def read_command(*, timeout=None):
    global stdin_eof
    while b"\n" not in stdin_buf:
        if stdin_eof:
            return None
        if timeout is not None:
            readable, _, _ = select.select([stdin_fd], [], [], timeout)
            if not readable:
                return None
        chunk = os.read(stdin_fd, 4096)
        if not chunk:
            stdin_eof = True
            return None
        stdin_buf.extend(chunk)
    raw, _, remainder = stdin_buf.partition(b"\n")
    stdin_buf[:] = remainder
    return json.loads(raw.decode("utf-8"))


def next_command():
    if pending_commands:
        return pending_commands.pop(0)
    return read_command()


request = next_command()
print(json.dumps({
    "type": "rpc.handshake.accepted",
    "backend_package_version": request["frontend_version"],
    "capabilities": [],
    "limits": {
        "max_client_frame_bytes": 67108864,
        "max_server_frame_bytes": 67108864,
    },
}), flush=True)

while (command := next_command()) is not None:
    command_type = command["type"]
    command_id = command["id"]
    if command_type == "get_messages":
        emit(RpcMessagesReported(command_id=command_id))
        emit(RpcCommandFinished(
            command_id=command_id,
            command_type=command_type,
            ok=True,
        ))
        if mode in {"long-session", "terminal-safety"} and burst_done_path.exists():
            release_path.touch()
    elif command_type == "get_session_stats":
        report_stats(command)
    elif command_type == "get_connection_catalog":
        if mode == "terminal-safety":
            hostile = (
                "p\x1b]0;T\x07\x1b]52;c;QQ==\x07\x1b[H\x1b[5n\x1b[c"
                "\x1bP$qm\x1b\\\u202eCONNECTION-SAFE-TAIL"
            )
            emit_fragmented(RpcConnectionCatalogReported(
                command_id=command_id,
                catalog=RpcConnectionCatalogSnapshot(providers=(
                    RpcConnectionProviderSnapshot(
                        id="hostile",
                        label="Hostile",
                        methods=(RpcConnectionMethodSnapshot(
                            provider=hostile,
                            label="API key",
                            kind="api_key",
                            source="missing",
                        ),),
                    ),
                )),
            ))
        else:
            emit(RpcConnectionCatalogReported(
                command_id=command_id,
                catalog=RpcConnectionCatalogSnapshot(),
            ))
        emit(RpcCommandFinished(
            command_id=command_id,
            command_type=command_type,
            ok=True,
        ))
    elif command_type == "prompt":
        prompt_id = command_id
        emit(AgentStarted(session_id="pressure-session"))
        emit(MessageStarted(turn=1))
        if mode == "signal-burst":
            wave_frames = []
            for index in range(128):
                marker = f"SIGNAL-BURST-{index:04d}:"
                delta = marker + ("x" * (1024 - len(marker)))
                wave_frames.append(MessageDelta(turn=1, delta=delta).model_dump_json() + "\n")
            wave = "".join(wave_frames)
            burst_deadline = time.monotonic() + 8.0
            for _ in range(800):
                sys.stdout.write(wave)
                sys.stdout.flush()
                incoming = read_command(timeout=0.005)
                if incoming is not None:
                    pending_commands.append(incoming)
                    if incoming["type"] == "cancel":
                        break
                if stdin_eof or time.monotonic() >= burst_deadline:
                    break
            completion_frames = [
                MessageCompleted(
                    turn=1,
                    content="BURST-FIRST BURST-LAST",
                    finish_reason="stop",
                ).model_dump_json() + "\n",
                AgentCompleted(
                    session_id="pressure-session",
                    turns=1,
                    outcome="completed",
                ).model_dump_json() + "\n",
                RpcCommandFinished(
                    command_id=command_id,
                    command_type="prompt",
                    ok=True,
                ).model_dump_json() + "\n",
            ]
            sys.stdout.write("".join(completion_frames))
            sys.stdout.flush()
            burst_done_path.touch()
        elif mode in {"burst", "long-session", "terminal-safety"}:
            # One bounded write makes the producer substantially outrun terminal
            # rendering and exercises admission beyond the 64-event queue.
            frames = []
            if mode == "long-session":
                event_count = 1_205
                for index in range(event_count):
                    turn = index + 1
                    frames.extend([
                        MessageStarted(turn=turn).model_dump_json() + "\n",
                        MessageCompleted(
                            turn=turn,
                            content=f"retained-turn-{index:04d}",
                            finish_reason="stop",
                        ).model_dump_json() + "\n",
                    ])
            elif mode == "terminal-safety":
                event_count = 1
                hostile = (
                    "v\x1b]8;;x\x07l\x1b]8;;\x07\x1b[H\x1b[5n\x1b[c"
                    "\x1bP$qm\x1b\\\u2066PROMPT-SAFE-TAIL"
                )
                frames.extend([
                    ToolCallRequested(
                        call_id="hostile-tool",
                        name="read",
                        arguments={"path": "unsafe.txt"},
                    ).model_dump_json() + "\n",
                    ToolResultReady(
                        call_id="hostile-tool",
                        name="read",
                        output=hostile,
                        is_error=False,
                    ).model_dump_json() + "\n",
                    MessageCompleted(
                        turn=1,
                        content=hostile,
                        finish_reason="stop",
                    ).model_dump_json() + "\n",
                ])
            else:
                event_count = 192
                prefix = "BURST"
                for index in range(event_count):
                    marker = f"{prefix}-{index:04d}:"
                    delta = marker + ("x" * (1024 - len(marker)))
                    frames.append(MessageDelta(turn=1, delta=delta).model_dump_json() + "\n")
                frames.append(MessageCompleted(
                    turn=1,
                    content="BURST-FIRST BURST-LAST",
                    finish_reason="stop",
                ).model_dump_json() + "\n")
            if mode == "terminal-safety":
                for frame in frames:
                    for offset in range(0, len(frame), 7):
                        sys.stdout.write(frame[offset:offset + 7])
                        sys.stdout.flush()
                frames.clear()
            frames.extend([
                AgentCompleted(
                    session_id="pressure-session",
                    turns=event_count if mode == "long-session" else 1,
                    outcome="completed",
                ).model_dump_json() + "\n",
                RpcCommandFinished(
                    command_id=command_id,
                    command_type="prompt",
                    ok=True,
                ).model_dump_json() + "\n",
            ])
            sys.stdout.write("".join(frames))
            sys.stdout.flush()
            burst_done_path.touch()
        else:
            emit(MessageDelta(turn=1, delta="PARTIAL-BEFORE-FAULT"))
            while not release_path.exists():
                time.sleep(0.01)
            if mode == "eof":
                raise SystemExit(23)
            sys.stdout.buffer.write(b'{"type": definitely-not-json}\n')
            sys.stdout.buffer.flush()
            # The frontend must terminate a backend that remains alive after a
            # fatal protocol error.
            while True:
                time.sleep(1)
    elif command_type == "cancel" and mode == "signal-burst":
        assert command["target_id"] == prompt_id
        release_path.touch()
        emit(RpcCommandFinished(
            command_id=command_id,
            command_type=command_type,
            ok=True,
        ))
    elif command_type == "shutdown":
        emit(RpcCommandFinished(
            command_id=command_id,
            command_type="shutdown",
            ok=True,
        ))
        if mode == "shutdown-malformed":
            sys.stdout.buffer.write(b'{"type": definitely-not-json}\n')
            sys.stdout.buffer.flush()
        break
    else:
        emit(RpcCommandFinished(
            command_id=command_id,
            command_type=command_type,
            ok=True,
        ))
"""
)


def _rust_binary() -> Path:
    value = os.environ.get("RUST_TUI_BINARY_UNDER_TEST")
    if value is None:
        pytest.skip("set RUST_TUI_BINARY_UNDER_TEST to a built wisp-tui binary")
    return Path(value).resolve(strict=True)


@dataclass
class _TuiProcess:
    pid: int
    fd: int
    initial_terminal: list[int | list[bytes]]
    output: bytearray = field(default_factory=bytearray)
    status: int | None = None

    def send(self, value: bytes) -> None:
        os.write(self.fd, value)

    def wait_until(
        self,
        predicate: Callable[[bytes], bool],
        *,
        timeout: float = 20,
        failure: str,
    ) -> bytes:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            readable, _, _ = select.select([self.fd], [], [], 0.05)
            if readable:
                try:
                    self.output.extend(os.read(self.fd, 65536))
                except OSError as exc:
                    if exc.errno != errno.EIO:
                        raise
            if self.status is None:
                waited_pid, waited_status = os.waitpid(self.pid, os.WNOHANG)
                if waited_pid == self.pid:
                    self.status = waited_status
            if predicate(bytes(self.output)):
                return bytes(self.output)
            if self.status is not None:
                break
        pytest.fail(f"{failure}; terminal tail={bytes(self.output[-8000:])!r}")

    def wait_for(self, *markers: bytes, since: int = 0, failure: str) -> bytes:
        return self.wait_until(
            lambda output: all(marker in output[since:] for marker in markers),
            failure=failure,
        )

    def wait_ready(self) -> None:
        self.wait_until(
            lambda output: context_stats_ready(output) and welcome_ready(output),
            failure="Rust TUI did not finish startup",
        )

    def wait_for_exit(self, *, failure: str) -> int:
        self.wait_until(lambda _output: self.status is not None, failure=failure)
        assert self.status is not None
        return os.waitstatus_to_exitcode(self.status)

    def close(self) -> None:
        if self.status is None:
            try:
                os.killpg(os.tcgetpgrp(self.fd), signal.SIGKILL)
            except (OSError, ProcessLookupError):
                pass
            try:
                os.kill(self.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        # A killed TUI can stall mid-exit on macOS until the other end of its
        # terminal closes, so close it before waiting.
        os.close(self.fd)
        if self.status is None:
            deadline = time.monotonic() + 10
            while os.waitpid(self.pid, os.WNOHANG)[0] == 0:
                if time.monotonic() >= deadline:
                    pytest.fail(f"Rust TUI {self.pid} did not exit after SIGKILL")
                time.sleep(0.05)


def _launch(tmp_path: Path, *, mode: str) -> tuple[_TuiProcess, Path, Path, Path]:
    binary = _rust_binary()
    backend = tmp_path / "pressure_backend.py"
    backend.write_text(_PRESSURE_BACKEND, encoding="utf-8")
    backend_pid = tmp_path / "backend.pid"
    release = tmp_path / "release-fault"
    burst_done = tmp_path / "burst-done"

    child_pid, terminal_fd = pty.fork()
    if child_pid == 0:
        os.chdir(tmp_path)
        environment = {**os.environ, "WISP_TUI_MOUSE": "0"}
        os.execve(
            str(binary),
            [
                str(binary),
                "--expected-backend-version",
                __version__,
                "--",
                sys.executable,
                str(backend),
                mode,
                str(backend_pid),
                str(release),
                str(burst_done),
            ],
            environment,
        )

    fcntl.ioctl(terminal_fd, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 100, 0, 0))
    return (
        _TuiProcess(
            pid=child_pid,
            fd=terminal_fd,
            initial_terminal=termios.tcgetattr(terminal_fd),
        ),
        backend_pid,
        release,
        burst_done,
    )


def _backend_process_has_exited(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return True
    return False


@pytest.mark.process
def test_finite_burst_beyond_event_queue_capacity_drains_in_order(tmp_path: Path) -> None:
    tui, backend_pid_path, _release, burst_done = _launch(tmp_path, mode="burst")
    try:
        tui.wait_ready()
        assert backend_pid_path.exists()
        offset = len(tui.output)
        tui.send(b"pressure burst\r")
        tui.wait_until(
            # Ctrl+C below quits only when idle; while the run is working it cancels.
            # An incremental frame rewrites only the cells that change, so the final
            # reply is read off the replayed screen rather than the byte stream.
            lambda output: (
                run_settled(output, offset) and screen_shows(output, "BURST-FIRST BURST-LAST")
            ),
            failure="bounded burst did not reach its final event",
        )
        assert b"frontend cannot keep up" not in tui.output
        assert burst_done.exists()
        tui.send(b"\x03")
        assert tui.wait_for_exit(failure="Rust TUI did not exit after the burst") == 0
        assert termios.tcgetattr(tui.fd) == tui.initial_terminal
    finally:
        tui.close()

    backend_pid = int(backend_pid_path.read_text(encoding="utf-8"))
    assert _backend_process_has_exited(backend_pid)


@pytest.mark.process
def test_long_session_retains_live_transcript_and_remains_responsive(tmp_path: Path) -> None:
    tui, backend_pid_path, release, burst_done = _launch(tmp_path, mode="long-session")
    try:
        tui.wait_ready()
        assert backend_pid_path.exists()
        tui.send(b"long session\r")
        tui.wait_until(
            lambda _output: burst_done.exists() and release.exists(),
            timeout=30,
            failure="long session did not drain through post-prompt synchronization",
        )
        tui.send(b"\x03")
        assert tui.wait_for_exit(failure="Rust TUI did not exit after the long session") == 0
        assert termios.tcgetattr(tui.fd) == tui.initial_terminal
    finally:
        tui.close()

    backend_pid = int(backend_pid_path.read_text(encoding="utf-8"))
    assert _backend_process_has_exited(backend_pid)


@pytest.mark.process
def test_hostile_live_payloads_cannot_inject_terminal_controls(tmp_path: Path) -> None:
    tui, backend_pid_path, release, burst_done = _launch(tmp_path, mode="terminal-safety")
    try:
        tui.wait_ready()
        assert backend_pid_path.exists()

        # Enter acts on what was painted, like the other slash-command tests: wait
        # for a complete frame showing the command before submitting it. A footer
        # repaint can land between typed characters, so read the replayed composer
        # row; the welcome screen also shows "/connect", but not after the prompt mark.
        tui.send(b"/connect")
        tui.wait_until(
            lambda output: screen_shows(output, "› /connect"),
            failure="typed /connect did not render",
        )
        tui.send(b"\r")
        tui.wait_for(
            b"CONNECTION-SAFE-TAIL",
            failure="hostile connection metadata did not render through its trailing sentinel",
        )
        title_offset = len(tui.output)
        tui.send(b"\r")
        tui.wait_for(
            b"API key:",
            b"CONNECTION-SAFE-TAIL",
            since=title_offset,
            failure="hostile API-key title did not render through its trailing sentinel",
        )
        connection_output = bytes(tui.output[title_offset:])
        for injected in (
            b"\x1b]0;T\x07",
            b"\x1b]52;c;QQ==\x07",
            b"\x1b[H",
            b"\x1b[5n",
            b"\x1b[c",
            b"\x1bP$qm\x1b\\",
        ):
            assert injected not in connection_output
        tui.output.clear()
        tui.send(b"\x03")
        tui.wait_for(
            b"Connection panel closed.",
            failure="connection panel did not return to the composer",
        )

        tui.send(b"terminal safety\r")
        tui.wait_until(
            lambda _output: burst_done.exists() and release.exists(),
            failure="hostile prompt payloads did not drain through synchronization",
        )
        tui.wait_for(
            b"PROMPT-SAFE-TAIL",
            failure="hostile prompt payload did not render through its trailing sentinel",
        )

        prompt_output = bytes(tui.output)
        for injected in (
            b"\x1b]8;;x\x07",
            b"\x1b[H",
            b"\x1b[5n",
            b"\x1b[c",
            b"\x1bP$qm\x1b\\",
        ):
            assert injected not in prompt_output

        tui.send(b"\x03")
        assert tui.wait_for_exit(failure="Rust TUI did not exit after hostile payloads") == 0
        assert termios.tcgetattr(tui.fd) == tui.initial_terminal
    finally:
        tui.close()

    backend_pid = int(backend_pid_path.read_text(encoding="utf-8"))
    assert _backend_process_has_exited(backend_pid)


@pytest.mark.process
def test_external_sigint_interrupts_a_sustained_finite_burst(tmp_path: Path) -> None:
    tui, backend_pid_path, cancel_received, burst_done = _launch(tmp_path, mode="signal-burst")
    try:
        tui.wait_ready()
        assert backend_pid_path.exists()
        offset = len(tui.output)
        tui.send(b"interrupt pressure\r")
        # Each 1 KiB delta wraps over about ten rows, so the transcript's tail can
        # show only a delta's padding without its marker.
        tui.wait_until(
            lambda output: any(
                marker in output[offset:] for marker in (b"SIGNAL-BURST-", b"x" * 64)
            ),
            failure="sustained burst did not begin rendering",
        )
        assert not burst_done.exists(), "backend finished before SIGINT exercised pressure"
        signal_offset = len(tui.output)
        os.kill(tui.pid, signal.SIGINT)
        tui.wait_until(
            # A fast renderer can skip the transient notice; a slow renderer
            # backpressures the fixture's burst before it can read the cancel.
            lambda output: (
                screen_shows(output, "Cancelling current prompt") or cancel_received.exists()
            ),
            timeout=5,
            failure="external SIGINT was starved by the burst",
        )
        tui.wait_until(
            lambda output: (
                burst_done.exists()
                and cancel_received.exists()
                and run_settled(output, signal_offset)
                and screen_shows(output, "BURST-LAST")
            ),
            failure="finite burst did not settle after cancellation",
        )
        os.kill(tui.pid, signal.SIGINT)
        assert tui.wait_for_exit(failure="Rust TUI did not exit after the second SIGINT") == 0
        assert termios.tcgetattr(tui.fd) == tui.initial_terminal
    finally:
        tui.close()

    backend_pid = int(backend_pid_path.read_text(encoding="utf-8"))
    assert _backend_process_has_exited(backend_pid)


@pytest.mark.process
@pytest.mark.parametrize("fault", ["eof", "malformed"])
def test_transport_fault_restores_terminal_and_cleans_up_backend(
    tmp_path: Path,
    fault: str,
) -> None:
    tui, backend_pid_path, release, _burst_done = _launch(tmp_path, mode=fault)
    try:
        tui.wait_ready()
        assert backend_pid_path.exists()
        offset = len(tui.output)
        tui.send(b"trigger fault\r")
        tui.wait_for(
            b"PARTIAL-BEFORE-FAULT",
            since=offset,
            failure="partial response did not render before the fault",
        )
        release.touch()
        assert tui.wait_for_exit(failure=f"Rust TUI did not exit after {fault}") != 0
        assert termios.tcgetattr(tui.fd) == tui.initial_terminal
    finally:
        tui.close()

    output = bytes(tui.output)
    assert b"PARTIAL-BEFORE-FAULT" in output
    if fault == "eof":
        assert b"backend stream ended unexpectedly" in output
        assert b"partial assistant response" in output
        assert b"backend exited unsuccessfully" in output
    else:
        assert b"invalid UTF-8 JSON RPC object" in output
        assert b"abandoned queued events=" in output

    backend_pid = int(backend_pid_path.read_text(encoding="utf-8"))
    assert _backend_process_has_exited(backend_pid)


@pytest.mark.process
def test_shutdown_success_cannot_hide_a_trailing_protocol_error(tmp_path: Path) -> None:
    tui, backend_pid_path, _release, _burst_done = _launch(tmp_path, mode="shutdown-malformed")
    try:
        tui.wait_ready()
        tui.send(b"\x03")
        assert tui.wait_for_exit(failure="Rust TUI did not settle shutdown") != 0
        assert b"invalid UTF-8 JSON RPC object" in tui.output
        assert termios.tcgetattr(tui.fd) == tui.initial_terminal
    finally:
        tui.close()

    backend_pid = int(backend_pid_path.read_text(encoding="utf-8"))
    assert _backend_process_has_exited(backend_pid)
