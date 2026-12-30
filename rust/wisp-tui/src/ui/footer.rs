//! The composer's single status row. Reserve space for decisions and permission
//! scope before fitting model identity, context and whole keyboard hints.
use super::{FooterFocus, FooterNotice, sanitize_for_terminal};
use crate::{
    context_view,
    keybindings::Bindings,
    reducer::{AgentMode, UiState, ViewStatus},
    side_panel::{Section, SidePanel},
    theme::Palette,
    transcript_view::{TranscriptViewport, Verbosity},
};
use ratatui::{
    Frame,
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::Paragraph,
};
use unicode_width::UnicodeWidthStr;
use wisp_protocol::{commands::PermissionMode, events::McpServerStatus};

fn notice_text(
    text: &str,
    notice: Option<FooterNotice<'_>>,
    width: usize,
    palette: Palette,
) -> (Span<'static>, bool) {
    if width == 0 {
        return (Span::default(), false);
    }
    let clean = sanitize_for_terminal(text);
    let ticker = notice.filter(|_| clean.width() > width);
    let shown = match ticker {
        Some(n) => super::notice_ticker_window(&clean, width, n.shown_for),
        None => super::clip_columns(&clean, width),
    };
    (
        Span::styled(shown, Style::default().fg(palette.warning)),
        ticker.is_some(),
    )
}

/// Append a whole module, including its separator, or leave the line untouched.
fn append(line: &mut Line<'static>, item: impl Into<Line<'static>>, budget: usize) {
    let item = item.into();
    let gap = if line.width() == 0 { 0 } else { 1 };
    if item.width() != 0 && line.width() + gap + item.width() <= budget {
        if gap != 0 {
            line.push_span(" ");
        }
        line.spans.extend(item.spans.into_iter().map(|mut span| {
            span.style = item.style.patch(span.style);
            span
        }));
    }
}

fn scope(state: &UiState, palette: Palette, label_budget: usize, width: usize) -> Line<'static> {
    let mut line = Line::default();
    let plan = state.mode_confirmed && state.mode == AgentMode::Plan;
    if let Some(snapshot) = &state.permissions.snapshot {
        let saved = snapshot.saved_mode == Some(snapshot.mode) && !snapshot.session_only_yolo;
        let (full, short, color) = match (snapshot.mode, saved) {
            (PermissionMode::AutoCommands, false) => {
                ("Auto (commands, session)", "cmds/session", palette.warning)
            }
            (PermissionMode::Auto, false) => {
                ("Auto (edits, session)", "edits/session", palette.warning)
            }
            (PermissionMode::AutoCommands, true) => {
                ("Auto (commands)", "auto cmds", palette.warning)
            }
            (PermissionMode::Auto, true) => ("Auto (edits)", "auto edits", palette.warning),
            (PermissionMode::Yolo, false) => ("YOLO (session)", "YOLO/session", palette.error),
            (PermissionMode::Yolo, true) => ("YOLO", "YOLO", palette.error),
            (PermissionMode::Ask, _) => ("Ask", "Ask", palette.muted),
        };
        let available = label_budget.saturating_sub(if plan { " plan".width() } else { 0 });
        let label = if full.width() <= available {
            full
        } else {
            short
        };
        line.push_span(Span::styled(label, Style::default().fg(color).bold()));
    }
    if plan {
        // Fit the compact scope and Plan before optional context.
        append(
            &mut line,
            Span::styled("plan", Style::default().fg(palette.warning).bold()),
            width,
        );
    }
    line
}

fn model(state: &UiState, palette: Palette, room: usize) -> Line<'static> {
    let mut spans = super::footer_model(state);
    if spans.is_empty() || room < 5 {
        return Line::default();
    }
    if spans.iter().map(Span::width).sum::<usize>() > room {
        // Never present an old selection as the model that will run next.
        let suffix = if state.model_selection_stale {
            " (last confirmed)"
        } else {
            ""
        };
        if room < suffix.width() + 3 {
            return Line::default();
        }
        let name = super::clip_columns(&spans[0].content, room - suffix.width());
        spans = vec![Span::raw(format!("{name}{suffix}"))];
    }
    Line::from(spans).style(Style::default().fg(palette.footer_text()))
}

