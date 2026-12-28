//! Live workspace dashboard sections for the `Session` side-panel tab:
//! attention warnings, context breakdown, changed files, and recent turns.

use super::*;
use crate::context_split::compact_tokens_upper;
use crate::tool_cards::format_duration;
use unicode_segmentation::UnicodeSegmentation;
use wisp_protocol::events::ContextSource;

pub(super) const MAX_CHANGED_FILE_ROWS: usize = 5;
pub(super) const MAX_RECENT_TURNS: usize = 4;

/// Items that need attention, stated in words (`Disconnected · /mcp`), right-aligned.
/// Keep a failed tool visible until the next tool or prompt supersedes it.
pub(super) fn attention_rows(
    rows: &mut PanelRows,
    state: &UiState,
    panel: &SidePanel,
    approval: Option<Vec<Line<'static>>>,
    width: usize,
    palette: Palette,
) {
    let muted = Style::default().fg(palette.muted);
    let mut entries: Vec<(Line<'static>, PanelAction)> = Vec::new();

    if let Some((name, target)) = latest_failure(state) {
        entries.push((
            attention_spread(
                vec![
                    Span::styled("✗ ", Style::default().fg(palette.error)),
                    Span::raw(name),
                ],
                "Failed",
                palette.error,
                None,
                width,
                palette,
            ),
            PanelAction::Open(target),
        ));
    }

    if let Some(snapshot) = state.mcp.snapshot.as_ref() {
        for server in &snapshot.servers {
            let (mark, mark_color, label, color, hint) = match server.status {
                McpServerStatus::Disconnected => (
                    "▲ ",
                    palette.error,
                    "Disconnected",
                    palette.error,
                    Some("/mcp"),
                ),
                McpServerStatus::Unavailable => (
                    "▲ ",
                    palette.error,
                    "Unavailable",
                    palette.error,
                    Some("/mcp"),
                ),
                McpServerStatus::Connecting => (
                    "● ",
                    palette.muted,
                    "Connecting",
                    palette.muted,
                    Some("/mcp"),
                ),
                McpServerStatus::Connected | McpServerStatus::Disabled => continue,
            };
            entries.push((
                attention_spread(
                    vec![
                        Span::styled(mark, Style::default().fg(mark_color)),
                        Span::raw(sanitize_for_terminal(&server.name)),
                    ],
                    label,
                    color,
                    hint,
                    width,
                    palette,
                ),
                PanelAction::Open(Target::Mcp),
            ));
        }
    } else if state.mcp.error.is_some() {
        entries.push((
            attention_spread(
                vec![
                    Span::styled("▲ ", Style::default().fg(palette.error)),
                    Span::raw("MCP"),
                ],
                "Unavailable",
                palette.error,
                Some("/mcp"),
                width,
                palette,
            ),
            PanelAction::Open(Target::Mcp),
        ));
    }

    if let Some(catalog) = state.skills.snapshot.as_ref() {
        if !catalog.diagnostics.is_empty() {
            let count = catalog.diagnostics.len();
            let badge = format!("⚠ {count}");
            entries.push((
                attention_spread(
                    vec![Span::raw("Skills")],
                    &badge,
                    palette.warning,
                    Some("/skills"),
                    width,
                    palette,
                ),
                PanelAction::Open(Target::Skills),
            ));
        } else if !catalog.project_trusted {
            entries.push((
                spread(
                    vec![Span::raw("Project skills")],
                    vec![Span::styled("Awaiting trust · /skills", muted)],
                    width,
                ),
                PanelAction::Open(Target::Skills),
            ));
        }
    } else if state.skills.error.is_some() {
        entries.push((
            attention_spread(
                vec![
                    Span::styled("▲ ", Style::default().fg(palette.error)),
                    Span::raw("Skills"),
                ],
                "Unavailable",
                palette.error,
                Some("/skills"),
                width,
                palette,
            ),
            PanelAction::Open(Target::Skills),
        ));
    }

    if panel.files.is_none() && state.git_diff.error.is_some() {
        entries.push((
            attention_spread(
                vec![
                    Span::styled("▲ ", Style::default().fg(palette.warning)),
                    Span::raw("Changed files"),
                ],
                "Unavailable",
                palette.warning,
                Some("/diff"),
                width,
                palette,
            ),
            PanelAction::Open(Target::Diff(None)),
        ));
    }

    let count = entries.len() + usize::from(approval.is_some());
    if count == 0 {
        return;
    }
    let title = Span::styled(
        "Needs attention",
        Style::default().fg(palette.warning).bold(),
    );
    let header = spread(
        vec![title],
        vec![Span::styled(count.to_string(), muted)],
        width,
    );
    // A pending decision always stays visible; the approval prompt owns the keyboard.
    if !rows.disclosure(
        Section::Attention,
        vec![header],
        approval.is_some() || panel.is_open(Section::Attention, true),
    ) {
        return;
    }
    for line in approval.into_iter().flatten() {
        rows.push(line, None);
    }
    for (line, action) in entries {
        rows.push(line, Some(action));
    }
}

fn latest_failure(state: &UiState) -> Option<(String, Target)> {
    use crate::tool_cards::{ProcessDisplayState, ToolStatus};

    let entry = state
        .transcript
        .entries()
        .iter()
        .rev()
        .take_while(|entry| entry.role != TranscriptRole::User)
        .find(|entry| entry.tool_card().is_some() || entry.process_card().is_some())?;
    if let Some(card) = entry.tool_card() {
        return (card.status == ToolStatus::Error).then(|| {
            let label = format!("{} {}", card.action_label(), card.display_arguments());
            (first_line(&label), Target::ToolCall(card.call_id.clone()))
        });
    }
    let process = entry.process_card()?;
    matches!(
        process.display_state,
        ProcessDisplayState::Failed | ProcessDisplayState::TimedOut
    )
    .then(|| {
        (
            first_line(process.task_label.as_deref().unwrap_or("Command")),
            Target::Process(process.process_id.clone()),
        )
    })
}

fn attention_spread(
    left: Vec<Span<'static>>,
    label: &str,
    color: ratatui::style::Color,
    hint: Option<&str>,
    width: usize,
    palette: Palette,
) -> Line<'static> {
    let mut right = vec![Span::styled(label.to_owned(), Style::default().fg(color))];
    if let Some(hint) = hint {
        right.push(Span::styled(" · ", Style::default().fg(palette.muted)));
        right.push(Span::styled(hint.to_owned(), palette.keycap()));
    }
    spread(left, right, width)
}

