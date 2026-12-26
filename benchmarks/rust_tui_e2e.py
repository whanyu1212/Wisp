"""Benchmark the complete Rust TUI path through a real POSIX PTY.

PTY marker visibility is a practical proxy for terminal paint, not a measurement of
photon-level display latency.  ``wait4`` resource observations describe the directly
launched CLI process; in particular, maximum RSS is not whole-process-tree RSS.
"""

from __future__ import annotations

import argparse
import fcntl
import json
import math
import os
import pty
import select
import struct
import sys
import tempfile
import termios
import time
from collections.abc import Sequence
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import cast

from benchmarks.rust_tui_pty import (
    FRAME_END,
    START_TOKEN,
    Distribution,
    PaintedScreen,
    Renderer,
    WaitResult,
    build_child_environment,
    diagnostic_tail,
    distribution,
    drain_available,
    elapsed_ms,
    footer_idle,
    kill_process_group,
    optional_distribution,
    plain_text,
    read_available,
    wait_for_child,
    welcome_ready,
)
from benchmarks.support import environment

FINAL_TOKEN = "WISP_E2E_FINAL_9C2D"
_FAKE_RESPONSE_PREFIX = "fake response to: "
_VALID_RENDERERS = frozenset(("rust",))
# A fake reply can finish before "working" is painted. The idle footer then never changes, so a
# repaint of only changed cells never writes "idle" again; one resize repaints the whole frame.
# That only confirms the run settled. The wait and the redraw distort the sample's settle time,
# total time, and output bytes, so summaries leave such samples out of those three.
_IDLE_REPAINT_AFTER_NS = 250_000_000


@dataclass(frozen=True)
class BenchmarkConfig:
    """Configuration for terminal-backed Rust renderer runs."""

    rust_binary: Path | None = None
    renderers: tuple[Renderer, ...] = ("rust",)
    runs: int = 3
    prompt_words: int = 64
    width: int = 100
    height: int = 24
    timeout_seconds: float = 30.0


@dataclass(frozen=True)
class BenchmarkSample:
    """Measurements and correctness observations from one CLI process.

    ``submit_to_settled_ms`` is None when ``idle_repainted`` is set: the idle footer was never
    redrawn after the reply, so a forced repaint confirmed the settle but not when it happened.
    Such a sample's ``total_ms`` and ``terminal_output_bytes`` include the wait and the redraw.
    """

    renderer: Renderer
    run: int
    order: int
    launch_to_ready_ms: float
    submit_to_prompt_echo_ms: float
    submit_to_first_response_ms: float
    submit_to_final_response_ms: float
    submit_to_settled_ms: float | None
    total_ms: float
    terminal_output_bytes: int
    idle_repainted: bool
    child_user_cpu_ms: float | None
    child_system_cpu_ms: float | None
    child_max_rss_bytes: int | None
    exact_markers_visible: bool
    clean_exit: bool
    terminal_restored: bool


@dataclass(frozen=True)
class RendererSummary:
    """Aggregate distributions for one renderer."""

    renderer: Renderer
    samples: int
    idle_repainted_samples: int
    launch_to_ready_ms: Distribution
    submit_to_prompt_echo_ms: Distribution
    submit_to_first_response_ms: Distribution
    submit_to_final_response_ms: Distribution
    submit_to_settled_ms: Distribution | None
    total_ms: Distribution | None
    terminal_output_bytes: Distribution | None
    child_user_cpu_ms: Distribution | None
    child_system_cpu_ms: Distribution | None
    child_max_rss_bytes: Distribution | None


@dataclass(frozen=True)
class BenchmarkReport:
    """Serializable raw samples and per-renderer summaries."""

    config: BenchmarkConfig
    environment: dict[str, str]
    samples: tuple[BenchmarkSample, ...]
    summaries: tuple[RendererSummary, ...]

    def to_json(self) -> str:
        """Serialize the report as stable, human-readable JSON.

        Returns:
            The complete benchmark report.
        """

        payload = asdict(self)
        payload["config"]["rust_binary"] = (
            str(self.config.rust_binary) if self.config.rust_binary is not None else None
        )
        return json.dumps(payload, indent=2, sort_keys=True)


