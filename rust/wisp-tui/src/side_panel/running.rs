//! The Running section: active and recently finished background processes and
//! subagents, each with its state, elapsed time, and latest output line.

use super::*;
use crate::script_card::{NestedHost, ScriptCallState};
use crate::tool_cards::{ProcessDisplayState, ToolStatus};

/// Active items the unfocused panel lists before the rest are counted.
pub(super) const MAX_RUNNING_ROWS: usize = 5;
/// Finished items the unfocused panel lists so completed work never evicts active work.
pub(super) const MAX_FINISHED_ROWS: usize = 3;
/// Recent nested calls shown under a running subagent.
const MAX_SUBAGENT_NESTED_CALLS: usize = 2;

/// The `Running` section's lines, its actionable rows, and the line span of an
/// open background-process peek.
pub(super) struct RunningRows {
    pub(super) active: bool,
    pub(super) open: bool,
    pub(super) lines: Vec<Line<'static>>,
    pub(super) actions: Vec<(usize, PanelAction)>,
    pub(super) peek: Option<(usize, usize)>,
    pub(super) peek_confirming: bool,
}

struct NestedCallPreview {
    state: ScriptCallState,
    action: String,
    duration: Option<String>,
}

struct SubagentRow<'a> {
    call_id: &'a str,
    subject: String,
    status: ToolStatus,
    elapsed: Option<String>,
    total_calls: usize,
    recent_calls: Vec<NestedCallPreview>,
    latest_line: Option<String>,
}

