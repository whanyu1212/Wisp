"""Launch and supervise Wisp's Rust terminal frontend."""

from __future__ import annotations

import json
import os
import signal
import subprocess
import sys
import time
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path
from types import FrameType
from typing import TYPE_CHECKING

try:
    import termios
except ImportError:
    termios = None  # type: ignore[assignment]

from wisp import __version__
from wisp.cli.startup_pipe import PreviewWorkspace

from .launch import TuiOptions, _preflight_tui_options, _rpc_command, _rpc_env
from .preview import WORKER_LIFETIME_SECONDS, prewarm_preview, request_preview, stop_worker
from .rust_binary import installed_rust_tui_binary

if TYPE_CHECKING:
    from wisp.config.settings import resolve_settings as resolve_settings


def __getattr__(name: str) -> object:
    if name == "resolve_settings":
        from wisp.config.settings import resolve_settings

        globals()[name] = resolve_settings
        return resolve_settings
    raise AttributeError(f"module {__name__!r} has no attribute {name!r}")


_BINARY_ENV = "WISP_RUST_TUI_BINARY"
_BINDINGS_ENV = "WISP_RUST_TUI_BINDINGS_JSON"
_GRACE_SECONDS = 1.0
_TERM_SECONDS = 1.0
_KILL_SECONDS = 1.0
_POLL_SECONDS = 0.01
_ANSI_BASELINE = (
    "\x1b[?2026l\x1b[?1049l\x1b[?2004l\x1b[?1000l\x1b[?1002l"
    "\x1b[?1003l\x1b[?1006l\x1b[?1004l\x1b[0m\x1b[?25h"
)


class RustTuiLaunchError(RuntimeError):
    """The explicitly selected Rust frontend could not be launched safely."""


@dataclass(frozen=True)
class _TerminalSnapshot:
    fd: int
    foreground_pgrp: int
    attributes: list[int | list[bytes]]


@dataclass
class _SupervisorSignals:
    signum: int | None = None


def resolve_rust_tui_binary() -> Path:
    """Resolve only a trusted package path or an absolute development override."""

    if sys.platform != "darwin" and not sys.platform.startswith("linux"):
        raise RustTuiLaunchError(
            "the Rust TUI is currently supported only on macOS and Linux; "
            "print, JSON, and RPC modes remain available on this platform"
        )

    override = os.environ.get(_BINARY_ENV)
    if override is not None:
        path = Path(override).expanduser()
        if not path.is_absolute():
            raise RustTuiLaunchError(f"{_BINARY_ENV} must be an absolute executable path")
        source = _BINARY_ENV
    else:
        installed_binary = installed_rust_tui_binary()
        if installed_binary is None:
            raise RustTuiLaunchError(
                "this installation has no Rust TUI binary. Native wheels support macOS arm64 "
                "and Linux glibc x86-64. For a source checkout, run "
                "`cargo build -p wisp-tui` and set WISP_RUST_TUI_BINARY to the absolute path "
                "of target/debug/wisp-tui. Print, JSON, and RPC modes remain available."
            )
        path = installed_binary
        source = "the active Python environment"

    try:
        resolved = path.resolve(strict=True)
    except OSError as exc:
        raise RustTuiLaunchError(
            f"Rust TUI binary was not found via {source}; "
            f"set {_BINARY_ENV} to an existing absolute development binary path"
        ) from exc
    if not resolved.is_file() or not os.access(resolved, os.X_OK):
        raise RustTuiLaunchError(f"Rust TUI binary is not executable: {resolved}")
    return resolved


def rust_tui_command(
    binary: Path, options: TuiOptions, *, preview_fd: int | None = None
) -> tuple[str, ...]:
    """Build the Rust argv while leaving the backend argv opaque after ``--``."""

    return (
        str(binary),
        "--expected-backend-version",
        __version__,
        *(("--backend-pass-fd", str(preview_fd)) if preview_fd is not None else ()),
        "--",
        *_rpc_command(options, preview_fd=preview_fd),
    )


def run_rust_tui(options: TuiOptions) -> int:
    """Preflight, launch, and supervise the Rust frontend and Python backend."""
    import anyio

    binary = resolve_rust_tui_binary()
    with prewarm_preview(options) as worker:
        workspace = options.preview_workspace
        if worker is None or workspace != PreviewWorkspace.current():
            workspace = None
        path = anyio.run(_preflight_tui_options, options)
        preview_fd = (
            request_preview(worker, path, workspace.cwd)
            if worker is not None
            and path is not None
            and workspace is not None
            and workspace == PreviewWorkspace.current()
            else None
        )
        return _supervise_tui(binary, options, worker, preview_fd)