def validate_config(config: BenchmarkConfig) -> None:
    """Validate benchmark inputs and the requested Rust executable.

    Args:
        config: Candidate benchmark configuration.

    Raises:
        ValueError: If values are invalid or the Rust executable is unavailable.
        RuntimeError: If the current platform cannot provide a POSIX PTY.
    """

    if os.name != "posix":
        raise RuntimeError("the end-to-end TUI benchmark requires a POSIX PTY")
    if not config.renderers:
        raise ValueError("at least one renderer is required")
    if len(set(config.renderers)) != len(config.renderers):
        raise ValueError("renderers must not contain duplicates")
    invalid = set(config.renderers) - _VALID_RENDERERS
    if invalid:
        raise ValueError(f"unknown renderers: {', '.join(sorted(invalid))}")
    if config.runs < 1 or config.prompt_words < 1:
        raise ValueError("runs and prompt words must be positive")
    if config.width < 60 or config.height < 12:
        raise ValueError("the terminal must be at least 60 columns by 12 rows")
    if not math.isfinite(config.timeout_seconds) or config.timeout_seconds <= 0:
        raise ValueError("timeout seconds must be a positive finite number")
    binary = config.rust_binary
    if binary is None:
        raise ValueError("--rust-binary is required when benchmarking the Rust renderer")
    if not binary.is_absolute():
        raise ValueError("--rust-binary must be an absolute path")
    if not binary.is_file():
        raise ValueError(f"Rust TUI binary does not exist: {binary}")
    if not os.access(binary, os.X_OK):
        raise ValueError(f"Rust TUI binary is not executable: {binary}")


def summarize_samples(samples: Sequence[BenchmarkSample]) -> tuple[RendererSummary, ...]:
    """Aggregate samples into stable per-renderer distributions.

    Args:
        samples: Completed samples from one benchmark configuration.

    Returns:
        Summaries in first-observed renderer order.

    Raises:
        ValueError: If no samples are supplied.
    """

    if not samples:
        raise ValueError("at least one sample is required")
    renderer_order = tuple(dict.fromkeys(sample.renderer for sample in samples))
    summaries = []
    for renderer in renderer_order:
        selected = tuple(sample for sample in samples if sample.renderer == renderer)
        # A forced idle repaint distorts these three measurements; see BenchmarkSample.
        measured = tuple(sample for sample in selected if not sample.idle_repainted)
        summaries.append(
            RendererSummary(
                renderer=renderer,
                samples=len(selected),
                idle_repainted_samples=len(selected) - len(measured),
                launch_to_ready_ms=distribution(
                    tuple(sample.launch_to_ready_ms for sample in selected)
                ),
                submit_to_prompt_echo_ms=distribution(
                    tuple(sample.submit_to_prompt_echo_ms for sample in selected)
                ),
                submit_to_first_response_ms=distribution(
                    tuple(sample.submit_to_first_response_ms for sample in selected)
                ),
                submit_to_final_response_ms=distribution(
                    tuple(sample.submit_to_final_response_ms for sample in selected)
                ),
                submit_to_settled_ms=optional_distribution(
                    tuple(sample.submit_to_settled_ms for sample in measured)
                ),
                total_ms=optional_distribution(tuple(sample.total_ms for sample in measured)),
                terminal_output_bytes=optional_distribution(
                    tuple(float(sample.terminal_output_bytes) for sample in measured)
                ),
                child_user_cpu_ms=optional_distribution(
                    tuple(sample.child_user_cpu_ms for sample in selected)
                ),
                child_system_cpu_ms=optional_distribution(
                    tuple(sample.child_system_cpu_ms for sample in selected)
                ),
                child_max_rss_bytes=optional_distribution(
                    tuple(
                        float(sample.child_max_rss_bytes)
                        if sample.child_max_rss_bytes is not None
                        else None
                        for sample in selected
                    )
                ),
            )
        )
    return tuple(summaries)


