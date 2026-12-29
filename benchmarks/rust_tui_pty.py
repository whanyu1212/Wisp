"""Shared PTY process, screen and measurement helpers for the Rust TUI benchmarks."""

from __future__ import annotations

import argparse
import errno
import math
import os
import re
import select
import signal
import statistics
import sys
import threading
import time
import unicodedata
from collections.abc import Iterator, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING

from scripts.smoke_installed_rust_tui import _seed_history

if TYPE_CHECKING:
    import psutil

START_TOKEN = "WISP_E2E_START_7F3A"
HISTORY_READY = "RC2 saved history ready"
_SAMPLE_INTERVAL_SECONDS = 0.02
OUTPUT_TAIL_LIMIT = 65_536
_REPOSITORY_ROOT = Path(__file__).resolve().parents[1]
_SOURCE_ROOT = _REPOSITORY_ROOT / "src"

_CSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
_OSC = re.compile(rb"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)")
_DCS = re.compile(rb"\x1bP.*?\x1b\\", re.DOTALL)
# The TUI wraps every frame in a synchronized update; output up to the last end
# marker holds only complete frames, so no escape or character is cut in half.
FRAME_END = b"\x1b[?2026l"
_CSI_COMMAND = re.compile(rb"\x1b\[([0-?]*)[ -/]*([@-~])")
_OTHER_ESCAPE = re.compile(rb"\x1b[ -/]*[0-~]")
_READY_MARKERS = (
    "AskWispanything",
    "Browsecommands",
    "Typeapromptor/forcommands.",
)
_CONTEXT_READING = re.compile(r"\bctx (?:[▰▱]+ )?~?\d")
_WIDE_ACTIVITY = re.compile(
    r"(?:^| {2,})[◖\ue0b6]"
    r"(• idle|[●✗] (?:working|configuring|compacting|error|(?:approval|trust) needed))[◗\ue0b4]"
)
_COMPACT_IDLE = re.compile(
    r"^\s*(?:[◖\ue0b6]• idle[◗\ue0b4]|idle (?:.*\bctx ~?(?:\d|[?…])|"
    r"(?:Ask|Auto \((?:commands|edits)(?:, session)?\)|YOLO(?: \(session\)|/session)?|"
    r"(?:auto )?(?:cmds|edits)(?:/session)?)(?: |$)))"
)
_WIDE_CONTEXT_PREFIXES = ("◖ctx ", "\ue0b6ctx ")
_FAKE_MODEL = re.compile(r"^\s*fake(?= \(| · | ?[▶❯›\ue0b0]| {2,})")
_PLAIN_FAKE_MODEL = re.compile(r"^fake(?: |$)")
_MODEL_CAPSULE = re.compile(r"^\s*[◖\ue0b6]fake(?: · [^◗\ue0b4]+)?[◗\ue0b4]")
_IDLE_HINTS = re.compile(
    r"[◖\ue0b6](?:! )?ctx ~?(?:[\d.]+[kKmM%]?|[?…])[◗\ue0b4]\s+"
    r"(?:≥?<?\$[\d.]+\s+)?(?:↑↓ menu │ )?Ctrl\+G help\b"
)
_PERMISSION_SCOPE = (
    r"(?:Ask|Auto \((?:commands|edits)(?:, session)?\)|YOLO(?: \(session\)|/session)?|"
    r"(?:auto )?(?:cmds|edits)(?:/session)?)"
)
_QUIET_SCOPE = re.compile(rf"(?<!⑂)(?:^| )(?:{_PERMISSION_SCOPE}(?: plan)?|plan)$")
_PLAIN_CONTEXT = re.compile(r"(?<!\S)(?:! )?ctx ~?(?:\d+(?:\.\d+)?[kKmM%]?|[?…])(?= |$)")
_DOCKED_CONTEXT = re.compile(
    r"(?:^|[\s│])(?:"
    r"[] Context +~?\d+(?:\.\d+)?[KMG%]?(?=\s|$)|"
    r"~?\d+(?:\.\d+)?[KMG]?(?: · \d+%)? context\b.*/context(?=[\s│]|$))"
)
_FOOTER_ATTENTION = re.compile(
    r"(?:^| )(approval|trust|stopping|configuring|working|compacting|✗ error)(?: |$)"
)
_ACTIVE_HINT = re.compile(r"(?<!⑂)(?:^| )(Esc(?: interrupt)?|[ny] (?:allow|deny|trust))(?: |$)")
_WORKSPACE_START = re.compile(r"(?:^| )(?:[⑂\uf418\uf07b] |[/~])")
_FOOTER_GAP = re.compile(r" {2,}")