fn context(state: &UiState, reading: String, palette: Palette, room: usize) -> Line<'static> {
    if reading.width() > room {
        return Line::default();
    }
    let fill = context_view::fill(state);
    if fill.is_some_and(|f| f >= super::CONTEXT_WARNING_FILL) {
        let marker = if reading.width() + 2 <= room {
            "! "
        } else {
            ""
        };
        Line::styled(
            format!("{marker}{reading}"),
            Style::default()
                .fg(super::context_fill_color(fill, palette))
                .bold(),
        )
    } else {
        Line::styled(reading, Style::default().fg(palette.footer_text()))
    }
}

fn attention(state: &UiState, palette: Palette) -> Line<'static> {
    let decision = palette.footer_segment(palette.warning).bold();
    match state.view_status {
        ViewStatus::WaitingForApproval => Line::styled("approval", decision),
        ViewStatus::WaitingForTrust => Line::styled("trust", decision),
        ViewStatus::Error => Line::styled("✗ error", palette.footer_chip(palette.error).bold()),
        _ if state.configuration_active() => {
            Line::styled("configuring", palette.footer_chip(palette.primary))
        }
        _ if state.cancel_requested => {
            Line::styled("stopping", palette.footer_chip(palette.warning))
        }
        ViewStatus::Idle | ViewStatus::Running => Line::default(),
    }
}

fn workspace(state: &UiState, palette: Palette, room: usize) -> Line<'static> {
    let mut branch = Line::default();
    let style = Style::default().fg(palette.footer_text());
    if let Some(name) = state.git_branch.as_deref().filter(|s| !s.is_empty()) {
        let prefix = "⑂ ";
        let width = room
            .saturating_sub(prefix.width())
            .min(super::BRANCH_MAX_COLUMNS);
        if width >= 4 {
            let label = super::clip_columns(&sanitize_for_terminal(name), width);
            branch.push_span(Span::styled(format!("{prefix}{label}"), style));
        }
    }
    let mut line = Line::default();
    if let Some(path) = state.workspace_cwd.as_deref().filter(|s| !s.is_empty()) {
        let path = super::display_workspace(&sanitize_for_terminal(path));
        let budget = beside(room, &branch);
        let folder = if path.width() <= budget {
            &path
        } else {
            path.rsplit('/')
                .find(|part| !part.is_empty())
                .unwrap_or(&path)
        };
        append(&mut line, Span::styled(folder.to_owned(), style), budget);
    }
    append(&mut line, branch, room);
    line
}

/// Keep one separating cell beside a nonempty group.
fn beside(room: usize, group: &Line<'_>) -> usize {
    let used = group.width();
    room.saturating_sub(used + usize::from(used > 0))
}

/// Smallest available action and its separator. An approval without a request
/// has no choice shortcuts yet.
fn minimum_action_space(state: &UiState) -> usize {
    match state.view_status {
        ViewStatus::WaitingForTrust => "n deny".width() + 1,
        ViewStatus::WaitingForApproval if state.pending_approval.is_some() => "n deny".width() + 1,
        _ if super::run_in_status_line(state) && !state.cancel_requested => "Esc".width() + 1,
        _ => 0,
    }
}

