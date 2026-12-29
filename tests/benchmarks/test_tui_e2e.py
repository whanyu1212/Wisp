from __future__ import annotations

import json
import os
import sys
from dataclasses import replace
from pathlib import Path

import pytest

from benchmarks import rust_tui_e2e, rust_tui_pty
from benchmarks.rust_tui_e2e import (
    BenchmarkConfig,
    BenchmarkReport,
    BenchmarkSample,
    run_benchmark,
    summarize_samples,
    validate_config,
)

pytestmark = pytest.mark.benchmark


def _sample(run: int, value: float) -> BenchmarkSample:
    return BenchmarkSample(
        run=run,
        launch_to_ready_ms=value,
        submit_to_prompt_echo_ms=value + 1,
        submit_to_first_response_ms=value + 2,
        submit_to_final_response_ms=value + 3,
        submit_to_settled_ms=value + 4,
        total_ms=value + 5,
        terminal_output_bytes=int(value * 100),
        idle_repainted=False,
        child_user_cpu_ms=value + 6,
        child_system_cpu_ms=value + 7,
        child_max_rss_bytes=int(value * 1_000),
        exact_markers_visible=True,
        clean_exit=True,
        terminal_restored=True,
    )


def test_summarize_samples_retains_raw_distribution_extremes() -> None:
    samples = (_sample(1, 10), _sample(2, 30))

    summary = summarize_samples(samples)

    assert summary.samples == 2
    assert summary.launch_to_ready_ms.median == 20
    assert summary.launch_to_ready_ms.p95 == 29
    assert summary.launch_to_ready_ms.max == 30
    assert summary.terminal_output_bytes is not None
    assert summary.terminal_output_bytes.median == 2_000
    assert summary.child_max_rss_bytes is not None
    assert summary.child_max_rss_bytes.max == 30_000


def test_summary_leaves_repainted_samples_out_of_distorted_times() -> None:
    repainted = replace(_sample(2, 30), submit_to_settled_ms=None, idle_repainted=True)

    summary = summarize_samples((_sample(1, 10), repainted))

    assert summary.samples == 2
    assert summary.idle_repainted_samples == 1
    assert summary.launch_to_ready_ms.max == 30
    assert summary.submit_to_settled_ms is not None and summary.submit_to_settled_ms.max == 14
    assert summary.total_ms is not None and summary.total_ms.max == 15
    assert summary.terminal_output_bytes is not None
    assert summary.terminal_output_bytes.max == 1_000


def test_report_json_has_one_summary_for_all_runs() -> None:
    samples = (_sample(1, 10),)
    report = BenchmarkReport(
        config=BenchmarkConfig(runs=1),
        environment={"platform": "test", "python": "3.12"},
        samples=samples,
        summary=summarize_samples(samples),
    )

    payload = json.loads(report.to_json())

    assert payload["config"]["rust_binary"] is None
    assert set(payload) == {"config", "environment", "samples", "summary"}
    assert "renderers" not in payload["config"]
    assert payload["samples"][0]["run"] == 1
    assert {"renderer", "order"}.isdisjoint(payload["samples"][0])
    assert "renderer" not in payload["summary"]
    assert payload["summary"]["launch_to_ready_ms"]["median"] == 10


def test_validate_config_rejects_invalid_dimensions_and_missing_binary() -> None:
    with pytest.raises(ValueError, match="at least 60 columns"):
        validate_config(BenchmarkConfig(width=59))
    with pytest.raises(ValueError, match="rust-binary is required"):
        validate_config(BenchmarkConfig())
    with pytest.raises(ValueError, match="absolute path"):
        validate_config(BenchmarkConfig(rust_binary=Path("wisp-tui")))


def _frame(body: bytes) -> bytes:
    return b"\x1b[?2026h" + body + b"\x1b[?2026l"