def _supervise_tui(
    binary: Path,
    options: TuiOptions,
    worker: subprocess.Popen[bytes] | None,
    preview_fd: int | None,
) -> int:
    if TYPE_CHECKING:
        settings_resolver = resolve_settings
    else:
        settings_resolver = sys.modules[__name__].resolve_settings
    settings = settings_resolver(trust_project=False)
    terminal = _snapshot_terminal()
    process: subprocess.Popen[bytes] | None = None
    cleanup_error: RustTuiLaunchError | None = None
    status = 1
    graceful_signal: int | None = None
    with _supervisor_signal_handlers() as supervisor_signals:
        try:
            try:
                if supervisor_signals.signum is not None:
                    graceful_signal = supervisor_signals.signum
                    status = 128 + graceful_signal
                else:
                    environment = _rpc_env(options)
                    environment.pop(_BINARY_ENV, None)
                    if settings.tui_images is not None:
                        environment.setdefault("WISP_TUI_IMAGES", settings.tui_images)
                    environment[_BINDINGS_ENV] = json.dumps(
                        settings.tui_keybindings,
                        ensure_ascii=False,
                        separators=(",", ":"),
                        sort_keys=True,
                    )
                    process = subprocess.Popen(
                        rust_tui_command(binary, options, preview_fd=preview_fd),
                        pass_fds=(preview_fd,) if preview_fd is not None else (),
                        env=environment,
                        process_group=0,
                    )
                    if worker is not None:
                        assert worker.stdout is not None
                        worker.stdout.close()
                    if terminal is not None:
                        _set_foreground_pgrp(terminal.fd, process.pid)
                    status = _wait_for_frontend(process, supervisor_signals, worker)
                    if supervisor_signals.signum is not None:
                        graceful_signal = supervisor_signals.signum
                        status = 128 + graceful_signal
            except KeyboardInterrupt:
                status = 128 + signal.SIGINT
                graceful_signal = signal.SIGINT
            except OSError as exc:
                action = "start Rust TUI binary" if process is None else "hand terminal to Rust TUI"
                raise RustTuiLaunchError(f"failed to {action}: {exc}") from exc
        finally:
            try:
                if process is not None:
                    try:
                        _cleanup_foreground_job(terminal, process)
                    finally:
                        _cleanup_process_group(process, graceful_signal=graceful_signal)
            except RustTuiLaunchError as exc:
                cleanup_error = exc
            finally:
                _restore_terminal(terminal)
    if supervisor_signals.signum is not None:
        status = 128 + supervisor_signals.signum
    if cleanup_error is not None:
        raise cleanup_error
    return status


def _snapshot_terminal() -> _TerminalSnapshot | None:
    if termios is None:
        return None
    try:
        fd = sys.stdin.fileno()
        if not os.isatty(fd):
            return None
        return _TerminalSnapshot(
            fd=fd,
            foreground_pgrp=os.tcgetpgrp(fd),
            attributes=termios.tcgetattr(fd),
        )
    except (AttributeError, OSError, termios.error, ValueError):
        return None


def _restore_terminal(snapshot: _TerminalSnapshot | None) -> None:
    if snapshot is None or termios is None:
        return
    try:
        _set_foreground_pgrp(snapshot.fd, snapshot.foreground_pgrp)
    except OSError:
        pass
    try:
        termios.tcsetattr(snapshot.fd, termios.TCSANOW, snapshot.attributes)
    except (OSError, termios.error):
        pass
    try:
        sys.stdout.write(_ANSI_BASELINE)
        sys.stdout.flush()
    except (AttributeError, OSError, ValueError):
        pass


def _set_foreground_pgrp(fd: int, pgrp: int) -> None:
    sigttou = getattr(signal, "SIGTTOU", None)
    if sigttou is None:
        os.tcsetpgrp(fd, pgrp)
        return
    previous = signal.signal(sigttou, signal.SIG_IGN)
    try:
        os.tcsetpgrp(fd, pgrp)
    finally:
        signal.signal(sigttou, previous)


@contextmanager
def _supervisor_signal_handlers() -> Iterator[_SupervisorSignals]:
    watched = tuple(
        signum
        for signum in (signal.SIGINT, getattr(signal, "SIGHUP", None), signal.SIGTERM)
        if signum is not None
    )
    previous: dict[int, signal._HANDLER] = {}
    observed = _SupervisorSignals()

    def interrupt(signum: int, _frame: FrameType | None) -> None:
        observed.signum = signum

    try:
        for signum in watched:
            previous[signum] = signal.signal(signum, interrupt)
        yield observed
    finally:
        for signum, handler in previous.items():
            signal.signal(signum, handler)


def _wait_for_frontend(
    process: subprocess.Popen[bytes],
    observed: _SupervisorSignals,
    worker: subprocess.Popen[bytes] | None,
) -> int:
    deadline = time.monotonic() + WORKER_LIFETIME_SECONDS
    while True:
        status = process.poll()
        if status is not None:
            return status
        if observed.signum is not None:
            return 128 + observed.signum
        if worker is not None:
            if worker.poll() is not None:
                worker = None
            elif time.monotonic() >= deadline:
                stop_worker(worker)
                worker = None
        time.sleep(_POLL_SECONDS)