/// `Running`: active subagents and background processes with elapsed time, nested
/// call previews, and live output peek, followed by finished items with their final
/// state (`done`, `stopped`, etc.). Nothing when neither exists.
pub(super) fn running_lines(
    state: &UiState,
    panel: &SidePanel,
    shown_active: usize,
    shown_finished: usize,
    peek_lines: u16,
    width: usize,
    palette: Palette,
) -> Option<RunningRows> {
    let subagents = collect_subagents(state);
    let running_processes = state.background_processes.running();
    let finished_processes = state.background_processes.finished();

    let running_subagents: Vec<_> = subagents
        .iter()
        .filter(|item| !item.status.terminal())
        .collect();
    let finished_subagents: Vec<_> = subagents
        .iter()
        .filter(|item| item.status.terminal())
        .collect();

    let total_running = running_subagents.len() + running_processes.len();
    let total_finished = finished_subagents.len() + finished_processes.len();
    if total_running == 0 && total_finished == 0 {
        return None;
    }

    let muted = Style::default().fg(palette.muted);
    let command_icon = Style::default()
        .fg(palette.accent)
        .add_modifier(Modifier::BOLD);
    let quiet = panel.quiet_dock();
    let failures = finished_processes
        .iter()
        .filter(|p| {
            matches!(
                p.state,
                ProcessDisplayState::Failed | ProcessDisplayState::TimedOut
            )
        })
        .count()
        + finished_subagents
            .iter()
            .filter(|s| !matches!(s.status, ToolStatus::Done | ToolStatus::Cancelled))
            .count();
    let count = match (total_running, total_finished) {
        (0, done) if failures > 0 => format!("{done} ended · {failures} failed"),
        (running, _) if quiet && failures > 0 => format!("{running} active · {failures} failed"),
        (running, 0) => format!("{running} active"),
        (0, done) => format!("{done} ended"),
        (running, done) => format!("{running} active · {done} done"),
    };
    let heading = spread(
        vec![Span::styled(
            if total_running == 0 {
                "Finished"
            } else {
                "Running"
            },
            Style::default()
                .fg(if total_running == 0 {
                    palette.muted
                } else {
                    palette.primary
                })
                .bold(),
        )],
        vec![Span::styled(count, muted)],
        width,
    );
    let mut rows = RunningRows {
        active: total_running > 0,
        open: panel.is_open(
            Section::Running,
            total_running > 0 || panel.overlay_open() || panel.peek.is_some(),
        ),
        lines: vec![heading],
        actions: Vec::new(),
        peek: None,
        peek_confirming: false,
    };
    if !rows.open {
        return Some(rows);
    }
    let lines = &mut rows.lines;
    let actions = &mut rows.actions;
    let mut active_listed = 0usize;
    let mut finished_listed = 0usize;

    // Running background processes first, numbered as `/ps` and `/kill` number them,
    // so `focus_background()` lands on the first background process.
    let peek_open = |process_id: &str| panel.peek.as_deref() == Some(process_id);
    let peek = |process_id: &str| {
        state
            .background_processes
            .peek()
            .filter(|peek| peek.process_id == process_id)
    };
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        });
    for (index, process) in running_processes.iter().enumerate() {
        if active_listed >= shown_active {
            break;
        }
        active_listed += 1;
        let elapsed = process
            .started_at_ms
            .and_then(|started| u64::try_from(now_ms.checked_sub(started)?).ok())
            .map(|ms| {
                const DAY_MS: u64 = 86_400_000;
                if ms >= DAY_MS {
                    format!("{}d", ms / DAY_MS)
                } else {
                    crate::tool_cards::format_duration(ms)
                }
            })
            .unwrap_or_else(|| "running".to_owned());
        let lead = format!("{}  ", index + 1);
        let room = width.saturating_sub(elapsed.width() + lead.width() + 1);
        let open = peek_open(&process.process_id);
        let cmd_style = if open {
            Style::default()
                .fg(palette.foreground)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(palette.foreground)
        };
        actions.push((
            lines.len(),
            PanelAction::Toggle(Disclosure::Process(process.process_id.clone())),
        ));
        lines.push(spread(
            vec![
                Span::styled(lead, command_icon),
                Span::styled(
                    ui::clip_columns(&first_line(&process.command), room),
                    cmd_style,
                ),
            ],
            vec![Span::styled(elapsed, muted)],
            width,
        ));
        if open {
            let first = lines.len() - 1;
            let active_peek = peek(&process.process_id);
            let ended_in_peek = active_peek
                .and_then(|p| p.output.as_ref())
                .is_some_and(|o| o.process.state != ProcessDisplayState::Running);
            let gone = active_peek.is_some_and(|p| p.gone);
            rows.peek_confirming = panel.confirm_stop && !ended_in_peek && !gone;
            lines.extend(peek::peek_lines(
                active_peek,
                None,
                panel,
                &process.command,
                peek_lines,
                width,
                palette,
            ));
            rows.peek = Some((first, lines.len() - 1));
        } else if !quiet && let Some(latest) = process_latest_line(state, &process.process_id) {
            lines.push(Line::styled(
                format!("  {}", ui::clip_columns(&latest, width.saturating_sub(2))),
                muted,
            ));
        }
    }

    // Running subagents.
    for subagent in running_subagents {
        if active_listed >= shown_active {
            break;
        }
        active_listed += 1;
        let call_summary = (subagent.total_calls > 0).then(|| {
            let noun = if subagent.total_calls == 1 {
                "call"
            } else {
                "calls"
            };
            format!("{} {noun}", subagent.total_calls)
        });
        let state_label = match (call_summary, &subagent.elapsed) {
            (Some(calls), Some(elapsed))
                if width < 40
                    && subagent.subject.width() + calls.width() + elapsed.width() + 4 > width =>
            {
                calls
            }
            (Some(calls), Some(elapsed)) if width < 40 => format!("{calls} {elapsed}"),
            (Some(calls), Some(elapsed)) => format!("{calls} · {elapsed}"),
            (Some(calls), None) => calls,
            (None, Some(elapsed)) => elapsed.clone(),
            (None, None) => "running".to_owned(),
        };
        let lead = " ";
        let room = width.saturating_sub(state_label.width() + lead.width() + 1);
        actions.push((
            lines.len(),
            PanelAction::Open(Target::Subagent(subagent.call_id.to_owned())),
        ));
        lines.push(spread(
            vec![
                Span::styled(lead, Style::default().fg(palette.secondary)),
                Span::styled(
                    ui::clip_columns(&subagent.subject, room),
                    Style::default().fg(palette.foreground),
                ),
            ],
            vec![Span::styled(state_label, muted)],
            width,
        ));
        if quiet {
            continue;
        }
        if !subagent.recent_calls.is_empty() {
            for call in &subagent.recent_calls {
                let (mark, mark_color, text_color) = match call.state {
                    ScriptCallState::Running => ("● ", palette.accent, palette.foreground),
                    ScriptCallState::Done => ("✓ ", palette.success, palette.muted),
                    ScriptCallState::Failed | ScriptCallState::Denied => {
                        ("✗ ", palette.error, palette.muted)
                    }
                    ScriptCallState::Unfinished => ("■ ", palette.muted, palette.muted),
                };
                let right = match call.state {
                    ScriptCallState::Running => Some("running".to_owned()),
                    _ => call.duration.clone(),
                }
                .map(|label| vec![Span::styled(label, muted)])
                .unwrap_or_default();
                lines.push(spread(
                    vec![
                        Span::styled("┆ ", Style::default().fg(palette.rail())),
                        Span::styled(mark, Style::default().fg(mark_color)),
                        Span::styled(call.action.clone(), Style::default().fg(text_color)),
                    ],
                    right,
                    width,
                ));
            }
        } else if let Some(latest) = &subagent.latest_line {
            lines.push(Line::styled(
                format!("  {}", ui::clip_columns(latest, width.saturating_sub(2))),
                muted,
            ));
        }
    }

    // In the unfocused Low dock, keep old output and process history behind /ps.
    if quiet && rows.active {
        if total_running > active_listed {
            lines.push(Line::styled(
                format!("+{} active · /ps", total_running - active_listed),
                muted,
            ));
        }
        return Some(rows);
    }

    // Finished subagents from the current/latest turn.
    for subagent in finished_subagents {
        if finished_listed >= shown_finished {
            break;
        }
        finished_listed += 1;
        let (mark, color, state_word) = match subagent.status {
            ToolStatus::Done => ("✓ ", palette.success, "done"),
            ToolStatus::Cancelled => ("■ ", palette.muted, "stopped"),
            _ => ("✗ ", palette.error, "failed"),
        };
        let label = match &subagent.elapsed {
            Some(elapsed) => format!("{elapsed} · {state_word}"),
            None => state_word.to_owned(),
        };
        let room = width.saturating_sub(label.width() + mark.width() + 1);
        actions.push((
            lines.len(),
            PanelAction::Open(Target::Subagent(subagent.call_id.to_owned())),
        ));
        lines.push(spread(
            vec![
                Span::styled(mark, Style::default().fg(color)),
                Span::styled(ui::clip_columns(&subagent.subject, room), muted),
            ],
            vec![Span::styled(label, muted)],
            width,
        ));
    }

    // Finished background processes held by the backend.
    // Keep the watched process visible after a clean exit. Other clean exits
    // contribute only to the dock’s count until the user focuses the panel.
    let finished_rows = finished_processes
        .iter()
        .filter(|process| {
            quiet
                || panel.overlay_open()
                || peek_open(&process.process_id)
                || process.state != ProcessDisplayState::Completed
        })
        .take(shown_finished.saturating_sub(finished_listed));
    for process in finished_rows {
        finished_listed += 1;
        let (mark, color, label) = match process.state {
            ProcessDisplayState::Completed => ("✓ ", palette.success, "done".to_owned()),
            ProcessDisplayState::Cancelled => ("■ ", palette.muted, peek::outcome(process)),
            ProcessDisplayState::TimedOut => ("✗ ", palette.warning, peek::outcome(process)),
            _ => ("✗ ", palette.error, peek::outcome(process)),
        };
        let room = width.saturating_sub(label.width() + mark.width() + 1);
        actions.push((
            lines.len(),
            PanelAction::Toggle(Disclosure::Process(process.process_id.clone())),
        ));
        lines.push(spread(
            vec![
                Span::styled(mark, Style::default().fg(color)),
                Span::styled(ui::clip_columns(&first_line(&process.command), room), muted),
            ],
            vec![Span::styled(label, muted)],
            width,
        ));
        if peek_open(&process.process_id) {
            let first = lines.len() - 1;
            lines.extend(peek::peek_lines(
                peek(&process.process_id),
                Some(process),
                panel,
                &process.command,
                peek_lines,
                width,
                palette,
            ));
            rows.peek = Some((first, lines.len() - 1));
        }
    }

    let unlisted = total_running.saturating_sub(active_listed)
        + total_finished.saturating_sub(finished_listed);
    if unlisted > 0 {
        let suffix = if !running_processes.is_empty() || !finished_processes.is_empty() {
            format!("+{unlisted} more · /ps")
        } else {
            format!("+{unlisted} more")
        };
        lines.push(Line::styled(suffix, muted));
    }
    Some(rows)
}