def parse_history(value: str) -> tuple[int, ...]:
    """Parse the comma-separated history sizes accepted by the PTY benchmarks."""

    try:
        return tuple(int(part.strip()) for part in value.split(","))
    except ValueError as exc:
        raise argparse.ArgumentTypeError(
            "history messages must be comma-separated integers"
        ) from exc


def seed_history(session_dir: Path, count: int) -> int:
    """Seed a saved session when requested and return its size in bytes."""

    return _seed_history(session_dir, count) if count else 0


def build_child_environment(
    rust_binary: Path | None,
    *,
    home: Path,
) -> dict[str, str]:
    """Configure a disposable home and the fake provider for the source CLI."""

    if rust_binary is None:
        raise ValueError("Rust binary disappeared after configuration validation")
    return {
        **os.environ,
        "WISP_RUST_TUI_BINARY": str(rust_binary),
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(home / ".config"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_DATA_HOME": str(home / ".local" / "share"),
        "PYTHONPATH": os.pathsep.join(
            value for value in (str(_SOURCE_ROOT), os.environ.get("PYTHONPATH", "")) if value
        ),
        "TERM": "xterm-256color",
        "WISP_PROVIDER": "fake",
        "WISP_MODEL": "",
        "WISP_TRUST": "1",
        "WISP_TUI_MOUSE": "0",
    }


@dataclass(frozen=True)
class WaitResult:
    """Launcher exit status and available wait4 resource counters."""

    status: int
    user_cpu_ms: float | None
    system_cpu_ms: float | None
    max_rss_bytes: int | None


def read_available(terminal_fd: int) -> bytes:
    """Read one immediately available PTY chunk, treating a closed slave as EOF."""

    readable, _, _ = select.select([terminal_fd], [], [], 0)
    if not readable:
        return b""
    try:
        return os.read(terminal_fd, 1 << 20)
    except OSError as exc:
        if exc.errno == errno.EIO:
            return b""
        raise


def drain_available(terminal_fd: int, *, timeout_seconds: float = 0.1) -> bytes:
    """Collect buffered terminal output after exit, bounding a lingering writer."""

    deadline = time.monotonic() + timeout_seconds
    chunks = []
    while chunk := read_available(terminal_fd):
        chunks.append(chunk)
        if time.monotonic() >= deadline:
            raise RuntimeError("PTY output did not quiesce after the CLI process exited")
    return b"".join(chunks)


def wait_for_child(child_pid: int, *, block: bool) -> WaitResult | None:
    """Reap the launcher and collect its resource usage where supported."""

    flags = 0 if block else os.WNOHANG
    if hasattr(os, "wait4"):
        waited_pid, status, usage = os.wait4(child_pid, flags)
        if waited_pid == 0:
            return None
        return WaitResult(
            status=status,
            user_cpu_ms=usage.ru_utime * 1_000,
            system_cpu_ms=usage.ru_stime * 1_000,
            max_rss_bytes=_rss_bytes(usage.ru_maxrss),
        )
    waited_pid, status = os.waitpid(child_pid, flags)
    if waited_pid == 0:
        return None
    return WaitResult(status=status, user_cpu_ms=None, system_cpu_ms=None, max_rss_bytes=None)


def _rss_bytes(max_rss: int | float) -> int:
    value = int(max_rss)
    return value if sys.platform == "darwin" else value * 1024


def kill_process_group(child_pid: int, terminal_fd: int) -> None:
    """Stop the terminal foreground group and launcher without signaling our own group."""

    try:
        foreground = os.tcgetpgrp(terminal_fd)
        if foreground > 0 and foreground != os.getpgrp():
            os.killpg(foreground, signal.SIGKILL)
    except (OSError, ProcessLookupError):
        pass
    try:
        os.killpg(child_pid, signal.SIGKILL)
    except (OSError, ProcessLookupError):
        try:
            os.kill(child_pid, signal.SIGKILL)
        except ProcessLookupError:
            pass


class TreeObserver:
    """Sample all currently reachable CLI descendants with psutil."""

    def __init__(self, root: psutil.Process) -> None:
        self._root = root
        self._cpu_by_process: dict[tuple[int, float], float] = {}
        self.rss_peak_bytes = 0
        self.observations = 0
        self.error: BaseException | None = None
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._run, daemon=True)

    def start(self) -> None:
        """Begin process sampling independently of PTY latency observations."""

        self._thread.start()

    def stop(self) -> None:
        """Stop and join the resource-sampling thread."""

        self._stop.set()
        if self._thread.ident is not None:
            self._thread.join()

    def _run(self) -> None:
        while not self._stop.is_set():
            try:
                self._sample()
            except BaseException as exc:
                self.error = exc
                return
            self._stop.wait(_SAMPLE_INTERVAL_SECONDS)

    def _sample(self) -> None:
        # Only benchmarks that observe the process tree load psutil before timing.
        import psutil

        try:
            processes = (self._root, *self._root.children(recursive=True))
        except (psutil.NoSuchProcess, psutil.AccessDenied):
            return
        rss = 0
        for process in processes:
            try:
                with process.oneshot():
                    cpu = process.cpu_times()
                    rss += process.memory_info().rss
                    identity = (process.pid, process.create_time())
                cpu_ms = (cpu.user + cpu.system) * 1_000
                self._cpu_by_process[identity] = max(
                    cpu_ms, self._cpu_by_process.get(identity, 0.0)
                )
            except (psutil.NoSuchProcess, psutil.AccessDenied, psutil.ZombieProcess):
                continue
        self.rss_peak_bytes = max(self.rss_peak_bytes, rss)
        self.observations += 1

    @property
    def cpu_ms(self) -> float:
        """Return the sum of the highest observed CPU counter per process."""

        return sum(self._cpu_by_process.values())