def test_reply_markers_read_from_replayed_screen() -> None:
    # Only the submitted prompt carries the accent and only the reply gets the final marker.
    # Its first row arrives in two halves with the elapsed time between them.
    frames = [
        _frame(
            "\x1b[2;2H▎\x1b[3;2H▎ WISP_E2E_START_7F3A payload\x1b[4;2H▎ payload"
            "\x1b[23;40H◖● working◗\x1b[24;1H ◖ctx ~30%◗".encode()
        ),
        _frame(
            "\x1b[5;2H╭ ✦ Wisp\x1b[6;2H│ fake response to:\x1b[22;10H0.1s"
            "\x1b[6;22HWISP_E2E_START_7F3A payload".encode()
        ),
        _frame("\x1b[7;2H│ payload WISP_E2E_FINAL_9C2D".encode()),
        _frame("\x1b[23;40H   ◖• idle◗".encode()),
    ]
    screen = rust_tui_pty.PaintedScreen()
    reply = rust_tui_e2e._ReplyProgress()
    progress = []

    for read, frame in enumerate(frames):
        screen.feed(frame)
        reply.observe(screen.rows(), read)
        progress.append((reply.first_ns, reply.final_ns, reply.settled_ns))

    assert progress == [(None, None, None), (1, None, None), (1, 2, None), (1, 2, 3)]


def test_reply_start_counts_before_a_later_frame_scrolls_it() -> None:
    # A long reply on a short terminal: one read holds the frame showing the
    # reply's first row and the frame that scrolls it away.
    read = _frame(b"\x1b[6;3Hfake response to: WISP_E2E_START_7F3A payload") + _frame(
        (
            "\x1b[6;3H\x1b[Kpayload payload\x1b[7;3Hpayload WISP_E2E_FINAL_9C2D"
            "\x1b[12;1H ◖• idle◗ ◖Ask◗ build ◖ctx ~30%◗"
        ).encode()
    )
    screen = rust_tui_pty.PaintedScreen()
    reply = rust_tui_e2e._ReplyProgress()

    for _frame_applied in screen.replay(read):
        reply.observe(screen.rows(), 1)

    assert (reply.first_ns, reply.final_ns, reply.settled_ns) == (1, 1, 1)


@pytest.mark.parametrize(
    ("start_cap", "end_cap", "join"), [("◖", "◗", "❯"), ("\ue0b6", "\ue0b4", "\ue0b0")]
)
def test_ready_uses_complete_footer_rows(start_cap: str, end_cap: str, join: str) -> None:
    screen = rust_tui_pty.PaintedScreen()
    screen.feed(
        _frame(
            (
                f"\x1b[20;5HAsk Wisp anything\x1b[23;7H{join} Ask {join} /srv/fake · idle"
                f"\x1b[23;80H{start_cap}•\x1b[23;83Hidle{end_cap}\x1b[23;92HClick filter to search"
                f"\x1b[24;3H{start_cap}ctx\x1b[24;8H~…{end_cap}"
            ).encode()
        )
    )
    assert not rust_tui_pty.welcome_ready(screen.rows())
    screen.feed(_frame(f"\x1b[24;9H35%{end_cap}".encode()))
    assert not rust_tui_pty.welcome_ready(screen.rows())
    model = _frame(b"\x1b[23;3Hfake")
    screen.feed(model[:-1])
    assert not rust_tui_pty.welcome_ready(screen.rows())
    screen.feed(model[-1:])
    assert rust_tui_pty.welcome_ready(screen.rows())


@pytest.mark.parametrize(
    "footer",
    [
        " ◖• idle◗ ◖Ask◗ build ◖ctx ~3.5k◗",
        " \ue0b6• idle\ue0b4 \ue0b6Ask\ue0b4 build \ue0b6ctx ~3.5k\ue0b4",
        "idle Ask ctx ~3.5k",
    ],
)
def test_ready_accepts_compact_footer(footer: str) -> None:
    assert rust_tui_pty.welcome_ready(["Ask Wisp anything", footer])
    assert not rust_tui_pty.welcome_ready(
        ["/connect to add a provider", "Ask Wisp anything", footer]
    )
    assert not rust_tui_pty.welcome_ready(["Ask Wisp anything", footer.split("ctx")[0]])