/// Context summary, segmented gauge, optional top-source breakdown legend, and compact
/// turn sparkline + throughput/duration telemetry. Hidden until context stats are known.
pub(super) fn context_line(
    rows: &mut PanelRows,
    state: &UiState,
    panel: &SidePanel,
    width: usize,
    palette: Palette,
) {
    let Some(split) = Split::of(state) else {
        return;
    };
    let percent = split
        .window
        .map(|window| split.total as f64 / window as f64 * 100.0);
    let prefix = if split.approximate { "~" } else { "" };
    let tokens = compact_tokens_upper(split.total);
    let color = ui::context_fill_color(percent.map(|p| p / 100.0), palette);
    let muted = Style::default().fg(palette.muted);
    let mut summary = vec![Span::styled(
        percent.map_or_else(
            || format!("{prefix}{tokens}"),
            |pct| format!("{prefix}{pct:.0}%"),
        ),
        Style::default().fg(color),
    )];
    if let Some(cost) = crate::context_view::session_cost(state) {
        summary.push(Span::styled(format!(" · {cost}"), muted));
    }
    let header = spread(vec![heading("Context", palette)], summary, width);
    if !rows.disclosure(
        Section::Context,
        vec![header],
        panel.is_open(Section::Context, false),
    ) {
        return;
    }
    let metric = match (split.window, percent) {
        (Some(window), Some(pct)) => {
            let cap = compact_tokens_upper(window);
            format!("{prefix}{tokens} / {cap} ({pct:.0}%)")
        }
        _ => format!("{prefix}{tokens}"),
    };
    rows.push(
        spread(
            vec![Span::styled(metric, Style::default().fg(color))],
            vec![Span::styled("/context", palette.keycap())],
            width,
        ),
        Some(PanelAction::Open(Target::Context)),
    );
    if split.window.is_some() && width > 0 {
        rows.push(crate::context_split::bar(&split, width, palette), None);
    }

    if width > 0 {
        for line in legend_lines(&split, width, palette) {
            rows.push(line, None);
        }
    }

    let perf = perf::PerfSummary::of(state);
    let latest_duration_ms = latest_run_totals(state).and_then(|totals| totals.duration_ms);
    let right_text = latest_duration_ms.map(format_duration).unwrap_or_default();
    let turn_tokens: Vec<u64> = split
        .breakdown
        .map(|breakdown| breakdown.turns.iter().map(|turn| turn.tokens).collect())
        .unwrap_or_default();
    let spark_label = "turns ";
    let reserved = spark_label.width() + right_text.width() + usize::from(!right_text.is_empty());
    let max_spark_cols = width.saturating_sub(reserved).min(16);
    let spark_spans =
        crate::context_split::turn_sparkline_spans(&turn_tokens, max_spark_cols, palette);

    if !spark_spans.is_empty() || !right_text.is_empty() {
        let mut left = Vec::new();
        if !spark_spans.is_empty() {
            left.push(Span::styled(spark_label, muted));
            left.extend(spark_spans);
        }
        let right = if right_text.is_empty() {
            Vec::new()
        } else {
            vec![Span::styled(right_text, muted)]
        };
        rows.push(spread(left, right, width), None);
    }

    perf::perf_rows(rows, &perf, width, palette);
}

