//! Live workspace dashboard sections for the `Session` side-panel tab:
//! attention warnings, context breakdown, changed files, recent turns, and
//! clickable health chips for MCP servers and skills.

use super::*;
use crate::context_split::compact_tokens_upper;
use crate::tool_cards::format_duration;
use unicode_segmentation::UnicodeSegmentation;
use wisp_protocol::events::ContextSource;

const MAX_CHANGED_FILE_ROWS: usize = 5;
const MAX_RECENT_TURNS: usize = 4;

/// Items that need attention, stated in words (`Disconnected · /mcp`), right-aligned.
/// Emits nothing when every server, skill catalog, and diff snapshot is healthy.
pub(super) fn attention_rows(
    rows: &mut PanelRows,
    state: &UiState,
    panel: &SidePanel,
    width: usize,
    palette: Palette,
) {
    let muted = Style::default().fg(palette.muted);
    let mut entries: Vec<(Line<'static>, PanelAction)> = Vec::new();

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
            let word = if count == 1 {
                "diagnostic"
            } else {
                "diagnostics"
            };
            entries.push((
                attention_spread(
                    vec![
                        Span::styled("▲ ", Style::default().fg(palette.warning)),
                        Span::raw("Skills"),
                    ],
                    &format!("{count} {word}"),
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

    if entries.is_empty() {
        return;
    }

    rows.section(
        Section::Attention,
        vec![Line::from(heading("Attention", palette))],
    );
    for (line, action) in entries {
        rows.push(line, Some(action));
    }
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

/// Context summary, segmented gauge, top-source breakdown legend, and compact turn
/// sparkline + throughput/duration telemetry. Hidden until context stats are known.
pub(super) fn context_line(
    rows: &mut PanelRows,
    state: &UiState,
    docked: bool,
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
    let metric = match (split.window, percent) {
        (Some(window), Some(pct)) => {
            let cap = compact_tokens_upper(window);
            format!(" · {prefix}{tokens} / {cap} ({pct:.0}%)")
        }
        (_, Some(pct)) => format!(" · {prefix}{tokens} · {pct:.0}%"),
        _ => format!(" · {prefix}{tokens}"),
    };
    let color = ui::context_fill_color(percent.map(|p| p / 100.0), palette);
    let muted = Style::default().fg(palette.muted);
    let right = if !docked {
        match crate::context_view::session_cost(state) {
            Some(cost) => vec![
                Span::styled(format!("{cost} · "), muted),
                Span::styled("/context", palette.keycap()),
            ],
            None => vec![Span::styled("/context", palette.keycap())],
        }
    } else {
        vec![Span::styled("/context", palette.keycap())]
    };
    rows.section(
        Section::Context,
        vec![spread(
            vec![
                heading("Context", palette),
                Span::styled(metric, Style::default().fg(color)),
            ],
            right,
            width,
        )],
    );
    rows.action(0, PanelAction::Open(Target::Context));
    if split.window.is_some() && width > 0 {
        rows.push(crate::context_split::bar(&split, width, palette), None);
    }

    if width > 0 {
        for line in legend_lines(&split, width, palette) {
            rows.push(line, None);
        }
    }

    let mut telemetry = Vec::new();
    if let Some(totals) = latest_run_totals(state) {
        if let (Some(tokens), Some(model_ms)) = (
            totals.output_tokens.filter(|tokens| *tokens > 0),
            totals.model_ms.filter(|ms| *ms > 0),
        ) {
            telemetry.push(format!(
                "{} tok/s",
                crate::transcript::tokens_per_second(tokens, model_ms)
            ));
        }
        if let Some(duration_ms) = totals.duration_ms {
            telemetry.push(format_duration(duration_ms));
        }
    }
    let right_text = telemetry.join(" · ");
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
    let mut left = vec![
        heading("Changed files", palette),
        Span::styled(format!(" · {count}{plus}"), muted),
    ];
    if summary.total_added > 0 || summary.total_deleted > 0 {
        left.push(Span::styled(" · ", muted));
        left.push(Span::styled(
            format!("+{}", summary.total_added),
            Style::default().fg(palette.success),
        ));
        left.push(Span::raw(" "));
        left.push(Span::styled(
            format!("−{}", summary.total_deleted),
            Style::default().fg(palette.error),
        ));
    }
    rows.section(
        Section::ChangedFiles,
        vec![spread(
            left,
            vec![Span::styled("/diff", palette.keycap())],
            width,
        )],
    );
    rows.action(0, PanelAction::Open(Target::Diff(None)));

    for entry in summary.entries.iter().take(MAX_CHANGED_FILE_ROWS) {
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

    if count > MAX_CHANGED_FILE_ROWS {
        let remaining = count - MAX_CHANGED_FILE_ROWS;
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
    width: usize,
    palette: Palette,
) {
    let (total, turns) = timeline::recent_turns(state, MAX_RECENT_TURNS);
    if turns.is_empty() {
        return;
    }
    let muted = Style::default().fg(palette.muted);
    rows.section(
        Section::Timeline,
        vec![spread(
            vec![
                heading("Turns", palette),
                Span::styled(format!(" · {total}"), muted),
            ],
            vec![Span::styled("t timeline", palette.keycap())],
            width,
        )],
    );
    rows.action(0, PanelAction::OpenTimeline);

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

/// Compact clickable status chips for MCP servers and skills. Empty inventories are
/// omitted; if neither is loaded or non-empty, the row disappears.
pub(super) fn inventory_summary(
    rows: &mut PanelRows,
    state: &UiState,
    width: usize,
    palette: Palette,
) {
    struct Chip {
        mark: &'static str,
        mark_color: ratatui::style::Color,
        label: String,
        target: Target,
    }

    let mut chips: Vec<Chip> = Vec::new();
    if let Some(snapshot) = state.mcp.snapshot.as_ref() {
        let count = snapshot.servers.len();
        if count > 0 {
            let has_error = snapshot.servers.iter().any(|server| {
                matches!(
                    server.status,
                    McpServerStatus::Disconnected | McpServerStatus::Unavailable
                )
            });
            let connecting = snapshot
                .servers
                .iter()
                .any(|server| server.status == McpServerStatus::Connecting);
            let mark_color = if has_error {
                palette.error
            } else if connecting {
                palette.muted
            } else {
                palette.success
            };
            chips.push(Chip {
                mark: "● ",
                mark_color,
                label: format!("{count} MCP"),
                target: Target::Mcp,
            });
        }
    }
    if let Some(catalog) = state.skills.snapshot.as_ref() {
        let count = catalog.entries.len();
        if count > 0 {
            let word = if count == 1 { "skill" } else { "skills" };
            let diag = catalog.diagnostics.len();
            let (mark, mark_color, label) = if diag > 0 {
                (
                    "▲ ",
                    palette.warning,
                    format!("{count} {word} ({diag} warn)"),
                )
            } else {
                ("● ", palette.accent, format!("{count} {word}"))
            };
            chips.push(Chip {
                mark,
                mark_color,
                label,
                target: Target::Skills,
            });
        }
    }
    if chips.is_empty() || width < 4 {
        return;
    }

    let chip_bg = palette.shows_bands().then_some(palette.panel);
    let mut chip_text_style = Style::default().fg(palette.foreground);
    if let Some(bg) = chip_bg {
        chip_text_style = chip_text_style.bg(bg);
    }

    let sep = "  ";
    let mut spans = Vec::new();
    let mut hits: Vec<(u16, u16, PanelAction)> = Vec::new();
    let mut col = 0usize;

    for (index, chip) in chips.into_iter().enumerate() {
        let min_chip_width = 2 + chip.mark.width();
        if index > 0 {
            if col + sep.width() + min_chip_width > width {
                break;
            }
            spans.push(Span::raw(sep));
            col += sep.width();
        }
        let room = width.saturating_sub(col);
        if room < min_chip_width {
            break;
        }
        let mark_width = chip.mark.width();
        // Reserve 1 space padding left + right when inside a panel band, keeping total <= room.
        let inner_room = room.saturating_sub(2 + mark_width);
        let clipped_label = if inner_room > 0 {
            ui::clip_columns(&chip.label, inner_room)
        } else {
            String::new()
        };
        let mut mark_style = Style::default().fg(chip.mark_color);
        if let Some(bg) = chip_bg {
            mark_style = mark_style.bg(bg);
        }

        let start = u16::try_from(col).unwrap_or(u16::MAX);
        let pad_left = Span::styled(" ", chip_text_style);
        let mark_span = Span::styled(chip.mark, mark_style);
        let text_span = Span::styled(clipped_label, chip_text_style);
        let pad_right = Span::styled(" ", chip_text_style);
        let chip_width = pad_left.content.width()
            + mark_span.content.width()
            + text_span.content.width()
            + pad_right.content.width();
        spans.push(pad_left);
        spans.push(mark_span);
        spans.push(text_span);
        spans.push(pad_right);
        col += chip_width;
        let end = u16::try_from(col).unwrap_or(u16::MAX);
        hits.push((start, end, PanelAction::Open(chip.target)));
    }

    if spans.is_empty() {
        return;
    }
    rows.section(Section::Inventory, vec![Line::from(spans)]);
    for (start, end, action) in hits {
        rows.action_range(0, start, end, action);
    }
}