@pytest.mark.parametrize("scope", ["", " Ask", " Auto (edits, session)"])
def test_ready_recognizes_quiet_footer(scope: str) -> None:
    rows = ["› Ask Wisp anything…", f"fake · high    ctx ~30% ↑↓ menu │ Ctrl+G help{scope}"]
    assert rust_tui_pty.welcome_ready(rows)
    assert not rust_tui_pty.welcome_ready([rows[0], rows[1].replace("~30%", "~…")])
    assert not rust_tui_pty.welcome_ready([rows[0], rows[1].replace("fake · high", "")])
    assert not rust_tui_pty.welcome_ready([rows[0], f"fake    ctx ~30% Esc interrupt{scope}"])


def test_last_reply_settles_with_docked_context() -> None:
    screen = rust_tui_pty.PaintedScreen()
    reply = rust_tui_e2e._ReplyProgress()
    frame = (
        f"\x1b[6;3Hfake response to: {rust_tui_pty.START_TOKEN} {rust_tui_e2e.FINAL_TOKEN}"
        "\x1b[10;110H Context   ~30%\x1b[24;1Hfake · high"
        "\x1b[24;110HTab focus · Ctrl+P hide"
    )
    for _ in screen.replay(_frame(frame.encode())):
        reply.observe(screen.rows(), 10)
    assert (reply.first_ns, reply.final_ns, reply.settled_ns) == (10, 10, 10)


@pytest.mark.process
def test_post_fork_setup_failure_reaps_the_blocked_child(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    child_pids: list[int] = []
    real_fork = rust_tui_e2e.pty.fork

    def recording_fork() -> tuple[int, int]:
        child_pid, terminal_fd = real_fork()
        if child_pid > 0:
            child_pids.append(child_pid)
        return child_pid, terminal_fd

    def fail_resize(*_args: object) -> None:
        raise OSError("injected resize failure")

    monkeypatch.setattr(rust_tui_e2e.pty, "fork", recording_fork)
    monkeypatch.setattr(rust_tui_e2e.fcntl, "ioctl", fail_resize)

    with pytest.raises(OSError, match="injected resize failure"):
        rust_tui_e2e._run_sample(
            BenchmarkConfig(rust_binary=Path(sys.executable), runs=1),
            run=1,
        )

    assert len(child_pids) == 1
    with pytest.raises(ChildProcessError):
        os.waitpid(child_pids[0], os.WNOHANG)


@pytest.mark.process
def test_source_cli_completes_each_run_with_default_prompt_and_terminal() -> None:
    binary_value = os.environ.get("RUST_TUI_BINARY_UNDER_TEST")
    if binary_value is None:
        pytest.skip("set RUST_TUI_BINARY_UNDER_TEST to a built wisp-tui binary")
    binary = Path(binary_value).resolve(strict=True)

    report = run_benchmark(BenchmarkConfig(rust_binary=binary, runs=2))

    assert [sample.run for sample in report.samples] == [1, 2]
    assert report.summary.samples == 2
    for sample in report.samples:
        assert sample.launch_to_ready_ms >= 0
        assert sample.submit_to_prompt_echo_ms >= 0
        assert sample.submit_to_first_response_ms >= sample.submit_to_prompt_echo_ms
        assert sample.submit_to_final_response_ms >= sample.submit_to_first_response_ms
        if sample.submit_to_settled_ms is not None:
            assert sample.submit_to_settled_ms >= sample.submit_to_final_response_ms
        assert (sample.submit_to_settled_ms is None) == sample.idle_repainted
        assert sample.total_ms >= sample.launch_to_ready_ms
        assert sample.terminal_output_bytes > 0
        assert sample.exact_markers_visible
        assert sample.clean_exit
        assert sample.terminal_restored
