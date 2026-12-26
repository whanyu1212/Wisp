//! Matched with blood/transcript_scaling.blood. Each process measures one history.

use super::{BenchmarkError, benchmark_connection};
use crate::LiveUi;
use crate::reducer::UiState;
use crate::transcript_view::TranscriptViewAction;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::Rect;
use std::time::Instant;

const WIDTH: u16 = 100;
const HEIGHT: u16 = 24;
const REDRAWS: usize = 200;
const STEPS: usize = 100;
const RESIZE_PAIRS: usize = 10;

fn fixture(messages: usize) -> LiveUi {
    let mut ui = LiveUi {
        state: UiState::new("benchmark".into(), Some("scaling".into()), None),
        ..LiveUi::default()
    };
    let transcript = &mut ui.state.transcript;
    for turn in 1..=messages / 2 {
        transcript.append_prompt(format!("Question {turn}?"));
        transcript.complete_message(turn as u64, format!("Answer {turn}."));
    }
    assert_eq!(transcript.entries().len(), messages);
    ui
}

/// Return a single row of integer nanoseconds per frame after verifying the display.
///
/// # Errors
/// Returns an error for unsupported sizes or rendering failures.
///
/// # Panics
/// Panics if the fixture, navigation or displayed messages diverge from the workload.
pub fn run_scaling(messages: usize) -> Result<String, BenchmarkError> {
    if !matches!(messages, 200 | 10_000 | 50_000 | 100_000) {
        return Err(BenchmarkError::InvalidConfig(
            "expected 10000, 50000, 100000 or 200 (smoke) messages".into(),
        ));
    }
    let mut ui = fixture(messages);
    let connection = benchmark_connection();
    let Ok(mut terminal) = Terminal::new(TestBackend::new(WIDTH, HEIGHT));
    let last = messages / 2;
    let question = format!("Question {last}?");
    let answer = format!("Answer {last}.");
    let check_tail = |terminal: &Terminal<TestBackend>, width| {
        let backend = terminal.backend();
        assert_eq!(backend.buffer().area, Rect::new(0, 0, width, HEIGHT));
        let text = backend.to_string();
        assert!(text.contains(&question) && text.contains(&answer), "{text}");
    };

    let started = Instant::now();
    ui.draw(&mut terminal, &connection)?;
    let first_ns = started.elapsed().as_nanos();
    check_tail(&terminal, WIDTH);

    let started = Instant::now();
    for _ in 0..REDRAWS {
        ui.draw(&mut terminal, &connection)?;
    }
    let redraw_ns = started.elapsed().as_nanos() / REDRAWS as u128;
    check_tail(&terminal, WIDTH);

    let mut scroll = |direction| -> Result<u128, BenchmarkError> {
        let mut moved = 0;
        let started = Instant::now();
        for _ in 0..STEPS {
            let outcome = ui.transcript_viewport.reduce(
                TranscriptViewAction::ScrollLines(direction),
                &ui.state.transcript,
                &mut ui.transcript_row_cache,
            );
            moved += outcome.consumed_rows;
            ui.draw(&mut terminal, &connection)?;
        }
        let ns = started.elapsed().as_nanos() / STEPS as u128;
        assert_eq!(moved, STEPS, "scroll direction {direction}");
        if direction < 0 {
            let text = terminal.backend().to_string();
            assert!(
                text.contains("Answer ") && !text.contains(&answer),
                "{text}"
            );
        }
        Ok(ns)
    };
    let up_ns = scroll(-1)?;
    let down_ns = scroll(1)?;
    assert!(ui.transcript_viewport.follows_tail(), "did not rejoin tail");
    check_tail(&terminal, WIDTH);

    let mut resize_ns = 0;
    for _ in 0..RESIZE_PAIRS {
        for width in [80, WIDTH] {
            let started = Instant::now();
            terminal.backend_mut().resize(width, HEIGHT);
            let Ok(()) = terminal.resize(Rect::new(0, 0, width, HEIGHT));
            ui.draw(&mut terminal, &connection)?;
            resize_ns += started.elapsed().as_nanos();
            check_tail(&terminal, width);
        }
    }
    resize_ns /= (2 * RESIZE_PAIRS) as u128;
    Ok(format!(
        "{messages} {first_ns} {redraw_ns} {up_ns} {down_ns} {resize_ns}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::TranscriptRole;

    #[test]
    fn fixture_counts_individual_messages() {
        let ui = fixture(4);
        let entries = ui.state.transcript.entries();
        assert_eq!(entries[0].role, TranscriptRole::User);
        assert_eq!(entries[0].content, "Question 1?");
        assert_eq!(entries[1].role, TranscriptRole::Assistant);
        assert_eq!(entries[1].content, "Answer 1.");
        assert_eq!(entries[2].content, "Question 2?");
        assert_eq!(entries[3].content, "Answer 2.");
    }

    #[test]
    fn sample_checks_visible_navigation() {
        let sample = run_scaling(200).expect("smoke workload renders");
        let fields: Vec<_> = sample.split_whitespace().collect();
        assert_eq!(fields.len(), 6);
        assert_eq!(fields[0], "200");
        assert!(run_scaling(201).is_err());
    }
}