def run_benchmark(config: BenchmarkConfig | None = None) -> BenchmarkReport:
    """Run paired renderer workloads through fresh PTYs and session directories.

    Args:
        config: Benchmark configuration. Defaults to :class:`BenchmarkConfig`.

    Returns:
        Raw samples and aggregate distributions.

    Raises:
        RuntimeError: If a renderer times out, exits unsuccessfully, fails to
            display an exact marker, or fails to restore its terminal.
        ValueError: If the configuration is invalid.
    """

    selected = config or BenchmarkConfig()
    validate_config(selected)
    samples: list[BenchmarkSample] = []
    for run_index in range(selected.runs):
        renderers = (
            selected.renderers if run_index % 2 == 0 else tuple(reversed(selected.renderers))
        )
        for order, renderer in enumerate(renderers, start=1):
            samples.append(
                _run_sample(
                    selected,
                    renderer=renderer,
                    run=run_index + 1,
                    order=order,
                )
            )
    completed = tuple(samples)
    return BenchmarkReport(
        config=selected,
        environment=environment(),
        samples=completed,
        summaries=summarize_samples(completed),
    )


def _run_sample(
    config: BenchmarkConfig,
    *,
    renderer: Renderer,
    run: int,
    order: int,
) -> BenchmarkSample:
    prompt = " ".join((START_TOKEN, *("payload" for _ in range(config.prompt_words)), FINAL_TOKEN))

    with tempfile.TemporaryDirectory(prefix=f"wisp-tui-e2e-{renderer}-") as temporary:
        root = Path(temporary)
        home = root / "home"
        project_dir = root / "project"
        session_dir = root / "sessions"
        for directory in (
            home,
            home / ".config",
            home / ".cache",
            home / ".local" / "share",
            project_dir,
            session_dir,
        ):
            directory.mkdir(parents=True, exist_ok=True)
        child_environment = build_child_environment(
            config.rust_binary, renderer=renderer, home=home
        )
        command = (
            sys.executable,
            "-m",
            "wisp",
            "tui",
            "--session-dir",
            str(session_dir),
        )
        launched_ns = time.perf_counter_ns()
        start_reader, start_writer = os.pipe()
        try:
            child_pid, terminal_fd = pty.fork()
        except BaseException:
            os.close(start_reader)
            os.close(start_writer)
            raise
        if child_pid == 0:
            try:
                os.close(start_writer)
                try:
                    start_token = os.read(start_reader, 1)
                finally:
                    os.close(start_reader)
                if start_token != b"\0":
                    os._exit(125)
                os.chdir(project_dir)
                os.execve(sys.executable, list(command), child_environment)
            except BaseException:
                try:
                    os.write(2, b"Wisp TUI benchmark child launch failed\n")
                except OSError:
                    pass
                os._exit(126)

        os.close(start_reader)
        output = bytearray()
        screen = PaintedScreen()
        phase_output = bytearray()
        terminal_output_bytes = 0
        context_redrawn = False
        ready_ns: int | None = None
        submitted_ns: int | None = None
        prompt_echo_ns: int | None = None
        reply = _ReplyProgress()
        idle_repaint_requested = False
        quit_sent = False
        wait_result: WaitResult | None = None
        initial_terminal: list[int | list[bytes]] | None = None
        start_writer_open = True
        deadline = time.monotonic() + config.timeout_seconds
        try:
            fcntl.ioctl(
                terminal_fd,
                termios.TIOCSWINSZ,
                struct.pack("HHHH", config.height, config.width - 1, 0, 0),
            )
            initial_terminal = termios.tcgetattr(terminal_fd)
            os.write(start_writer, b"\0")
            os.close(start_writer)
            start_writer_open = False
            while time.monotonic() < deadline:
                chunk = read_available(terminal_fd)
                now_ns = time.perf_counter_ns()
                if chunk:
                    terminal_output_bytes += len(chunk)
                    output.extend(chunk)
                    if submitted_ns is not None:
                        phase_output.extend(chunk)
                    # A later frame in the same read can scroll the reply's first row
                    # away, so observe the reply after every frame.
                    for _frame in screen.replay(chunk):
                        if submitted_ns is not None:
                            reply.observe(screen.rows(), now_ns)
                startup_plain = plain_text(output) if ready_ns is None else ""
                context_visible = "~" in startup_plain and any(
                    marker in startup_plain for marker in ("ctx", "context", "offline")
                )
                if not context_redrawn and context_visible:
                    fcntl.ioctl(
                        terminal_fd,
                        termios.TIOCSWINSZ,
                        struct.pack("HHHH", config.height, config.width, 0, 0),
                    )
                    context_redrawn = True
                    output.clear()
                    continue
                if (
                    context_redrawn
                    and ready_ns is None
                    and FRAME_END in output
                    and welcome_ready(screen.rows())
                ):
                    ready_ns = now_ns
                    phase_output.clear()
                    submitted_ns = time.perf_counter_ns()
                    os.write(terminal_fd, f"{prompt}\r".encode())
                elif submitted_ns is not None:
                    plain = plain_text(phase_output)
                    if prompt_echo_ns is None and START_TOKEN in plain:
                        prompt_echo_ns = now_ns
                    if (
                        reply.final_ns is not None
                        and reply.settled_ns is None
                        and not idle_repaint_requested
                        and now_ns - reply.final_ns > _IDLE_REPAINT_AFTER_NS
                    ):
                        fcntl.ioctl(
                            terminal_fd,
                            termios.TIOCSWINSZ,
                            struct.pack("HHHH", config.height, config.width - 1, 0, 0),
                        )
                        idle_repaint_requested = True
                    if reply.settled_ns is not None and not quit_sent:
                        os.write(terminal_fd, b"/quit\r")
                        quit_sent = True

                wait_result = wait_for_child(child_pid, block=False)
                if wait_result is not None:
                    try:
                        trailing = drain_available(terminal_fd)
                    except RuntimeError:
                        kill_process_group(child_pid, terminal_fd)
                        raise
                    terminal_output_bytes += len(trailing)
                    output.extend(trailing)
                    if submitted_ns is not None:
                        phase_output.extend(trailing)
                    break
                if not chunk:
                    select.select([terminal_fd], [], [], 0.01)

            if wait_result is None:
                phase = _phase_name(
                    ready_ns,
                    prompt_echo_ns,
                    reply.first_ns,
                    reply.final_ns,
                    reply.settled_ns,
                )
                raise RuntimeError(
                    f"{renderer} TUI timed out during {phase}; "
                    f"terminal tail={diagnostic_tail(output)!r}"
                )
        finally:
            if start_writer_open:
                os.close(start_writer)
            if wait_result is None:
                kill_process_group(child_pid, terminal_fd)
                wait_result = wait_for_child(child_pid, block=True)
            try:
                restored = (
                    initial_terminal is not None
                    and termios.tcgetattr(terminal_fd) == initial_terminal
                )
            except (OSError, termios.error):
                restored = False
            os.close(terminal_fd)

        completed_ns = time.perf_counter_ns()
        if wait_result is None:
            raise RuntimeError(f"failed to collect {renderer} TUI process status")
        exit_code = os.waitstatus_to_exitcode(wait_result.status)
        if exit_code != 0:
            raise RuntimeError(
                f"{renderer} TUI exited with status {exit_code}; "
                f"terminal tail={diagnostic_tail(output)!r}"
            )
        milestones = (
            ready_ns,
            submitted_ns,
            prompt_echo_ns,
            reply.first_ns,
            reply.final_ns,
            reply.settled_ns,
        )
        if any(value is None for value in milestones):
            raise RuntimeError(f"{renderer} TUI exited before every exact marker became visible")
        if not restored:
            raise RuntimeError(f"{renderer} TUI did not restore the terminal")
        ready, submitted, prompt_echo, first_response, final_response, settled = cast(
            tuple[int, int, int, int, int, int], milestones
        )
        return BenchmarkSample(
            renderer=renderer,
            run=run,
            order=order,
            launch_to_ready_ms=elapsed_ms(launched_ns, ready),
            submit_to_prompt_echo_ms=elapsed_ms(submitted, prompt_echo),
            submit_to_first_response_ms=elapsed_ms(submitted, first_response),
            submit_to_final_response_ms=elapsed_ms(submitted, final_response),
            submit_to_settled_ms=None if idle_repaint_requested else elapsed_ms(submitted, settled),
            total_ms=elapsed_ms(launched_ns, completed_ns),
            terminal_output_bytes=terminal_output_bytes,
            idle_repainted=idle_repaint_requested,
            child_user_cpu_ms=wait_result.user_cpu_ms,
            child_system_cpu_ms=wait_result.system_cpu_ms,
            child_max_rss_bytes=wait_result.max_rss_bytes,
            exact_markers_visible=True,
            clean_exit=True,
            terminal_restored=True,
        )