fn legend_short_label(source: ContextSource) -> &'static str {
    match source {
        ContextSource::Messages => "messages",
        ContextSource::BuiltInTools => "tools",
        ContextSource::McpTools => "mcp",
        ContextSource::CustomPrompt => "prompt",
        ContextSource::SystemPrompt => "system",
        ContextSource::Skills => "skills",
        ContextSource::ProjectInstructions => "instr",
        ContextSource::ProjectContext => "project",
    }
}

/// Compact 2-column (or 1-column on narrow widths) breakdown of the largest non-zero
/// context sources, using the exact same source colors as `context_split::bar`.
fn legend_lines(split: &Split<'_>, width: usize, palette: Palette) -> Vec<Line<'static>> {
    let mut items: Vec<(ContextSource, u64)> = split
        .sources()
        .into_iter()
        .filter(|(_, tokens)| *tokens > 0)
        .collect();
    if items.is_empty() {
        return Vec::new();
    }
    items.sort_by(|a, b| b.1.cmp(&a.1));
    items.truncate(4);

    let cell = |source: ContextSource, tokens: u64, col_width: usize| -> Vec<Span<'static>> {
        let label = legend_short_label(source);
        let value = compact_tokens_upper(tokens);
        let prefix = vec![
            Span::styled(
                "■ ",
                Style::default().fg(crate::context_split::source_color(source, palette)),
            ),
            Span::styled(label.to_owned(), Style::default().fg(palette.muted)),
        ];
        if col_width >= label.width() + value.width() + 3 {
            let gap = col_width.saturating_sub(2 + label.width() + value.width());
            let mut spans = prefix;
            spans.push(Span::raw(" ".repeat(gap)));
            spans.push(Span::styled(value, Style::default().fg(palette.foreground)));
            spans
        } else {
            clip_spans(prefix, col_width)
        }
    };

    if width < 36 {
        return items
            .into_iter()
            .map(|(source, tokens)| Line::from(cell(source, tokens, width)))
            .collect();
    }

    let left_col = (width - 2) / 2;
    let right_col = width.saturating_sub(left_col + 2);
    let mut lines = Vec::new();
    for pair in items.chunks(2) {
        let mut spans = cell(pair[0].0, pair[0].1, left_col);
        if let Some((source, tokens)) = pair.get(1) {
            let used: usize = spans.iter().map(|s| s.content.width()).sum();
            spans.push(Span::raw(" ".repeat(left_col.saturating_sub(used) + 2)));
            spans.extend(cell(*source, *tokens, right_col));
        }
        lines.push(Line::from(spans));
    }
    lines
}

