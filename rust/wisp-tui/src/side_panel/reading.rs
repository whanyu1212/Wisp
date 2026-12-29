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

    if let Some((name, target)) = latest_failure(state, panel.is_open(Section::Checks, true)) {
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

    // Leave room for live work while multiple servers are connecting.
    let mut hidden_servers = 0_usize;
    if let Some(snapshot) = state.mcp.snapshot.as_ref() {
        let mut shown = 0;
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
            if !panel.overlay_open() && shown >= 2 {
                hidden_servers += 1;
                continue;
            }
            shown += 1;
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
        if hidden_servers > 0 {
            entries.push((
                Line::styled(format!("+{hidden_servers} more · /mcp"), muted),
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

    let count = entries.len() + hidden_servers.saturating_sub(1) + usize::from(approval.is_some());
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

fn latest_failure(state: &UiState, checks_open: bool) -> Option<(String, Target)> {
    use crate::tool_cards::{ProcessDisplayState, ToolStatus};

    let entry = state
        .transcript
        .entries()
        .iter()
        .rev()
        .take_while(|entry| entry.role != TranscriptRole::User)
        .find(|entry| entry.tool_card().is_some() || entry.process_card().is_some())?;
    if let Some(card) = entry.tool_card() {
        // Checks keeps this failure visible even after an unrelated tool finishes.
        if checks_open && card.check_outcome() == Some(crate::transcript::CheckOutcome::Failed) {
            return None;
        }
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

/// Context and performance have independent data sources and disclosure preferences.
pub(super) fn context_line(
    rows: &mut PanelRows,
    state: &UiState,
    panel: &SidePanel,
    width: usize,
    palette: Palette,
) {
    if let Some(split) = Split::of(state) {
        context_rows(rows, state, panel, &split, width, palette);
    }
    perf::performance_section(rows, state, panel, width, palette);
}

fn context_rows(
    rows: &mut PanelRows,
    state: &UiState,
    panel: &SidePanel,
    split: &Split<'_>,
    width: usize,
    palette: Palette,
) {
    let percent = split.percent(split.total);
    let prefix = if split.approximate { "~" } else { "" };
    let tokens = format!("{prefix}{}", compact_tokens_upper(split.total));
    let color = ui::context_fill_color(percent.map(|p| p / 100.0), palette);
    let muted = Style::default().fg(palette.muted);
    let mut summary = vec![Span::styled(
        percent.map_or_else(|| tokens.clone(), |pct| format!("{prefix}{pct:.0}%")),
        Style::default().fg(color),
    )];
    if let Some(cost) = crate::context_view::session_cost(state) {
        summary.push(Span::styled(format!(" · {cost}"), muted));
    }
    let header = spread(vec![heading("Context", palette)], summary, width);
    // An unset preference shows a compact preview. Explicitly folding the section
    // removes the preview and its action as well as the detailed breakdown.
    let preference = panel.sections.get(Section::Context.key()).copied();
    let expanded = rows.disclosure(Section::Context, vec![header], preference.unwrap_or(false));
    if preference == Some(false) || width == 0 {
        return;
    }
    let action = Some(PanelAction::Open(Target::Context));
    let metric = split
        .window
        .map(|window| format!("{tokens} / {}", compact_tokens_upper(window)));
    if !expanded {
        if let Some(metric) = metric.filter(|metric| metric.width() < width) {
            let bar_width = width.saturating_sub(metric.width() + 1);
            let bar = crate::context_split::bar(split, bar_width, palette);
            rows.push(
                spread(bar.spans, vec![Span::styled(metric, muted)], width),
                action,
            );
        }
        return;
    }
    rows.push(
        spread(
            vec![Span::styled(
                metric.unwrap_or(tokens),
                Style::default().fg(color),
            )],
            vec![Span::styled("/context", palette.keycap())],
            width,
        ),
        action,
    );
    if split.window.is_some() {
        rows.push(crate::context_split::bar(split, width, palette), None);
    }
    for line in legend_lines(split, width, palette) {
        rows.push(line, None);
    }

    let latest_duration_ms = latest_run_totals(state).and_then(|totals| totals.duration_ms);
    let right_text = latest_duration_ms.map(format_duration).unwrap_or_default();
    let spark_label = "turns ";
    let reserved = spark_label.width() + right_text.width() + usize::from(!right_text.is_empty());
    let max_spark_cols = width.saturating_sub(reserved).min(16);
    let turns = split
        .breakdown
        .map_or(&[][..], |breakdown| breakdown.turns.as_slice());
    let turn_tokens: Vec<u64> = turns[turns.len().saturating_sub(max_spark_cols)..]
        .iter()
        .map(|turn| turn.tokens)
        .collect();
    let spark_spans =
        crate::context_split::turn_sparkline_spans(&turn_tokens, max_spark_cols, palette);

    if !spark_spans.is_empty() || !right_text.is_empty() {
        let label = if spark_spans.is_empty() {
            "Last run"
        } else {
            spark_label
        };
        let mut left = vec![Span::styled(label, muted)];
        left.extend(spark_spans);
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

/// Show the current working-tree snapshot or a refresh notice. Only complete
/// snapshots with known line counts can claim an aggregate `+N −M`.
pub(super) fn changed_files_rows(
    rows: &mut PanelRows,
    panel: &SidePanel,
    git_diff: &GitDiff,
    max_rows: usize,
    width: usize,
    palette: Palette,
) {
    let muted = Style::default().fg(palette.muted);
    if git_diff.loading() && git_diff.snapshot.is_none() {
        // A refresh can retire a snapshot after a change of project or trust.
        // Its paths must no longer be visible or selectable.
        let line = spread(
            vec![heading("Changed files", palette)],
            vec![Span::styled("Refreshing…", muted)],
            width,
        );
        rows.push(line, None);
        return;
    }
    let Some(summary) = &panel.files else {
        return;
    };
    let count = summary.entries.len();
    let partial = summary.snapshot.truncated;
    if count == 0 && !partial {
        return;
    }

    let plus = if partial { "+" } else { "" };
    let mut totals = vec![Span::styled(format!("{count}{plus}"), muted)];
    if !partial && (summary.total_added > 0 || summary.total_deleted > 0) && summary.counts_complete
    {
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
    let shown = count.min(max_rows).min(MAX_CHANGED_FILE_ROWS);
    let files = &summary.entries[..shown];
    // Keep all the filenames visible before spending rows on their directories.
    let path_rows = files
        .iter()
        .filter(|entry| entry.path.contains('/'))
        .count();
    let stack_paths = shown + path_rows <= max_rows;
    let deleted_width = files
        .iter()
        .filter(|entry| entry.deleted > 0)
        .map(|entry| entry.deleted.to_string().len() + 1)
        .max()
        .unwrap_or_default();
    for entry in files {
        changed_file(rows, entry, stack_paths, deleted_width, width, palette);
    }

    if count > shown {
        let remaining = count - shown;
        let qualifier = if partial { " · partial" } else { "" };
        rows.push(
            Line::styled(
                ui::clip_columns(&format!("+{remaining} more{qualifier} · /diff"), width),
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

fn changed_file(
    rows: &mut PanelRows,
    entry: &ChangedFileEntry,
    stack_paths: bool,
    deleted_width: usize,
    width: usize,
    palette: Palette,
) {
    let mut counts = Vec::new();
    if entry.added > 0 {
        counts.push(Span::styled(format!("+{}", entry.added), palette.success));
    }
    if deleted_width > 0 && (entry.added > 0 || entry.deleted > 0) {
        if !counts.is_empty() {
            counts.push(Span::raw(" "));
        }
        let deleted = if entry.deleted == 0 {
            String::new()
        } else {
            format!("−{}", entry.deleted)
        };
        counts.push(Span::styled(
            format!("{deleted:>deleted_width$}"),
            palette.error,
        ));
    }

    let counts_width: usize = counts.iter().map(Span::width).sum();
    let path_room = width.saturating_sub(2 + counts_width + usize::from(counts_width > 0));
    let (parent, name) = entry.path.rsplit_once('/').unwrap_or(("", &entry.path));
    let path = clip_path_tail(if stack_paths { name } else { &entry.path }, path_room);
    let mut left = vec![Span::styled(
        format!("{} ", entry.status),
        Style::default()
            .fg(files::status_color(entry.status, palette))
            .bold(),
    )];
    let (directory, filename) = path.split_at(path.rfind('/').map_or(0, |index| index + 1));
    if !directory.is_empty() {
        left.push(Span::styled(directory.to_owned(), palette.muted));
    }
    left.push(Span::styled(filename.to_owned(), palette.foreground));
    rows.push(
        spread(left, counts, width),
        Some(PanelAction::Open(Target::Diff(Some(entry.path.clone())))),
    );
    if stack_paths && !parent.is_empty() {
        let directory = clip_path_tail(parent, width.saturating_sub(2));
        rows.continuation(Line::styled(format!("  {directory}"), palette.muted));
    }
}

/// Newest turns from the session with tool/duration stats, clicking to jump directly to a
/// turn or open the swimlane waterfall via `t timeline`. Hidden when no turns have run yet.
pub(super) fn recent_turns_rows(
    rows: &mut PanelRows,
    recent: (usize, Vec<timeline::TurnDigest>),
    open: bool,
    width: usize,
    palette: Palette,
) {
    let (total, turns) = recent;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reducer::git_diff::GitDiffFile;
    use wisp_protocol::events::{ContextAccountingMethod, ContextBudget, ContextEstimate};

    #[test]
    fn context_preview_opens_context_and_explicit_fold_hides_it() {
        let palette = Palette::default();
        let mut state = UiState::new("test".into(), None, None);
        state.context.budget = Some(ContextBudget {
            context_window: Some(200_000),
            reserve_tokens: 16_000,
            observed_tokens: None,
            observed_is_current: false,
            effective_tokens: None,
            accounting_method: ContextAccountingMethod::FullyEstimated,
            estimate: ContextEstimate {
                total_tokens: 60_000,
            },
        });
        let draw = |panel: &SidePanel| {
            let mut rows = PanelRows::new(palette);
            context_line(&mut rows, &state, panel, 34, palette);
            rows
        };
        let mut panel = SidePanel::default();
        let preview = draw(&panel);
        assert_eq!(preview.lines.len(), 2);
        assert!(preview.lines[0].to_string().ends_with("~30%"));
        assert!(preview.lines[1].to_string().contains('━'));
        assert!(preview.lines[1].to_string().ends_with("~60K / 200K"));
        assert_eq!(
            preview.actions[1].action,
            PanelAction::Open(Target::Context)
        );

        panel.set_open(Section::Context, true);
        let expanded = draw(&panel);
        assert!(expanded.lines[1].to_string().ends_with("/context"));
        assert!(
            expanded.lines[1..]
                .iter()
                .all(|line| !line.to_string().contains('%'))
        );
        panel.set_open(Section::Context, false);
        let folded = draw(&panel);
        assert_eq!(folded.lines.len(), 1);
        assert_eq!(folded.actions.len(), 1);
    }

    #[test]
    fn compact_and_stacked_paths_keep_one_target_and_align_counts() {
        let palette = Palette::default();
        let path = "crates/\x1b[1m\u{202e}界/lib.rs";
        let mut git_diff = GitDiff::default();
        git_diff.snapshot = Some(Arc::new(GitDiffSnapshot {
            generation: 1,
            head: "abc".into(),
            truncated: false,
            files: vec![
                GitDiffFile {
                    path: path.into(),
                    status: "modified".into(),
                    before: "old\n".repeat(12),
                    after: "new\n".into(),
                    ..Default::default()
                },
                GitDiffFile {
                    path: "src/lib.rs".into(),
                    status: "added".into(),
                    after: "new\n".into(),
                    ..Default::default()
                },
            ],
        }));
        let mut panel = SidePanel::default();
        panel.sync_files(&git_diff);
        let draw = |max_rows| {
            let mut rows = PanelRows::new(palette);
            changed_files_rows(&mut rows, &panel, &git_diff, max_rows, 34, palette);
            rows
        };
        for (max_rows, height) in [(2, 1), (4, 2)] {
            let rows = draw(max_rows);
            assert_eq!(rows.actions.len(), 3);
            assert_eq!(rows.actions[1].height, height);
            assert_eq!(
                rows.actions[1].action,
                PanelAction::Open(Target::Diff(Some(path.into())))
            );
            assert!(
                rows.lines
                    .iter()
                    .all(|line| line.width() <= 36
                        && !line.to_string().contains(['\x1b', '\u{202e}']))
            );
            let file = &rows.lines[1];
            assert!(
                file.spans
                    .iter()
                    .any(|s| s.content == "lib.rs" && s.style.fg == Some(palette.foreground))
            );
            assert!(
                rows.lines[height]
                    .styled_graphemes(Style::default())
                    .any(|g| g.symbol == "界" && g.style.fg == Some(palette.muted))
            );
            let plus_column = |line: &Line<'_>| line.to_string().split_once('+').unwrap().0.width();
            assert_eq!(plus_column(file), plus_column(&rows.lines[height + 1]));
        }
    }

    #[test]
    fn unknown_counts_suppress_totals_and_refresh_retires_paths() {
        let palette = Palette::default();
        let mut panel = SidePanel::default();
        let mut diff = GitDiff::default();
        diff.snapshot = Some(Arc::new(GitDiffSnapshot {
            generation: 1,
            head: "abc".into(),
            truncated: false,
            files: vec![
                GitDiffFile {
                    path: "known.rs".into(),
                    status: "added".into(),
                    after: "new\n".into(),
                    ..Default::default()
                },
                GitDiffFile {
                    path: "binary".into(),
                    status: "modified".into(),
                    notice: "Unavailable".into(),
                    ..Default::default()
                },
            ],
        }));
        let mut draw = |diff: &GitDiff| {
            panel.sync_files(diff);
            let mut rows = PanelRows::new(palette);
            changed_files_rows(&mut rows, &panel, diff, 5, 34, palette);
            rows
        };
        let known = draw(&diff);
        assert!(known.lines[0].to_string().ends_with('2'));
        assert!(known.lines[1].to_string().ends_with("+1"));
        assert!(!known.lines[2].to_string().contains(['+', '−']));

        diff.refresh();
        let refreshing = draw(&diff);
        assert_eq!(refreshing.lines.len(), 1);
        assert!(refreshing.lines[0].to_string().contains("Refreshing"));
        assert!(refreshing.actions.is_empty());
    }
}