def _response_started(rows: Sequence[str]) -> bool:
    """Return whether the fake reply's first row is on screen.

    Args:
        rows: Replayed screen rows.

    Returns:
        Whether a row shows the reply prefix followed by the start marker. The
        prompt echo carries the marker without the prefix.
    """

    marker = f"{_FAKE_RESPONSE_PREFIX}{START_TOKEN}"
    return any(marker in row for row in rows)


def _response_final_row(rows: Sequence[str]) -> int | None:
    """Return the index of the reply row that shows the final marker.

    Args:
        rows: Replayed screen rows.

    Returns:
        The first row with the final marker that is not part of the prompt echo,
        or ``None``. Every prompt row carries the user bar ``▎``.
    """

    return next(
        (index for index, row in enumerate(rows) if FINAL_TOKEN in row and "▎" not in row),
        None,
    )


def _settled_after_final(rows: Sequence[str]) -> bool:
    final_row = _response_final_row(rows)
    return final_row is not None and footer_idle(rows[final_row + 1 :])


@dataclass
class _ReplyProgress:
    """When the fake reply first showed, showed its final marker, and settled."""

    first_ns: int | None = None
    final_ns: int | None = None
    settled_ns: int | None = None

    def observe(self, rows: Sequence[str], now_ns: int) -> None:
        """Record each milestone the replayed screen shows for the first time.

        Args:
            rows: Replayed screen rows after one frame.
            now_ns: When the frame was read.
        """

        if self.first_ns is None and _response_started(rows):
            self.first_ns = now_ns
        if self.first_ns is None:
            return
        if self.final_ns is None and _response_final_row(rows) is not None:
            self.final_ns = now_ns
        if self.final_ns is not None and self.settled_ns is None and _settled_after_final(rows):
            self.settled_ns = now_ns