def plain_text(output: bytes | bytearray) -> str:
    """Strip terminal escapes and nonprinting characters from a PTY byte stream."""

    data = _DCS.sub(b"", bytes(output))
    data = _OSC.sub(b"", data)
    data = _CSI.sub(b"", data)
    return "".join(
        character for character in data.decode("utf-8", "ignore") if character.isprintable()
    )


class PaintedScreen:
    """Screen cells replayed from the complete frames the TUI has written.

    Incremental frames repaint only changed cells, so a word revealed across two
    frames reaches the PTY with other cells (spinner, borders, status) painted
    between its halves. Placing text at its cursor position joins the halves, which
    matching the printable byte stream cannot do. Only the sequences the TUI paints
    with are interpreted: cursor position, clearing the screen or the rest of a
    line, and text.
    """

    def __init__(self) -> None:
        self._cells: dict[tuple[int, int], str] = {}
        self._row = 1
        self._column = 1
        self._unframed = bytearray()
        self._rows: list[str] | None = []

    def feed(self, chunk: bytes) -> None:
        """Replay each frame that ``chunk`` completes and keep a partial frame for later.

        Args:
            chunk: PTY output in the order it was read.
        """

        for _frame in self.replay(chunk):
            pass

    def replay(self, chunk: bytes) -> Iterator[None]:
        """Replay each frame that ``chunk`` completes, pausing after each one.

        One read can hold several frames, and a later frame may scroll away what an
        earlier one showed, so a caller can inspect ``rows()`` at every pause.

        Args:
            chunk: PTY output in the order it was read.

        Yields:
            None: After each complete frame is applied.
        """

        self._unframed.extend(chunk)
        while (end := self._unframed.find(FRAME_END)) >= 0:
            end += len(FRAME_END)
            frame = _OSC.sub(b"", _DCS.sub(b"", bytes(self._unframed[:end])))
            del self._unframed[:end]
            self._apply_frame(frame)
            yield

    def _apply_frame(self, frames: bytes) -> None:
        self._rows = None
        position = 0
        while position < len(frames):
            command = _CSI_COMMAND.match(frames, position)
            if command is not None:
                self._apply(command.group(1), command.group(2))
                position = command.end()
                continue
            escape = _OTHER_ESCAPE.match(frames, position)
            if escape is not None:
                position = escape.end()
                continue
            text_end = frames.find(b"\x1b", position)
            text_end = len(frames) if text_end < 0 else text_end
            self._paint(frames[position:text_end].decode("utf-8", "replace"))
            position = text_end

    def shows(self, text: str) -> bool:
        """Return whether one screen row contains ``text``."""

        return any(text in row for row in self.rows())

    def rows(self) -> list[str]:
        """Return the replayed screen rows from the top."""

        if self._rows is None:
            self._rows = self._render_rows()
        return self._rows

    def _apply(self, params: bytes, final: bytes) -> None:
        if final == b"H":
            values = [int(value or 1) for value in params.split(b";")] if params else [1]
            self._row, self._column = values[0], values[1] if len(values) > 1 else 1
        elif final == b"J" and params == b"2":
            self._cells.clear()
        elif final == b"K" and params in (b"", b"0"):
            erased = [
                cell for cell in self._cells if cell[0] == self._row and cell[1] >= self._column
            ]
            for cell in erased:
                del self._cells[cell]

    def _paint(self, text: str) -> None:
        for character in text:
            # Terminal fonts can paint private-use glyphs such as Powerline caps.
            if not character.isprintable() and unicodedata.category(character) != "Co":
                continue
            self._cells[(self._row, self._column)] = character
            self._column += 2 if unicodedata.east_asian_width(character) in "WF" else 1

    def _render_rows(self) -> list[str]:
        columns_by_row: dict[int, dict[int, str]] = {}
        for (row, column), character in self._cells.items():
            columns_by_row.setdefault(row, {})[column] = character
        return [
            "".join(columns.get(column, " ") for column in range(1, max(columns) + 1))
            for _row, columns in sorted(columns_by_row.items())
        ]


