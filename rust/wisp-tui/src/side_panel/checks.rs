//! Verification for the current or most recently completed turn.
use super::*;
use crate::transcript::{CheckAttempt, CheckOutcome};

pub(super) fn rows(
    rows: &mut PanelRows,
    state: &UiState,
    panel: &SidePanel,
    width: usize,
    palette: Palette,
) {
    let Some(last) = state.transcript.entries().last() else {
        return;
    };
    let report = state.transcript.checks_through(last.id);
    if report.checks.is_empty() {
        return;
    }
    let count = format!("{}/{} passed", report.passed(), report.checks.len());
    let header = spread(
        vec![heading("Checks", palette)],
        vec![Span::styled(count, palette.muted)],
        width,
    );
    if !rows.disclosure(
        Section::Checks,
        vec![header],
        panel.is_open(Section::Checks, true),
    ) {
        return;
    }
    for check in report.checks {
        if let [only] = check.attempts.as_slice() {
            let command = first_line(&only.card.action_line_arguments());
            attempt_row(rows, only, command, false, width, palette);
            continue;
        }
        if let Some(first) = check.attempts.first() {
            let command = first_line(&first.card.action_line_arguments());
            rows.push(
                Line::styled(files::elide_middle(&command, width), palette.foreground),
                None,
            );
        }
        for (index, attempt) in check.attempts.iter().enumerate() {
            attempt_row(
                rows,
                attempt,
                format!("Attempt {}", index + 1),
                index > 0,
                width,
                palette,
            );
        }
    }
}

fn attempt_row(
    rows: &mut PanelRows,
    attempt: &CheckAttempt<'_>,
    label: String,
    retry: bool,
    width: usize,
    palette: Palette,
) {
    let (mark, color, status) = match attempt.outcome {
        CheckOutcome::Passed if retry => ("✓ ", palette.success, "Passed on rerun"),
        CheckOutcome::Passed => ("✓ ", palette.success, ""),
        CheckOutcome::Failed => ("✗ ", palette.error, "Failed"),
        CheckOutcome::Running if retry => ("● ", palette.accent, "Rerunning"),
        CheckOutcome::Running => ("● ", palette.accent, "Running"),
        CheckOutcome::Cancelled => ("⊘ ", palette.muted, "Cancelled"),
        CheckOutcome::Inconclusive => ("? ", palette.warning, "Inconclusive"),
    };
    let right = if status.is_empty() {
        attempt
            .duration_ms
            .map(|ms| {
                vec![Span::styled(
                    crate::tool_cards::format_duration(ms),
                    palette.muted,
                )]
            })
            .unwrap_or_default()
    } else {
        vec![Span::styled(status, color)]
    };
    let room =
        width.saturating_sub(3 + right.iter().map(|span| span.content.width()).sum::<usize>());
    let label = files::elide_middle(&label, room);
    rows.push(
        spread(
            vec![
                Span::styled(mark, color),
                Span::styled(label, palette.foreground),
            ],
            right,
            width,
        ),
        Some(PanelAction::Open(Target::Check(attempt.entry))),
    );
    if let Some(process) = attempt.process {
        rows.push(
            Line::styled("  ↳ Process output", palette.muted),
            Some(PanelAction::Open(Target::Check(process))),
        );
    }
}