def _phase_name(
    ready_ns: int | None,
    prompt_echo_ns: int | None,
    first_response_ns: int | None,
    final_response_ns: int | None,
    settled_ns: int | None,
) -> str:
    if ready_ns is None:
        return "startup"
    if prompt_echo_ns is None:
        return "prompt echo"
    if first_response_ns is None:
        return "first response"
    if final_response_ns is None:
        return "final response"
    if settled_ns is None:
        return "settle"
    return "clean exit"


def _parse_renderers(value: str) -> tuple[Renderer, ...]:
    renderers = tuple(part.strip() for part in value.split(",") if part.strip())
    invalid = set(renderers) - _VALID_RENDERERS
    if not renderers or invalid:
        allowed = ",".join(sorted(_VALID_RENDERERS))
        raise argparse.ArgumentTypeError(f"renderers must be a comma-separated subset of {allowed}")
    return cast(tuple[Renderer, ...], renderers)


def _parse_args(arguments: Sequence[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rust-binary", type=Path)
    parser.add_argument("--renderers", type=_parse_renderers, default=("rust",))
    parser.add_argument("--runs", type=int, default=BenchmarkConfig.runs)
    parser.add_argument("--prompt-words", type=int, default=BenchmarkConfig.prompt_words)
    parser.add_argument("--width", type=int, default=BenchmarkConfig.width)
    parser.add_argument("--height", type=int, default=BenchmarkConfig.height)
    parser.add_argument("--timeout-seconds", type=float, default=BenchmarkConfig.timeout_seconds)
    parser.add_argument("--output", type=Path)
    return parser.parse_args(arguments)


def main(arguments: Sequence[str] | None = None) -> None:
    """Run the command-line benchmark and emit its JSON report.

    Args:
        arguments: Optional argument sequence for tests and embedded callers.
    """

    parsed = _parse_args(arguments)
    report = run_benchmark(
        BenchmarkConfig(
            rust_binary=parsed.rust_binary,
            renderers=parsed.renderers,
            runs=parsed.runs,
            prompt_words=parsed.prompt_words,
            width=parsed.width,
            height=parsed.height,
            timeout_seconds=parsed.timeout_seconds,
        )
    )
    payload = report.to_json()
    print(payload)
    if parsed.output is not None:
        parsed.output.write_text(f"{payload}\n", encoding="utf-8")


if __name__ == "__main__":
    main()