/// Changed working-tree files with `+N −M` summary, per-file rows opening `/diff`, and
/// truncation notice when partial. Hidden when no diff snapshot or changes exist.
pub(super) fn changed_files_rows(
    rows: &mut PanelRows,
    panel: &SidePanel,
    max_rows: usize,
    width: usize,
    palette: Palette,
) {
    let Some(summary) = &panel.files else {
        return;
    };
    let count = summary.entries.len();
    let partial = summary.snapshot.truncated;
    if count == 0 && !partial {
        return;
    }

    let muted = Style::default().fg(palette.muted);
    let plus = if partial { "+" } else { "" };
    let mut totals = vec![Span::styled(format!("{count}{plus}"), muted)];
    if summary.total_added > 0 || summary.total_deleted > 0 {
        totals.push(Span::styled(" · ", muted));
        totals.push(Span::styled(
            format!("+{}", summary.total_added),
            Style::default().fg(palette.success),
        ));
        totals.push(Span::raw(" "));
        totals.push(Span::styled(
            format!("−{}", summary.total_deleted),
            Style::default().fg(palette.error),
        ));
    }
    let header = spread(vec![heading("Changed files", palette)], totals, width);
    if !rows.disclosure(
        Section::ChangedFiles,
        vec![header],
        panel.is_open(Section::ChangedFiles, true),
    ) {
        return;
    }
    for entry in summary.entries.iter().take(max_rows) {
        let mut right = Vec::new();
        if entry.added > 0 {
            right.push(Span::styled(
                format!("+{}", entry.added),
                Style::default().fg(palette.success),
            ));
        }
        if entry.deleted > 0 {
            if !right.is_empty() {
                right.push(Span::raw(" "));
            }
            right.push(Span::styled(
                format!("−{}", entry.deleted),
                Style::default().fg(palette.error),
            ));
        }
        let right_width: usize = right.iter().map(|s| s.content.width()).sum();
        let path_room = width.saturating_sub(2 + right_width + usize::from(right_width > 0));
        let clipped_path = clip_path_tail(&entry.path, path_room);
        let left_spans = vec![
            Span::styled(
                format!("{} ", entry.status),
                Style::default()
                    .fg(files::status_color(entry.status, palette))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(clipped_path, Style::default().fg(palette.foreground)),
        ];
        rows.push(
            spread(left_spans, right, width),
            Some(PanelAction::Open(Target::Diff(Some(entry.path.clone())))),
        );
    }

    if count > max_rows {
        let remaining = count - max_rows;
        rows.push(
            Line::styled(
                ui::clip_columns(&format!("+{remaining} more · /diff"), width),
                muted,
            ),
            Some(PanelAction::Open(Target::Diff(None))),
        );
    } else if partial {
        rows.push(
            Line::styled(ui::clip_columns("partial snapshot · /diff", width), muted),
            Some(PanelAction::Open(Target::Diff(None))),
        );
    }
}

/// Newest turns from the session with tool/duration stats, clicking to jump directly to a
/// turn or open the swimlane waterfall via `t timeline`. Hidden when no turns have run yet.
pub(super) fn recent_turns_rows(
    rows: &mut PanelRows,
    state: &UiState,
    open: bool,
    max_rows: usize,
    width: usize,
    palette: Palette,
) {
    let (total, turns) = timeline::recent_turns(state, max_rows);
    if turns.is_empty() {
        return;
    }
    let muted = Style::default().fg(palette.muted);
    let header = spread(
        vec![heading("Recent turns", palette)],
        vec![Span::styled(total.to_string(), muted)],
        width,
    );
    if !rows.disclosure(Section::Timeline, vec![header], open) {
        return;
    }
    for (index, turn) in turns.into_iter().enumerate() {
        let (marker, marker_color) = if turn.active {
            ("● ", palette.warning)
        } else if index == 0 {
            ("● ", palette.accent)
        } else {
            ("  ", palette.muted)
        };
        let stats_text = format_turn_stats(&turn);
        let right = if stats_text.is_empty() {
            Vec::new()
        } else {
            vec![Span::styled(stats_text, muted)]
        };
        let left = vec![
            Span::styled(marker, Style::default().fg(marker_color)),
            Span::styled(format!("#{} ", turn.turn_number), muted),
            Span::styled(turn.prompt, Style::default().fg(palette.foreground)),
        ];
        rows.push(
            spread(left, right, width),
            Some(PanelAction::Open(Target::Turn(turn.entry_id))),
        );
    }
    rows.push(
        Line::styled("t timeline", palette.keycap()),
        Some(PanelAction::OpenTimeline),
    );
}

fn format_turn_stats(turn: &timeline::TurnDigest) -> String {
    let mut parts = Vec::new();
    if turn.subagents > 0 {
        parts.push(format!("{} sub", turn.subagents));
    } else if turn.tool_calls > 0 {
        parts.push(format!("{}t", turn.tool_calls));
    }
    if turn.total_ms > 0 {
        parts.push(format_duration(turn.total_ms));
    } else if turn.active && parts.is_empty() {
        parts.push("running".to_owned());
    }
    parts.join(" · ")
}

/// Sanitize and tail-clip `path` to at most `max_cols` display columns, preserving the
/// filename suffix (`…/side_panel/files.rs`).
pub(super) fn clip_path_tail(path: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    let clean = sanitize_for_terminal(path).replace('\n', " ");
    if clean.width() <= max_cols {
        return clean;
    }
    if max_cols == 1 {
        return "…".to_owned();
    }
    let budget = max_cols - 1;
    let mut kept = Vec::new();
    let mut used = 0usize;
    for grapheme in clean.graphemes(true).rev() {
        let w = grapheme.width();
        if used + w > budget {
            break;
        }
        used += w;
        kept.push(grapheme);
    }
    kept.reverse();
    let mut out = String::with_capacity(max_cols);
    out.push('…');
    for grapheme in kept {
        out.push_str(grapheme);
    }
    out
}

/// Totals of the newest finished run in the transcript, when reported.
fn latest_run_totals(state: &UiState) -> Option<&crate::transcript::RunTotals> {
    state
        .transcript
        .entries()
        .iter()
        .rev()
        .find_map(|entry| entry.run_totals())
}