fn append_details(
    left: &mut Line<'static>,
    state: &UiState,
    palette: Palette,
    verbosity: Verbosity,
    budget: usize,
    mcp_visible: bool,
) {
    if !mcp_visible && let Some(snapshot) = &state.mcp.snapshot {
        let offline = snapshot
            .servers
            .iter()
            .filter(|server| {
                matches!(
                    server.status,
                    McpServerStatus::Disconnected | McpServerStatus::Unavailable
                )
            })
            .count();
        if offline > 0 {
            append(
                left,
                Span::styled(
                    format!("{offline} MCP off"),
                    Style::default().fg(palette.error).bold(),
                ),
                budget,
            );
        }
    }
    if beside(budget, left) >= 24 {
        let spare = beside(budget, left);
        append(left, workspace(state, palette, spare), budget);
    }
    if verbosity != Verbosity::default() {
        append(
            left,
            Span::styled(
                format!("verbosity: {}", verbosity.name()),
                Style::default().fg(palette.muted),
            ),
            budget,
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render(
    frame: &mut Frame<'_>,
    area: Rect,
    composer: Option<Rect>,
    notice: Option<FooterNotice<'_>>,
    state: &UiState,
    viewport: &TranscriptViewport,
    palette: Palette,
    bindings: &Bindings,
    jump_painted: bool,
    focus: FooterFocus,
    docked_panel: Option<&SidePanel>,
    verbosity: Verbosity,
) -> bool {
    let width = usize::from(area.width);
    let status = attention(state, palette);
    let room = beside(width, &status);
    let docked = docked_panel.is_some();
    // Pressure stays visible even when the side panel already shows the reading.
    let reading = if docked_panel.is_some_and(|panel| panel.section_visible(Section::Context))
        && context_view::fill(state).is_some_and(|f| f < super::CONTEXT_WARNING_FILL)
    {
        String::new()
    } else {
        context_view::indicator(state)
    };
    // Expanding a label or adding context decoration must not displace deny or Esc.
    let minimum_action = minimum_action_space(state);
    let permissions = scope(
        state,
        palette,
        room.saturating_sub(reading.width() + 1 + minimum_action),
        width,
    );
    // The decision panel already names the request. Keep its deny shortcut
    // available even when the footer cannot repeat the status as well.
    let status = if super::decision_pending(state) && beside(room, &permissions) < minimum_action {
        Line::default()
    } else {
        status
    };
    let room = beside(beside(width, &status), &permissions);
    // Keep transcript anchors and hit targets stable when a notice comes and goes.
    // An unpadded composer or a decision uses the spare cells beside the scope.
    let mut scrolls = false;
    let warning = state
        .context
        .compaction_notice
        .as_deref()
        .filter(|_| state.context.compaction_notice_is_warning);
    if let Some(text) = notice.map(|n| n.text).or(warning).filter(|s| !s.is_empty()) {
        if let Some(draft) = composer {
            let (span, ticker) =
                notice_text(text, notice, super::composer_hint_room(draft), palette);
            super::render_composer_hint(frame, draft, draft.bottom() - 1, Line::from(span));
            scrolls = ticker;
        } else {
            let mut line = permissions;
            append(&mut line, status, width);
            let available = beside(width, &line);
            // Leave a readable ticker window and keep the current decision's shortcuts.
            let keys = if super::decision_pending(state) {
                const NOTICE_COLUMNS: usize = 12;
                let hint_room = available
                    .saturating_sub(NOTICE_COLUMNS + 1)
                    .max(minimum_action.saturating_sub(1))
                    .min(available);
                Line::from(super::footer_keys(
                    state, bindings, focus, docked, hint_room, palette,
                ))
            } else {
                Line::default()
            };
            let (span, ticker) = notice_text(text, notice, beside(available, &keys), palette);
            append(&mut line, span, width);
            append(&mut line, keys, width);
            frame.render_widget(Paragraph::new(line), area);
            return ticker;
        }
    }
    let ctx = context(state, reading, palette, room.saturating_sub(minimum_action));
    let room = beside(room, &ctx);
    // Expand Esc only when there is still space for a model name.
    let reserve = if super::run_in_status_line(state)
        && !state.cancel_requested
        && room >= "Esc interrupt".width() + 6
    {
        "Esc interrupt".width() + 1
    } else {
        minimum_action
    };
    let mut left = model(state, palette, room.saturating_sub(reserve));
    let content_width = beside(width, &permissions);
    append(&mut left, status, content_width);
    let muted = Style::default().fg(palette.muted);
    let left_room = beside(content_width, &ctx);
    if let Some(marker) = super::scroll_marker(state, viewport, jump_painted) {
        append(
            &mut left,
            Span::styled(marker, muted),
            left_room.saturating_sub(reserve),
        );
    }
    let hint_room = left_room.saturating_sub(left.width() + 1);
    let keys = Line::from(super::footer_keys(
        state, bindings, focus, docked, hint_room, palette,
    ));
    // During refresh or after an error, the heading shows refresh status instead.
    let mcp_visible = !state.mcp.loading()
        && state.mcp.error.is_none()
        && docked_panel.is_some_and(|panel| panel.section_visible(Section::Mcp));
    append_details(
        &mut left,
        state,
        palette,
        verbosity,
        beside(left_room, &keys),
        mcp_visible,
    );
    let mut right = Line::default();
    append(&mut right, ctx, content_width);
    if !docked
        && width >= 100
        && state.view_status == ViewStatus::Idle
        && let Some(cost) = context_view::session_cost(state)
    {
        append(
            &mut right,
            Span::styled(cost, muted),
            content_width.saturating_sub(left.width() + keys.width() + 2),
        );
    }
    append(&mut right, keys, beside(content_width, &left));
    append(&mut right, permissions, width);
    let gap = width.saturating_sub(left.width() + right.width());
    left.push_span(" ".repeat(gap));
    left.spans.extend(right.spans);
    frame.render_widget(Paragraph::new(left), area);
    scrolls
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color_depth::ColorDepth;
    use crate::theme::{self, contrast_ratio};
    use ratatui::{Terminal, backend::TestBackend, style::Color};
    use wisp_protocol::events::PermissionState;

    #[test]
    fn branch_precedes_optional_verbosity() {
        let mut state = UiState::new("fake".into(), None, None);
        state.workspace_cwd = Some("/projects/demo-app".into());
        state.git_branch = Some("feat/retry-limit".into());
        let mut line = Line::from("model Ask");
        append_details(
            &mut line,
            &state,
            Palette::default(),
            Verbosity::Medium,
            39,
            false,
        );
        let row = line.to_string();
        assert!(
            row.contains("demo-app") && row.ends_with("feat/retry-limit"),
            "{row}"
        );
    }

    #[test]
    fn docked_notice_keeps_scope() {
        let mut state = UiState::new("fake".into(), Some("long-model".repeat(8)), None);
        state.mode = AgentMode::Plan;
        state.mode_confirmed = true;
        state.view_status = ViewStatus::Error;
        state.permissions.snapshot = Some(
            PermissionState {
                mode: PermissionMode::AutoCommands,
                saved_mode: Some(PermissionMode::Ask),
                project_path: None,
                session_only_yolo: false,
                command_allow_rules: Vec::new(),
            }
            .into(),
        );
        let mut terminal = Terminal::new(TestBackend::new(100, 1)).unwrap();
        terminal
            .draw(|frame| {
                assert!(render(
                    frame,
                    Rect::new(2, 0, 58, 1),
                    None,
                    Some(FooterNotice {
                        text: "Credentials expired. Reconnect the provider to continue.",
                        shown_for: std::time::Duration::ZERO,
                    }),
                    &state,
                    &TranscriptViewport::default(),
                    Palette::default(),
                    &Bindings::default(),
                    false,
                    FooterFocus::Composer { menu: false },
                    Some(&SidePanel::default()),
                    Verbosity::Medium,
                ));
            })
            .unwrap();
        let row = terminal.backend().to_string();
        for part in ["Auto (commands, session)", "plan", "Cred", "✗ error"] {
            assert!(row.contains(part), "{row}");
        }
    }

    #[test]
    fn plain_identity_reads_across_themes() {
        let state = UiState::new("fake".into(), Some("demo-model".into()), None);
        for theme in theme::themes() {
            for (depth, no_color) in [
                (ColorDepth::TrueColor, false),
                (ColorDepth::Ansi256, false),
                (ColorDepth::Ansi16, false),
                (ColorDepth::TrueColor, true),
            ] {
                let palette = theme.palette(no_color).for_depth(depth);
                let mut terminal = Terminal::new(TestBackend::new(80, 1)).unwrap();
                terminal
                    .draw(|frame| {
                        render(
                            frame,
                            frame.area(),
                            None,
                            None,
                            &state,
                            &TranscriptViewport::default(),
                            palette,
                            &Bindings::default(),
                            false,
                            FooterFocus::Composer { menu: false },
                            None,
                            Verbosity::default(),
                        );
                    })
                    .unwrap();
                let buffer = terminal.backend().buffer();
                let row = terminal.backend().to_string();
                assert!(
                    row.contains("demo-model") && row.contains("ctx ~?"),
                    "{row}"
                );
                let model = &buffer[(0, 0)];
                assert_eq!(model.symbol(), "d");
                assert_eq!(model.bg, Color::Reset);
                assert_eq!(model.fg, palette.footer_text());
                if palette.shows_bands() {
                    assert!(
                        contrast_ratio(model.fg, palette.background) >= 4.5,
                        "{model:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn stale_model_keeps_qualifier() {
        let mut state = UiState::new(
            "fake".into(),
            Some("model-界".repeat(10)),
            Some("high".into()),
        );
        state.model_selection_stale = true;
        for width in 1..120 {
            let line = model(&state, Palette::default(), width);
            assert!(line.width() <= width);
            assert!(line.width() == 0 || line.to_string().contains("(last confirmed)"));
        }
    }
}