/// Collect running subagents from anywhere in the transcript, plus finished
/// subagents from the latest turn.
fn collect_subagents(state: &UiState) -> Vec<SubagentRow<'_>> {
    let entries = state.transcript.entries();
    let latest_turn_start = entries
        .iter()
        .rposition(|entry| entry.role == TranscriptRole::User)
        .unwrap_or(0);
    let mut rows = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let Some(card) = entry.tool_card() else {
            continue;
        };
        let Some(script) = card.script.as_deref() else {
            continue;
        };
        if script.host != NestedHost::Subagent {
            continue;
        }
        if card.status.terminal() && index < latest_turn_start {
            continue;
        }
        let subject = sanitize_for_terminal(&script.subject());
        let elapsed = if card.status.terminal() {
            card.duration_ms
                .map(|ms| crate::tool_cards::format_duration(u64::from(ms)))
        } else {
            entry.running_elapsed().map(duration)
        };
        let total_calls = script
            .calls
            .len()
            .saturating_add(usize::try_from(script.omitted).unwrap_or(usize::MAX));
        let recent_calls = if !card.status.terminal() {
            let start = script.calls.len().saturating_sub(MAX_SUBAGENT_NESTED_CALLS);
            script.calls[start..]
                .iter()
                .map(|call| NestedCallPreview {
                    state: call.state,
                    action: strip_leading_marker(&sanitize_for_terminal(
                        &crate::transcript_view::script_call_action(card, call),
                    )),
                    duration: call
                        .duration_ms
                        .map(|ms| crate::tool_cards::format_duration(u64::from(ms))),
                })
                .collect()
        } else {
            Vec::new()
        };
        let latest_line = if !card.status.terminal() && recent_calls.is_empty() {
            card.live_line()
                .map(sanitize_for_terminal)
                .filter(|line| !line.trim().is_empty())
        } else {
            None
        };
        rows.push(SubagentRow {
            call_id: &card.call_id,
            subject,
            status: card.status,
            elapsed,
            total_calls,
            recent_calls,
            latest_line,
        });
    }
    rows
}

fn strip_leading_marker(text: &str) -> String {
    for prefix in ["• ", "✗ ", "⊘ ", "● "] {
        if let Some(rest) = text.strip_prefix(prefix) {
            return rest.to_owned();
        }
    }
    text.to_owned()
}

/// The latest non-empty line from the transcript card of an unselected process.
fn process_latest_line(state: &UiState, process_id: &str) -> Option<String> {
    let entry_id = state.transcript.process_card(process_id)?;
    let index = state.transcript.entry_index(entry_id)?;
    let card = state.transcript.entries()[index].process_card()?;
    peek::latest_line(&card.retained_output.text)
}