def _cleanup_process_group(
    process: subprocess.Popen[bytes],
    *,
    graceful_signal: int | None,
) -> None:
    pgid = process.pid
    if pgid == os.getpgrp():
        raise RustTuiLaunchError("refusing to clean up the launcher's own process group")
    if graceful_signal is not None and _process_group_exists(pgid):
        _signal_process_group(pgid, graceful_signal)
    _escalate_until_exit(pgid, process, name="Rust TUI")


def _cleanup_foreground_job(
    terminal: _TerminalSnapshot | None,
    process: subprocess.Popen[bytes],
) -> None:
    """Stop a job the frontend made the terminal's foreground, such as the external editor.

    The frontend runs the editor in its own process group, outside the one
    `_cleanup_process_group` signals, so without this it would outlive the launcher.
    After stopping the job, wait briefly for a live frontend to reclaim foreground,
    which it does only after unlinking the editor's temporary draft file.

    Args:
        terminal (_TerminalSnapshot | None): The terminal state captured at launch.
        process (subprocess.Popen[bytes]): The frontend, whose pid is its process group.

    Raises:
        RustTuiLaunchError: If the job's process group survives SIGKILL.
    """
    if terminal is None:
        return
    try:
        pgid = os.tcgetpgrp(terminal.fd)
    except OSError:
        return
    # Only the frontend's tree can have handed the terminal to another group while the
    # launcher waited, but never signal the launcher's group or the one that ran it.
    if pgid in (os.getpgrp(), terminal.foreground_pgrp, process.pid):
        return
    # A hangup and then a continue is what a shell sends its jobs; the continue lets a
    # stopped job act on the hangup.
    _signal_process_group(pgid, signal.SIGHUP)
    _signal_process_group(pgid, signal.SIGCONT)
    _escalate_until_exit(pgid, None, name="foreground job")
    _wait_for_foreground_reclaim(terminal.fd, pgid, process)


def _wait_for_foreground_reclaim(
    terminal_fd: int,
    stopped_pgid: int,
    process: subprocess.Popen[bytes],
    *,
    timeout: float = _GRACE_SECONDS,
    clock: Callable[[], float] | None = None,
    sleep: Callable[[float], None] | None = None,
) -> None:
    """Wait briefly for a live frontend to reclaim foreground after its editor exits.

    The frontend removes the editor's temporary draft file before calling
    ``tcsetpgrp`` back to itself. Waiting until foreground leaves ``stopped_pgid``
    keeps the launcher's follow-up signal from killing the frontend mid-cleanup.
    """
    active_clock = time.monotonic if clock is None else clock
    active_sleep = time.sleep if sleep is None else sleep
    deadline = active_clock() + timeout
    while process.poll() is None:
        try:
            if os.tcgetpgrp(terminal_fd) != stopped_pgid:
                return
        except OSError:
            return
        remaining = deadline - active_clock()
        if remaining <= 0:
            return
        active_sleep(min(_POLL_SECONDS, remaining))


def _escalate_until_exit(
    pgid: int,
    process: subprocess.Popen[bytes] | None,
    *,
    name: str,
) -> None:
    """Wait for a process group to exit, sending SIGTERM and then SIGKILL as each wait ends.

    Args:
        pgid (int): The process group to stop.
        process (subprocess.Popen[bytes] | None): The group's leader when it is the
            launcher's child, polled so it is reaped.
        name (str): What the group runs, for the error message.

    Raises:
        RustTuiLaunchError: If the group survives SIGKILL.
    """
    if _wait_for_process_group(process, pgid, _GRACE_SECONDS):
        return
    _signal_process_group(pgid, signal.SIGTERM)
    if _wait_for_process_group(process, pgid, _TERM_SECONDS):
        return
    _signal_process_group(pgid, signal.SIGKILL)
    if not _wait_for_process_group(process, pgid, _KILL_SECONDS):
        raise RustTuiLaunchError(f"{name} process group {pgid} did not exit after SIGKILL")


def _wait_for_process_group(
    process: subprocess.Popen[bytes] | None,
    pgid: int,
    timeout: float,
    *,
    clock: Callable[[], float] | None = None,
    sleep: Callable[[float], None] | None = None,
) -> bool:
    active_clock = time.monotonic if clock is None else clock
    active_sleep = time.sleep if sleep is None else sleep
    deadline = active_clock() + timeout
    while True:
        if process is not None:
            process.poll()
        if not _process_group_exists(pgid):
            return True
        remaining = deadline - active_clock()
        if remaining <= 0:
            return False
        active_sleep(min(_POLL_SECONDS, remaining))


def _process_group_exists(pgid: int) -> bool:
    try:
        os.killpg(pgid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def _signal_process_group(pgid: int, signum: int) -> None:
    try:
        os.killpg(pgid, signum)
    except (ProcessLookupError, PermissionError):
        # On macOS (XNU killpg1), signaling a process group whose members exited
        # and are awaiting waitpid returns EPERM (PermissionError) rather than
        # ESRCH. Live groups that keep rejecting signals still fail wait/escalation.
        pass