def _docked_context_ready(rows: Sequence[str]) -> bool:
    """Return whether the side panel shows a numeric context reading."""
    return any(_DOCKED_CONTEXT.search(row) is not None for row in rows)


def quiet_footer(rows: Sequence[str]) -> tuple[str, str] | None:
    """Find the plain footer's identity and telemetry groups on the last screen row."""
    if not rows:
        return None
    row = rows[-1].strip()
    if row.startswith(("│", "› ", "✦ ", "◖", "\ue0b6")) or _COMPACT_IDLE.match(row):
        return None
    context = _PLAIN_CONTEXT.search(row)
    if context is not None:
        left = row[: context.start()].rstrip()
        right = _FOOTER_GAP.split(row[context.start() :], maxsplit=1)[0]
        if _PLAIN_FAKE_MODEL.match(left) or _QUIET_SCOPE.search(right):
            return left, right
        # Backends without a model or permission snapshot can leave only
        # context on this row. Confirm the idle prompt above the padding.
        if not left and any(row.lstrip().startswith("› Ask Wisp anything…") for row in rows[-3:-1]):
            return left, right
        if left and context.start() - len(left) >= 2:
            return left, right
    # A known, docked context reading can replace the entire ctx module. A
    # subsequent column group belongs to the side panel, beyond the scope.
    if _docked_context_ready(rows):
        left, *groups = _FOOTER_GAP.split(row)
        if groups and (_QUIET_SCOPE.search(groups[0]) or _ACTIVE_HINT.match(groups[0])):
            return left, groups[0]
        # A packed footer can leave just one cell between identity and telemetry.
        packed = _ACTIVE_HINT.search(left) or _QUIET_SCOPE.search(left)
        if packed:
            return left[: packed.start()], left[packed.start() :].lstrip()
        if _PLAIN_FAKE_MODEL.match(left):
            return left, ""
    return None


def footer_context_ready(rows: Sequence[str]) -> bool:
    """Return whether the footer or docked panel has a numeric context reading."""
    if not rows:
        return False
    footer = rows[-1]
    quiet = quiet_footer(rows)
    if quiet is not None:
        _, footer = quiet
        if _PLAIN_CONTEXT.match(footer) is None:
            return _docked_context_ready(rows)
    if "ctx " in footer:
        return _CONTEXT_READING.search(footer) is not None
    return _docked_context_ready(rows)


