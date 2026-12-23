//! Run alone so peak RSS belongs to this workload and other tests don't compete for CPU.
use super::{
    TimingDistribution, benchmark_connection, elapsed_ms, fixture, stream_chunk, stream_marker,
    timed_view_action,
};
use crate::reducer::{
    ActiveCommand, ActiveCommandType, BackendEvent, InteractionStatus, MessageContentKind, UiAction,
};
use crate::tool_cards::{ToolCallInput, ToolProgressInput, bounded_tool_arguments};
use crate::tool_detail::project_tool_detail_source;
use crate::transcript_view::TranscriptViewAction;
use crate::{Input, MAX_APPLICATION_FRAME_BYTES, QueuedEvent};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend};
use serde_json::json;
use std::{sync::Arc, time::Instant};
use tokio::sync::{Semaphore, mpsc};

const FRAMES: usize = 40;

#[derive(Default)]
struct Samples {
    key: Vec<f64>,
    tool: Vec<f64>,
    scroll: Vec<f64>,
}

async fn measure() -> Samples {
    let mut samples = Samples::default();
    let fixture = fixture(10_000).unwrap();
    let mut ui = fixture.ui;
    ui.state.interaction_status = InteractionStatus::Running;
    ui.state.current_command = Some(ActiveCommand {
        id: "prompt-1".into(),
        command_type: ActiveCommandType::Prompt,
    });
    assert!(ui.state.active_prompt_editable());
    let connection = benchmark_connection();
    let Ok(mut terminal) = Terminal::new(TestBackend::new(100, 24));
    let (writer, _receiver) = mpsc::channel(1);
    let (events, mut queue) = mpsc::channel(1);
    let permits = Arc::new(Semaphore::new(1));
    ui.draw(&mut terminal, &connection).unwrap();

    // Visit different pages of rich history. Repeatedly toggling the same two
    // pages would mostly exercise already cached rows.
    for direction in [TranscriptViewAction::PageUp, TranscriptViewAction::PageDown] {
        for _ in 0..FRAMES / 2 {
            let previous = ui
                .transcript_viewport
                .visible_rows(&ui.state.transcript, &mut ui.transcript_row_cache)[0]
                .anchor;
            samples
                .scroll
                .push(timed_view_action(&mut ui, &mut terminal, &connection, direction).unwrap());
            let current = ui
                .transcript_viewport
                .visible_rows(&ui.state.transcript, &mut ui.transcript_row_cache)[0]
                .anchor;
            assert_ne!(
                previous, current,
                "page action did not move through history"
            );
        }
    }
    ui.transcript_viewport.reduce(
        TranscriptViewAction::FollowTail,
        &ui.state.transcript,
        &mut ui.transcript_row_cache,
    );

    for i in 0..FRAMES {
        // Capture the key with a reply delta already queued, as in the input loop.
        events
            .try_send(QueuedEvent {
                event: BackendEvent::MessageDelta {
                    turn: fixture.stream_turn,
                    delta: stream_chunk(i),
                    content_kind: MessageContentKind::Text,
                },
                _wire_bytes: permits.clone().try_acquire_owned().unwrap(),
            })
            .unwrap();
        let key = Input::Key(KeyEvent::new(KeyCode::Char('Q'), KeyModifiers::NONE));
        let start = Instant::now();
        ui.handle_received_input(key, &mut queue, &writer, MAX_APPLICATION_FRAME_BYTES)
            .await
            .unwrap();
        ui.draw(&mut terminal, &connection).unwrap();
        samples.key.push(elapsed_ms(start));
        let screen = terminal.backend().to_string();
        assert!(
            screen.contains(&"Q".repeat(i + 1)),
            "missing typed key at frame {i}"
        );
        assert!(
            screen.contains(&stream_marker(i)),
            "missing reply at frame {i}"
        );
    }

    let args = json!({"command": "cargo test"});
    ui.dispatch(
        UiAction::BackendEvent(BackendEvent::ToolCall(ToolCallInput {
            call_id: "build".into(),
            name: "bash".into(),
            arguments: bounded_tool_arguments("bash", &args),
            detail_source: project_tool_detail_source("bash", args.as_object().unwrap()),
        })),
        &writer,
        MAX_APPLICATION_FRAME_BYTES,
    )
    .await
    .unwrap();
    for sequence in 1..=FRAMES as u64 {
        // Each snapshot replaces both 4 KiB tails, the wire maximum per stream.
        let marker = format!("run-{sequence:03}");
        let progress = ToolProgressInput {
            sequence,
            stdout_tail: format!("{}{marker}\n", "test ok\n".repeat(511)),
            stderr_tail: "warning\n".repeat(512),
            stdout_bytes: sequence * 4096,
            stderr_bytes: sequence * 4096,
        };
        let event = BackendEvent::ToolExecutionProgress {
            call_id: "build".into(),
            progress,
        };
        let start = Instant::now();
        ui.dispatch(
            UiAction::BackendEvent(event),
            &writer,
            MAX_APPLICATION_FRAME_BYTES,
        )
        .await
        .unwrap();
        ui.draw(&mut terminal, &connection).unwrap();
        samples.tool.push(elapsed_ms(start));
        assert!(
            terminal.backend().to_string().contains(&marker),
            "missing tool output at frame {sequence}"
        );
    }
    samples
}

// getrusage can include the pre-exec memory of the Cargo launcher. VmHWM
// belongs to this address space and starts over when the test binary launches.
fn peak_rss_mib() -> f64 {
    let status = std::fs::read_to_string("/proc/self/status").expect("read Linux process status");
    let kib: u64 = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|value| value.trim().strip_suffix(" kB"))
        .and_then(|value| value.parse().ok())
        .expect("missing or invalid VmHWM in /proc/self/status");
    assert!(kib > 0, "peak RSS unavailable");
    kib as f64 / 1024.0
}

#[tokio::test]
#[ignore = "run in a dedicated Linux test process"]
async fn responsiveness_budgets() {
    let runs = [measure().await, measure().await, measure().await];
    let median_p95 = |select: fn(&Samples) -> &[f64]| {
        let mut values = runs.each_ref().map(|run| {
            let times = select(run);
            assert_eq!(times.len(), FRAMES);
            TimingDistribution::from_samples(times).p95_ms
        });
        values.sort_by(f64::total_cmp);
        values[1]
    };
    let mut failed = Vec::new();
    for (name, measured, limit) in [
        (
            "streaming key-to-paint p95 (ms)",
            median_p95(|s| &s.key),
            25.0,
        ),
        (
            "tool progress frame p95 (ms)",
            median_p95(|s| &s.tool),
            25.0,
        ),
        ("page scroll p95 (ms)", median_p95(|s| &s.scroll), 25.0),
        ("10k peak RSS (MiB)", peak_rss_mib(), 128.0),
    ] {
        println!("{name}: {measured:.3} (limit {limit})");
        if !measured.is_finite() || measured > limit {
            failed.push(name);
        }
    }
    assert!(
        failed.is_empty(),
        "TUI budget exceeded: {}",
        failed.join(", ")
    );
}