def welcome_ready(rows: Sequence[str]) -> bool:
    """Check for the connected welcome screen with resolved context and an idle footer."""

    if not footer_idle(rows) or not footer_context_ready(rows):
        return False
    quiet = quiet_footer(rows)
    if quiet is not None and _PLAIN_FAKE_MODEL.match(quiet[0]) is None:
        return False
    # Wide footers always show the fake model once connected. Compact layouts may
    # omit it, so they rely on the connected welcome screen and resolved context.
    if (
        len(rows) >= 2
        and rows[-1].lstrip().startswith(_WIDE_CONTEXT_PREFIXES)
        and _FAKE_MODEL.match(rows[-2]) is None
    ):
        return False
    if _IDLE_HINTS.search(rows[-1]) and not _MODEL_CAPSULE.match(rows[-1]):
        return False
    if any("Connect a provider" in row or "/connect to add a provider" in row for row in rows):
        return False
    return any(marker in "".join(row.split()) for row in rows[:-1] for marker in _READY_MARKERS)


def footer_idle(rows: Sequence[str]) -> bool:
    """Recognize a settled composer, including pre-adaptive benchmark baselines."""

    if not rows:
        return False
    if len(rows) >= 2 and rows[-1].lstrip().startswith(_WIDE_CONTEXT_PREFIXES):
        badge = _WIDE_ACTIVITY.search(rows[-2])
        if badge is not None:
            return badge.group(1) == "• idle"
    # Active runs offer interrupt, and decisions offer choices. A cancellation
    # can show help again before the command actually finishes.
    idle = _IDLE_HINTS.search(rows[-1])
    if idle:
        # Status comes before the workspace. A branch can itself be called "stopping".
        prefix = re.split(r"[⑂\uf418\uf07b] ", rows[-1][: idle.start()], maxsplit=1)[0]
        return not re.search(r"(?:^|\s)(stopping|configuring|✗ error)(?:\s|$)", prefix)
    if _COMPACT_IDLE.match(rows[-1]) is not None:
        return True
    quiet = quiet_footer(rows)
    if quiet is None:
        return False
    identity, telemetry = quiet
    if len(rows) >= 2 and rows[-2].lstrip().startswith("› Steer Wisp…"):
        return False
    workspace = _WORKSPACE_START.search(identity)
    status = identity[: workspace.start()] if workspace else identity
    return _FOOTER_ATTENTION.search(status) is None and _ACTIVE_HINT.search(telemetry) is None


def history_ready(output: str, history_marker_seen: bool) -> bool:
    """Check for the composer and context reading after the saved history marker."""

    if not history_marker_seen:
        return False
    compact = "".join(output.split())
    return (
        "AskWispanything" in compact and "~" in output and ("ctx" in output or "context" in output)
    )


def diagnostic_tail(output: bytearray) -> str:
    """Return a bounded printable tail for benchmark failures."""

    return plain_text(output[-4096:])[-1000:]


def elapsed_ms(start_ns: int, end_ns: int) -> float:
    """Convert a pair of monotonic nanosecond readings to elapsed milliseconds."""

    return (end_ns - start_ns) / 1_000_000


@dataclass(frozen=True)
class Distribution:
    """Median, 95th percentile, and maximum for one numeric measurement."""

    median: float
    p95: float
    max: float


def distribution(values: Sequence[float]) -> Distribution:
    """Summarize a nonempty sample using linear interpolation for the 95th percentile."""

    ordered = sorted(values)
    if not ordered:
        raise ValueError("a distribution requires at least one value")
    position = (len(ordered) - 1) * 0.95
    lower = math.floor(position)
    upper = math.ceil(position)
    p95 = ordered[lower]
    if upper != lower:
        p95 += (ordered[upper] - ordered[lower]) * (position - lower)
    return Distribution(median=float(statistics.median(ordered)), p95=p95, max=ordered[-1])


def optional_distribution(values: Sequence[float | None]) -> Distribution | None:
    """Summarize available measurements, returning None if all were missing."""

    present = tuple(value for value in values if value is not None)
    return distribution(present) if present else None
