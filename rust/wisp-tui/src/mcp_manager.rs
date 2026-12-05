//! `/mcp` TUI dialog adapter and renderer over [`wisp_client::mcp_manager::McpManager`].

use crate::{
    dialog::{self, Dialog, Hint},
    discovery_view::{DiscoveryAction, ReportView},
    reducer::UiState,
    session_picker::terminal_row,
    theme::Palette,
    ui::{choice_line, sanitize_for_terminal},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::Style,
    text::{Line, Span},
    widgets::Paragraph,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use wisp_client::mcp_manager::{
    McpAction, McpAsk, McpConfirm, McpConfirmKind, McpEnvStep, McpFlow, McpManager, launch_rows,
    sanitize_detail, server_detail, servers_of, sign_in_detail,
};
use wisp_protocol::events::{McpServerLaunch, McpServerSnapshot, McpServerStatus, McpSignIn};

pub(crate) use wisp_client::mcp_manager::{
    header_forward_row, parse_header_template, shell_display, url_host,
};

/// Shown instead of a confirmation's details when they do not all fit.
const ENLARGE_HINT: &str = "Make the terminal larger to see everything before confirming.";

#[derive(Default)]
pub(crate) struct McpView {
    manager: McpManager,
    detail: ReportView,
}

fn into_discovery(action: McpAction) -> DiscoveryAction {
    match action {
        McpAction::None => DiscoveryAction::None,
        McpAction::Close => DiscoveryAction::Close,
        McpAction::Dispatch(action) => DiscoveryAction::Refresh(action),
        McpAction::DispatchAndClose(action) => DiscoveryAction::CloseAndDispatch(action),
    }
}

impl McpView {
    /// Open directly on a confirmation prompt for a plugin-bundled MCP server.
    pub fn confirm_plugin_mcp(
        plugin_id: String,
        server_name: String,
        launch: McpServerLaunch,
    ) -> Self {
        Self {
            manager: McpManager::confirm_plugin_mcp(plugin_id, server_name, launch),
            detail: ReportView::default(),
        }
    }

    /// Whether the view shows a docked panel instead of the server list.
    pub fn docked(&self) -> bool {
        self.manager.is_flow_active()
    }

    /// Whether `key` would act on a painted choice.
    pub fn key_activates(&self, key: KeyEvent) -> bool {
        if self.manager.is_typing_secret() {
            key.code == KeyCode::Enter
        } else if self.manager.is_awaiting_choice() {
            matches!(key.code, KeyCode::Enter | KeyCode::Char('1' | '2'))
        } else {
            matches!(key.code, KeyCode::Char('d' | 'e' | 'h' | 'l' | 'o'))
        }
    }

    pub fn invalidate(&mut self) {
        self.manager.invalidate();
    }

    /// Move past a finished snippet preview. Called before the view is measured
    /// and drawn, so the panel's height matches the step it shows.
    pub fn advance(&mut self, state: &UiState) {
        self.manager.advance(state);
    }

    pub fn handle_key(&mut self, key: KeyEvent, state: &UiState) -> DiscoveryAction {
        self.manager.advance(state);
        if key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL {
            return DiscoveryAction::Close;
        }
        if key.code == KeyCode::Esc {
            return into_discovery(self.manager.escape(state));
        }
        if self.manager.is_flow_active() {
            if self.manager.is_typing_secret() {
                match key.code {
                    KeyCode::Backspace => {
                        self.manager.backspace_secret();
                    }
                    KeyCode::Enter => {
                        self.manager.submit_secret();
                    }
                    KeyCode::Char(character)
                        if matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT) =>
                    {
                        self.manager.push_secret_char(character);
                    }
                    _ => {}
                }
                return DiscoveryAction::None;
            }
            if self.manager.is_awaiting_choice() {
                return match key.code {
                    KeyCode::Up => {
                        self.manager.step_choice(false);
                        DiscoveryAction::None
                    }
                    KeyCode::Down => {
                        self.manager.step_choice(true);
                        DiscoveryAction::None
                    }
                    KeyCode::Enter => into_discovery(self.manager.confirm_choice()),
                    KeyCode::Char('1') => into_discovery(self.manager.choose_index(0)),
                    KeyCode::Char('2') => into_discovery(self.manager.choose_index(1)),
                    _ => DiscoveryAction::None,
                };
            }
            return DiscoveryAction::None;
        }
        if key.modifiers != KeyModifiers::NONE {
            return DiscoveryAction::None;
        }
        match key.code {
            KeyCode::Char('r') => into_discovery(self.manager.refresh()),
            KeyCode::Char('c') => into_discovery(self.manager.reconnect()),
            KeyCode::Char('a') => {
                self.manager.begin_add(state);
                DiscoveryAction::None
            }
            KeyCode::Char('l') => into_discovery(self.manager.sign_in(state)),
            KeyCode::Char('o') => into_discovery(self.manager.sign_out(state)),
            KeyCode::Char('h') => {
                self.manager.begin_mark_read_only(state);
                DiscoveryAction::None
            }
            KeyCode::Char('d') => {
                self.manager.begin_remove(state);
                DiscoveryAction::None
            }
            KeyCode::Char('e') => into_discovery(self.manager.toggle_enabled(state)),
            code @ (KeyCode::Up | KeyCode::Down) => {
                if self.manager.move_selection(code == KeyCode::Down, state) {
                    self.detail = ReportView::default();
                }
                DiscoveryAction::None
            }
            code => {
                self.detail.scroll(code);
                DiscoveryAction::None
            }
        }
    }

    /// Show why the last request was not sent. A snippet that was not sent for
    /// reading returns to the paste step instead of waiting for a reply.
    pub fn request_rejected(&mut self, notice: &str) {
        self.manager.request_rejected(notice);
    }

    /// Take a pasted snippet, or paste into the value being typed.
    pub fn handle_paste(&mut self, text: &str, state: &UiState) -> DiscoveryAction {
        into_discovery(self.manager.handle_paste(text, state))
    }

    /// Rows the docked panel needs when it is `width` columns wide, borders
    /// included. A confirmation asks for every wrapped detail row, so a long
    /// command is shown whole whenever the terminal has room.
    pub fn panel_height(&self, width: u16) -> u16 {
        match self.manager.flow() {
            None => 0,
            Some(McpFlow::Paste | McpFlow::Previewing | McpFlow::Env(_)) => 7,
            Some(McpFlow::Confirm(confirm)) => {
                let rows = confirm_details(&confirm.kind, panel_width(width)).len();
                let footnote = if confirm.kind.footnote().is_some() {
                    2
                } else {
                    0
                };
                // Borders, footer, details and a gap, two choices, then the footnote.
                u16::try_from(3 + rows + usize::from(rows > 0) + 2 + footnote).unwrap_or(u16::MAX)
            }
        }
    }

    pub fn render(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        state: &UiState,
        palette: Palette,
    ) -> dialog::Controls {
        let notice = self.manager.notice().map(str::to_owned);
        match self.manager.flow() {
            None => self.render_browse(frame, area, state, palette),
            Some(McpFlow::Paste) => render_paste(frame, area, false, notice.as_deref(), palette),
            Some(McpFlow::Previewing) => {
                render_paste(frame, area, true, notice.as_deref(), palette)
            }
            Some(McpFlow::Env(step)) => {
                let (controls, painted) = render_env(frame, area, step, palette);
                self.manager.mark_flow_painted(painted);
                controls
            }
            Some(McpFlow::Confirm(confirm)) => {
                let (controls, painted) = render_confirm(frame, area, confirm, palette);
                self.manager.mark_flow_painted(painted);
                controls
            }
        }
    }

    fn render_browse(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        state: &UiState,
        palette: Palette,
    ) -> dialog::Controls {
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let hints = match &state.mcp_sign_in {
            Some(sign_in) if !sign_in.cancel_requested => vec![Hint {
                label: "Esc",
                description: "cancel sign-in",
                key: key(KeyCode::Esc),
            }],
            Some(_) => vec![Hint {
                label: "Esc",
                description: "close",
                key: key(KeyCode::Esc),
            }],
            None => {
                let mut hints = vec![
                    Hint {
                        label: "a",
                        description: "add",
                        key: key(KeyCode::Char('a')),
                    },
                    Hint {
                        label: "e",
                        description: "on/off",
                        key: key(KeyCode::Char('e')),
                    },
                ];
                if area.width >= 54 {
                    hints.extend([
                        Hint {
                            label: "d",
                            description: "remove",
                            key: key(KeyCode::Char('d')),
                        },
                        Hint {
                            label: "r",
                            description: "refresh",
                            key: key(KeyCode::Char('r')),
                        },
                    ]);
                }
                hints.push(Hint {
                    label: "Esc",
                    description: "close",
                    key: key(KeyCode::Esc),
                });
                if area.width >= 68 {
                    hints.extend([
                        Hint {
                            label: "l",
                            description: "sign in",
                            key: key(KeyCode::Char('l')),
                        },
                        Hint {
                            label: "o",
                            description: "sign out",
                            key: key(KeyCode::Char('o')),
                        },
                        Hint {
                            label: "c",
                            description: "reconnect",
                            key: key(KeyCode::Char('c')),
                        },
                    ]);
                }
                hints
            }
        };
        let layout = Dialog {
            title: "MCP servers",
            tabs: &[],
            filter: None,
            hints: &hints,
        }
        .render(frame, area, palette);
        let inner = layout.body;
        self.manager.mark_browse_rendered(None);
        if inner.width == 0 || inner.height == 0 {
            return layout.controls;
        }
        let width = usize::from(inner.width);
        let mut status: Vec<Line<'static>> = Vec::new();
        if state.mcp.loading() {
            status.push(Line::styled(
                terminal_row("Updating MCP servers…", width),
                Style::default().fg(palette.muted),
            ));
        }
        if let Some(error) = &state.mcp.error {
            status.push(Line::styled(
                terminal_row(&format!("Error: {error}"), width),
                Style::default().fg(palette.warning),
            ));
        }
        if let Some(notice) = self.manager.notice() {
            status.push(Line::styled(
                terminal_row(notice, width),
                Style::default().fg(palette.warning),
            ));
        }
        if let Some(sign_in) = &state.mcp_sign_in {
            status.push(sign_in_status(sign_in, width, palette));
        }
        let servers = servers_of(state);
        if state.mcp.snapshot.is_none() {
            status.push(Line::raw(terminal_row("MCP status unavailable.", width)));
            frame.render_widget(Paragraph::new(status), inner);
            return layout.controls;
        }
        let Some(selected) = self.manager.select_visible_server(servers) else {
            status.push(Line::raw(terminal_row(
                "No MCP servers configured. Press a to add one.",
                width,
            )));
            frame.render_widget(Paragraph::new(status), inner);
            return layout.controls;
        };

        let available = usize::from(inner.height).saturating_sub(status.len());
        let list_rows = servers.len().min((available / 2).max(1)).min(available);
        let [header, list, detail] = Layout::vertical([
            Constraint::Length(u16::try_from(status.len()).unwrap_or(u16::MAX)),
            Constraint::Length(u16::try_from(list_rows).unwrap_or(u16::MAX)),
            Constraint::Min(0),
        ])
        .areas(inner);
        frame.render_widget(Paragraph::new(status), header);

        // Keep the selected row in view.
        let first = selected.saturating_sub(list_rows.saturating_sub(1));
        let rows: Vec<Line<'static>> = servers
            .iter()
            .enumerate()
            .skip(first)
            .take(list_rows)
            .map(|(index, server)| server_row(server, index == selected, width, palette))
            .collect();
        frame.render_widget(Paragraph::new(rows), list);
        if list.height > 0 {
            self.manager
                .mark_browse_rendered(self.manager.selected().map(str::to_owned));
        }
        if detail.height > 1 {
            let [_, body] =
                Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(detail);
            // While a sign-in waits, its page's address takes the details, where a
            // long one wraps whole and scrolls instead of crowding out the list.
            let rows = match &state.mcp_sign_in {
                Some(sign_in) => sign_in_detail(sign_in),
                None => server_detail(&servers[selected]),
            };
            self.detail.render(frame, body, &rows);
        }
        layout.controls
    }
}

/// The status row of a sign-in in progress.
fn sign_in_status(
    sign_in: &crate::reducer::McpSignInState,
    width: usize,
    palette: Palette,
) -> Line<'static> {
    let text = if sign_in.cancel_requested {
        format!("Cancelling sign-in to {}…", sign_in.name)
    } else {
        format!("Signing in to {}: finish in your browser.", sign_in.name)
    };
    Line::styled(
        terminal_row(&text, width),
        Style::default().fg(palette.primary),
    )
}

fn server_row(
    server: &McpServerSnapshot,
    selected: bool,
    width: usize,
    palette: Palette,
) -> Line<'static> {
    let mut state = server.status.as_str().to_owned();
    // The sign-in note comes before the tool counts: a narrow panel cuts the end of
    // the row, and the note is something to act on.
    match server.sign_in {
        Some(McpSignIn::Required) => state.push_str(" · sign in required"),
        Some(McpSignIn::SignedIn) => state.push_str(" · signed in"),
        _ => {}
    }
    if matches!(
        server.status,
        McpServerStatus::Connected | McpServerStatus::Disconnected
    ) {
        state.push_str(&format!(" · {} tools", server.tool_names.len()));
        if !server.tool_names.is_empty() {
            state.push_str(&format!(
                ", {} read-only",
                server.read_only_tool_names.len()
            ));
        }
    }
    let text = terminal_row(
        &format!("{}  {state}", server.name),
        width.saturating_sub(2),
    );
    let line = Line::from(vec![
        Span::raw(if selected { "› " } else { "  " }),
        Span::raw(text),
    ]);
    if selected {
        line.style(palette.selection())
    } else {
        line
    }
}

/// Columns inside a docked panel's borders and padding.
fn panel_width(width: u16) -> usize {
    usize::from(width.saturating_sub(4)).max(1)
}

/// The confirmation's detail rows at `width`, every one wrapped in full: a
/// confirmation must never hide part of what it confirms.
fn confirm_details(kind: &McpConfirmKind, width: usize) -> Vec<String> {
    let mut rows: Vec<String> = Vec::new();
    if let Some(plugin_id) = kind.plugin_id() {
        rows.extend(wrapped(&format!("plugin: {plugin_id}"), width));
    }
    rows.extend(
        kind.launch()
            .map(launch_rows)
            .unwrap_or_default()
            .iter()
            .flat_map(|row| wrapped(row, width)),
    );
    if matches!(kind, McpConfirmKind::Add { replace: true, .. }) {
        rows.extend(wrapped("Replaces the server saved under this name.", width));
    }
    if let McpConfirmKind::MarkReadOnly {
        tool_names,
        remaining,
        ..
    } = kind
    {
        rows.extend(wrapped(
            "The server says these tools only read. Marked read-only in tool_safety, \
             they run without asking, and subagents and plan mode can call them:",
            width,
        ));
        rows.extend(
            tool_names
                .iter()
                .flat_map(|name| wrapped(&format!("  {name}"), width)),
        );
        if *remaining > 0 {
            rows.extend(wrapped(
                &format!("{remaining} more after these: press h again."),
                width,
            ));
        }
    }
    rows
}

/// Wrap sanitized text over as many rows as it needs.
fn wrapped(content: &str, width: usize) -> Vec<String> {
    let safe = sanitize_detail(content).replace('\n', " ");
    let mut rows = vec![String::new()];
    let mut columns = 0;
    for grapheme in safe.graphemes(true) {
        let next = grapheme.width();
        if columns + next > width && columns > 0 {
            rows.push(String::new());
            columns = 0;
        }
        rows.last_mut().expect("one row").push_str(grapheme);
        columns += next;
    }
    rows
}

/// Whether a docked panel's title is shown without being cut.
fn title_fits(title: &str, area: Rect) -> bool {
    sanitize_for_terminal(title).width() <= usize::from(area.width.saturating_sub(6))
}

fn inset_body(body: Rect) -> Rect {
    Rect::new(
        body.x.saturating_add(1),
        body.y,
        body.width.saturating_sub(2),
        body.height,
    )
}

fn render_paste(
    frame: &mut Frame<'_>,
    area: Rect,
    reading: bool,
    notice: Option<&str>,
    palette: Palette,
) -> dialog::Controls {
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let hints = [Hint {
        label: "Esc",
        description: "cancel",
        key: key(KeyCode::Esc),
    }];
    let layout = Dialog {
        title: "Add MCP server",
        tabs: &[],
        filter: None,
        hints: &hints,
    }
    .render(frame, area, palette);
    let inner = inset_body(layout.body);
    let width = usize::from(inner.width);
    let muted = Style::default().fg(palette.muted);
    let mut lines = vec![
        Line::raw(terminal_row(
            if reading {
                "Reading the snippet…"
            } else {
                "Paste the server's config snippet."
            },
            width,
        )),
        Line::styled(
            terminal_row(
                r#"For example {"mcpServers": {"name": {"command": …}}}"#,
                width,
            ),
            muted,
        ),
    ];
    if let Some(notice) = notice {
        lines.push(Line::default());
        lines.push(Line::styled(
            terminal_row(notice, width),
            Style::default().fg(palette.warning),
        ));
    }
    frame.render_widget(Paragraph::new(lines), inner);
    layout.controls
}

fn render_env(
    frame: &mut Frame<'_>,
    area: Rect,
    step: &McpEnvStep,
    palette: Palette,
) -> (dialog::Controls, bool) {
    let (position, total) = step.position();
    let (name, header) = match step.current() {
        McpAsk::Env(name) => (name.to_owned(), false),
        McpAsk::Header(name) => (name.to_owned(), true),
    };
    let asked = if header {
        format!("header {name}")
    } else {
        name.clone()
    };
    let title = format!("{} needs {asked} ({position} of {total})", step.server.name);
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let hints = if header {
        vec![
            Hint {
                label: "Enter",
                description: "save",
                key: key(KeyCode::Enter),
            },
            Hint {
                label: "Esc",
                description: "cancel",
                key: key(KeyCode::Esc),
            },
        ]
    } else if step.input_char_count().is_some() {
        vec![
            Hint {
                label: "Enter",
                description: "save",
                key: key(KeyCode::Enter),
            },
            Hint {
                label: "Esc",
                description: "back",
                key: key(KeyCode::Esc),
            },
        ]
    } else {
        let mut hints = vec![
            Hint {
                label: "Enter",
                description: "choose",
                key: key(KeyCode::Enter),
            },
            Hint {
                label: "Esc",
                description: "cancel",
                key: key(KeyCode::Esc),
            },
        ];
        if area.width >= 50 {
            hints.extend([
                Hint {
                    label: "↑",
                    description: "prev",
                    key: key(KeyCode::Up),
                },
                Hint {
                    label: "↓",
                    description: "next",
                    key: key(KeyCode::Down),
                },
            ]);
        }
        hints
    };
    let layout = Dialog {
        title: &title,
        tabs: &[],
        filter: None,
        hints: &hints,
    }
    .render(frame, area, palette);
    let inner = inset_body(layout.body);
    let width = usize::from(inner.width);
    let muted = Style::default().fg(palette.muted);
    // The input or the choices come first, so they stay usable in a small
    // terminal; explanations follow.
    if let Some(count) = step.input_char_count() {
        const PROMPT: &str = "› ";
        let room = width.saturating_sub(PROMPT.width() + 1);
        let masked = if count > room {
            format!("…{}", "•".repeat(room.saturating_sub(1)))
        } else {
            "•".repeat(count)
        };
        let cursor_x = inner.x + u16::try_from(PROMPT.width() + masked.width()).unwrap_or(0);
        let lines = vec![
            Line::from(vec![
                Span::styled(PROMPT, Style::default().fg(palette.primary)),
                Span::raw(masked),
            ]),
            Line::default(),
            Line::styled(terminal_row(&format!("Value for {asked}."), width), muted),
            Line::styled(
                terminal_row(
                    "It stays hidden and is saved to your Wisp settings file.",
                    width,
                ),
                muted,
            ),
        ];
        frame.render_widget(Paragraph::new(lines), inner);
        if inner.height >= 1 && inner.width > 0 {
            frame.set_cursor_position((cursor_x.min(inner.right().saturating_sub(1)), inner.y));
        }
        return (layout.controls, false);
    }
    let choices = [
        format!("Forward ${name} from Wisp's environment"),
        "Enter a value (hidden)".to_owned(),
    ];
    let mut lines: Vec<Line<'static>> = choices
        .iter()
        .enumerate()
        .map(|(index, label)| {
            choice_line(
                &(index + 1).to_string(),
                label,
                step.pick().selected() == Some(index),
                width,
                palette,
            )
        })
        .collect();
    lines.push(Line::default());
    lines.push(Line::styled(
        terminal_row(&format!("How should Wisp provide {name}?"), width),
        muted,
    ));
    frame.render_widget(Paragraph::new(lines), inner);
    // Both choices must be on screen. This step only chooses how a value is
    // provided; the final confirmation shows the whole result.
    (layout.controls, inner.height >= 2 && inner.width >= 12)
}

fn render_confirm(
    frame: &mut Frame<'_>,
    area: Rect,
    confirm: &McpConfirm,
    palette: Palette,
) -> (dialog::Controls, bool) {
    let title = confirm.kind.title();
    let measure_width = usize::from(area.width.saturating_sub(4));
    let details = confirm_details(&confirm.kind, measure_width);
    let choices = confirm.kind.choices();
    let detail_rows = details.len() + usize::from(!details.is_empty());
    let confirm_footer_rows = if area.width >= 28 { 1 } else { 2 };
    let will_be_complete = detail_rows + choices.len()
        <= usize::from(area.height.saturating_sub(2 + confirm_footer_rows))
        && title_fits(&title, area);
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let hints = if will_be_complete {
        let mut hints = vec![
            Hint {
                label: "Enter",
                description: "confirm",
                key: key(KeyCode::Enter),
            },
            Hint {
                label: "Esc",
                description: "cancel",
                key: key(KeyCode::Esc),
            },
        ];
        if area.width >= 50 {
            hints.extend([
                Hint {
                    label: "↑",
                    description: "prev",
                    key: key(KeyCode::Up),
                },
                Hint {
                    label: "↓",
                    description: "next",
                    key: key(KeyCode::Down),
                },
            ]);
        }
        hints
    } else if area.height >= 6 {
        vec![Hint {
            label: "Esc",
            description: "cancel",
            key: key(KeyCode::Esc),
        }]
    } else {
        Vec::new()
    };
    let layout = Dialog {
        title: &title,
        tabs: &[],
        filter: None,
        hints: &hints,
    }
    .render_with_border(frame, area, palette, Style::default().fg(palette.warning));
    let inner = inset_body(layout.body);
    let width = usize::from(inner.width);
    let height = usize::from(inner.height);
    let details = if width == measure_width {
        details
    } else {
        confirm_details(&confirm.kind, width)
    };
    let detail_rows = details.len() + usize::from(!details.is_empty());
    let complete = detail_rows + choices.len() <= height && title_fits(&title, area);
    let mut lines: Vec<Line<'static>> = Vec::new();
    if complete {
        lines.extend(details.into_iter().map(Line::raw));
        if detail_rows > 0 {
            lines.push(Line::default());
        }
    } else {
        let room = height.saturating_sub(choices.len());
        lines.extend(
            wrapped(ENLARGE_HINT, width)
                .into_iter()
                .take(room)
                .map(|row| Line::styled(row, Style::default().fg(palette.warning))),
        );
    }
    lines.extend(choices.iter().enumerate().map(|(index, label)| {
        choice_line(
            &(index + 1).to_string(),
            label,
            confirm.pick().selected() == Some(index),
            width,
            palette,
        )
    }));
    if let Some(footnote) = confirm
        .kind
        .footnote()
        .filter(|_| complete && lines.len() + 2 <= height)
    {
        lines.push(Line::default());
        lines.push(Line::styled(
            terminal_row(footnote, width),
            Style::default().fg(palette.muted),
        ));
    }
    frame.render_widget(Paragraph::new(lines), inner);
    (layout.controls, complete && inner.width >= 12)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reducer::{McpChange, SecretText, UiAction};
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer, style::Modifier};
    use std::sync::Arc;
    use wisp_protocol::events::{McpServerLaunch, McpServerPreview, McpStatusSnapshot};

    const SECRET: &str = "s3cret-sentinel";

    fn launch(command: &str, args: &[&str]) -> McpServerLaunch {
        McpServerLaunch {
            command: Some(command.into()),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            url: None,
            ..Default::default()
        }
    }

    fn server(name: &str, status: McpServerStatus, launch: McpServerLaunch) -> McpServerSnapshot {
        let tools = if status == McpServerStatus::Connected {
            vec![format!("mcp__{name}__search")]
        } else {
            vec![]
        };
        McpServerSnapshot {
            name: name.into(),
            status,
            tool_names: tools,
            read_only_tool_names: Vec::new(),
            read_only_hint_tool_names: Vec::new(),
            error: (status == McpServerStatus::Unavailable).then(|| "startup failed".into()),
            launch: Some(launch),
            sign_in: None,
        }
    }

    fn state(servers: Vec<McpServerSnapshot>) -> UiState {
        let mut state = UiState::unconfigured();
        state.input_ready = true;
        state.mcp.snapshot = Some(Arc::new(McpStatusSnapshot { servers }));
        state
    }

    fn sample_state() -> UiState {
        let mut github = launch("npx", &["-y", "@modelcontextprotocol/server-github"]);
        github.env_names = vec!["GITHUB_TOKEN".into()];
        github.env_from = vec!["HOME_DIR".into()];
        state(vec![
            server("github", McpServerStatus::Connected, github),
            server(
                "archive",
                McpServerStatus::Disabled,
                launch("uvx", &["archive"]),
            ),
        ])
    }

    fn palettes() -> [(&'static str, Palette); 2] {
        [
            ("colour", Palette::default()),
            (
                "mono",
                crate::theme::resolve("glass").unwrap().palette(true),
            ),
        ]
    }

    fn draw_buffer(
        view: &mut McpView,
        state: &UiState,
        width: u16,
        height: u16,
        palette: Palette,
    ) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                let _ = view.render(frame, frame.area(), state, palette);
            })
            .unwrap();
        terminal.backend().buffer().clone()
    }

    fn text(buffer: &Buffer) -> String {
        let area = buffer.area;
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn draw(view: &mut McpView, state: &UiState, width: u16, height: u16) -> String {
        text(&draw_buffer(view, state, width, height, Palette::default()))
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn press(view: &mut McpView, state: &UiState, code: KeyCode) -> DiscoveryAction {
        view.handle_key(key(code), state)
    }

    fn change(action: DiscoveryAction) -> Option<McpChange> {
        match action {
            DiscoveryAction::Refresh(UiAction::ChangeMcpServers(change)) => Some(change),
            _ => None,
        }
    }

    #[test]
    fn browse_shows_status_launch_and_tools_at_each_size_in_colour_and_mono() {
        let state = sample_state();
        for (name, palette) in palettes() {
            let mut view = McpView::default();
            let wide = text(&draw_buffer(&mut view, &state, 100, 30, palette));
            assert!(
                wide.contains("› github  connected · 1 tools, 0 read-only"),
                "{name}: {wide}"
            );
            assert!(wide.contains("  archive  disabled"), "{name}");
            assert!(
                wide.contains("runs: npx -y @modelcontextprotocol/server-github"),
                "{name}"
            );
            assert!(
                wide.contains("sets: GITHUB_TOKEN (values hidden)"),
                "{name}"
            );
            assert!(wide.contains("forwards: HOME_DIR"), "{name}");
            assert!(wide.contains("mcp__github__search"), "{name}");
            assert!(
                wide.contains("l sign in │ o sign out │ c reconnect"),
                "{name}: {wide}"
            );

            let small = text(&draw_buffer(&mut view, &state, 30, 8, palette));
            assert!(small.contains("› github"), "{name}: {small}");
            assert!(
                small.contains("a add │ e on/off │ Esc close"),
                "{name}: {small}"
            );
        }
    }

    #[test]
    fn read_only_tools_are_counted_and_marked() {
        let mut docs = server(
            "docs",
            McpServerStatus::Connected,
            launch("docs-server", &[]),
        );
        docs.tool_names = vec!["mcp__docs__delete".into(), "mcp__docs__search".into()];
        docs.read_only_tool_names = vec!["mcp__docs__search".into()];
        let mut writer = server(
            "writer",
            McpServerStatus::Disconnected,
            launch("writer-server", &[]),
        );
        writer.tool_names = vec!["mcp__writer__save".into()];
        let state = state(vec![docs, writer]);

        let rendered = draw(&mut McpView::default(), &state, 100, 30);

        assert!(
            rendered.contains("› docs  connected · 2 tools, 1 read-only"),
            "{rendered}"
        );
        // A server of write tools is normal, so its count is stated, not flagged.
        assert!(
            rendered.contains("  writer  disconnected · 1 tools, 0 read-only"),
            "{rendered}"
        );
        assert!(rendered.contains("tools (read = read-only, set by tool_safety; c reconnects):"));
        assert!(rendered.contains("  read mcp__docs__search"), "{rendered}");
        assert!(rendered.contains("       mcp__docs__delete"), "{rendered}");
        // The mark follows the name, not its place in the list.
        assert!(!rendered.contains("read mcp__docs__delete"), "{rendered}");
    }

    #[test]
    fn hinted_tools_are_marked_only_after_confirming() {
        let mut docs = server(
            "docs",
            McpServerStatus::Connected,
            launch("docs-server", &[]),
        );
        docs.tool_names = (0..10)
            .map(|index| format!("mcp__docs__t{index}"))
            .collect();
        docs.read_only_tool_names = vec!["mcp__docs__t0".into()];
        docs.read_only_hint_tool_names = docs.tool_names[1..].to_vec();
        let state = state(vec![docs]);
        let mut view = McpView::default();

        let browse = draw(&mut view, &state, 100, 40);
        assert!(browse.contains("  read mcp__docs__t0"), "{browse}");
        assert!(browse.contains("  hint mcp__docs__t1"), "{browse}");
        assert!(browse.contains("press h to mark it so"), "{browse}");

        // `h` only asks; the first batch is listed in full before it can be confirmed.
        assert!(change(press(&mut view, &state, KeyCode::Char('h'))).is_none());
        let height = view.panel_height(100);
        let confirm = draw(&mut view, &state, 100, height);
        assert!(confirm.contains("Mark docs tools read-only"), "{confirm}");
        assert!(confirm.contains("run without asking"), "{confirm}");
        assert!(confirm.contains("mcp__docs__t8"), "{confirm}");
        assert!(!confirm.contains("mcp__docs__t9"), "{confirm}");
        assert!(confirm.contains("1 more after these"), "{confirm}");
        assert_eq!(
            change(press(&mut view, &state, KeyCode::Char('1'))),
            Some(McpChange::MarkReadOnly {
                name: "docs".into(),
                tool_names: (1..9).map(|index| format!("mcp__docs__t{index}")).collect(),
            })
        );
    }

    #[test]
    fn no_hints_means_nothing_to_mark() {
        let state = sample_state();
        let mut view = McpView::default();
        draw(&mut view, &state, 100, 30);

        assert!(change(press(&mut view, &state, KeyCode::Char('h'))).is_none());

        assert!(!view.docked());
        let rendered = draw(&mut view, &state, 100, 30);
        assert!(
            rendered.contains("github does not say any other tool is read-only."),
            "{rendered}"
        );
    }

    #[test]
    fn sign_in_note_comes_before_tool_counts() {
        let mut linear = server(
            "linear",
            McpServerStatus::Connected,
            launch("linear-server", &[]),
        );
        linear.sign_in = Some(McpSignIn::Required);
        let rendered = draw(&mut McpView::default(), &state(vec![linear]), 100, 30);

        assert!(
            rendered.contains("› linear  connected · sign in required · 1 tools, 0 read-only"),
            "{rendered}"
        );
    }

    #[test]
    fn monochrome_marks_the_selected_server_without_colour() {
        let state = sample_state();
        let mono = crate::theme::resolve("glass").unwrap().palette(true);
        let buffer = draw_buffer(&mut McpView::default(), &state, 100, 30, mono);
        let row = (0..30)
            .find(|y| {
                text(&buffer)
                    .lines()
                    .nth(usize::from(*y))
                    .is_some_and(|line| line.contains("› github"))
            })
            .unwrap();
        assert!(buffer[(2, row)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn empty_and_failed_states_are_explicit() {
        let mut state = state(vec![]);
        let rendered = draw(&mut McpView::default(), &state, 100, 30);
        assert!(rendered.contains("No MCP servers configured. Press a to add one."));
        state.mcp.error = Some("restart failed".into());
        let rendered = draw(&mut McpView::default(), &state, 100, 30);
        assert!(rendered.contains("Error: restart failed"));
    }

    #[test]
    fn pasted_control_and_bidi_characters_render_inertly() {
        let state = state(vec![server(
            "evil",
            McpServerStatus::Disabled,
            launch("npx", &["\u{1b}[31mred", "a\u{202e}b", "two\nlines"]),
        )]);
        let mut view = McpView::default();
        let browse = draw(&mut view, &state, 100, 30);
        assert!(
            !browse.contains('\u{1b}') && !browse.contains('\u{202e}'),
            "{browse}"
        );
        assert!(browse.contains("[31mred"));
        press(&mut view, &state, KeyCode::Char('e'));
        let confirm = draw(&mut view, &state, 100, 12);
        assert!(confirm.contains("Enable MCP server evil"), "{confirm}");
        assert!(
            !confirm.contains('\u{1b}') && !confirm.contains('\u{202e}'),
            "{confirm}"
        );
    }

    #[test]
    fn a_key_pressed_before_the_confirmation_was_painted_cannot_confirm() {
        let state = sample_state();
        let mut view = McpView::default();
        // `d` acts only on a server painted as selected.
        assert!(change(press(&mut view, &state, KeyCode::Char('d'))).is_none());
        assert!(!view.docked());
        draw(&mut view, &state, 100, 30);
        press(&mut view, &state, KeyCode::Char('d'));
        assert!(view.docked());

        // Captured before the panel's first frame: neither a number nor Enter acts.
        assert!(change(press(&mut view, &state, KeyCode::Char('1'))).is_none());
        press(&mut view, &state, KeyCode::Down);
        assert!(change(press(&mut view, &state, KeyCode::Enter)).is_none());
        assert!(view.docked());

        draw(&mut view, &state, 100, 12);
        // A highlight moved after the frame must be painted again before Enter.
        press(&mut view, &state, KeyCode::Down);
        assert!(change(press(&mut view, &state, KeyCode::Enter)).is_none());
        view.invalidate();
        draw(&mut view, &state, 100, 12);
        // The highlight is now on "Keep".
        assert!(change(press(&mut view, &state, KeyCode::Enter)).is_none());
        assert!(!view.docked());

        draw(&mut view, &state, 100, 30);
        press(&mut view, &state, KeyCode::Char('d'));
        view.invalidate();
        draw(&mut view, &state, 100, 12);
        assert_eq!(
            change(press(&mut view, &state, KeyCode::Char('1'))),
            Some(McpChange::Remove("github".into()))
        );
    }

    #[test]
    fn enabling_sends_the_launch_settings_that_were_shown() {
        let state = sample_state();
        let mut view = McpView::default();
        draw(&mut view, &state, 100, 30);
        press(&mut view, &state, KeyCode::Down);
        draw(&mut view, &state, 100, 30);
        press(&mut view, &state, KeyCode::Char('e'));
        let confirm = draw(&mut view, &state, 100, 12);
        assert!(confirm.contains("runs: uvx archive"), "{confirm}");
        assert!(confirm.contains("Wisp runs this command every time it starts."));
        assert_eq!(
            change(press(&mut view, &state, KeyCode::Char('1'))),
            Some(McpChange::SetEnabled {
                name: "archive".into(),
                enabled: true,
                expected: Some(launch("uvx", &["archive"])),
            })
        );

        // Disabling needs no confirmation.
        let mut view = McpView::default();
        draw(&mut view, &state, 100, 30);
        assert_eq!(
            change(press(&mut view, &state, KeyCode::Char('e'))),
            Some(McpChange::SetEnabled {
                name: "github".into(),
                enabled: false,
                expected: None,
            })
        );
        assert_eq!(
            change(press(&mut view, &state, KeyCode::Char('c'))),
            Some(McpChange::Reconnect)
        );
    }

    #[test]
    fn pasting_a_snippet_asks_for_each_value_and_never_shows_one() {
        let mut state = sample_state();
        let mut view = McpView::default();
        press(&mut view, &state, KeyCode::Char('a'));
        let paste = draw(&mut view, &state, 100, 8);
        assert!(
            paste.contains("Paste the server's config snippet."),
            "{paste}"
        );

        let snippet = format!(
            r#"{{"mcpServers": {{"docs": {{"command": "npx", "env": {{"TOKEN": "{SECRET}"}}}}}}}}"#
        );
        let action = view.handle_paste(&snippet, &state);
        assert!(!format!("{action:?}").contains(SECRET));
        assert!(matches!(
            action,
            DiscoveryAction::Refresh(UiAction::PreviewMcpSnippet(_))
        ));
        assert!(draw(&mut view, &state, 100, 8).contains("Reading the snippet…"));

        let mut preview_launch = launch("npx", &["docs-server"]);
        preview_launch.env_names = vec!["TOKEN".into(), "ORG".into()];
        state.mcp_preview.snapshot = Some(Arc::new(vec![McpServerPreview {
            name: "docs".into(),
            launch: preview_launch,
        }]));
        view.advance(&state);
        let first = draw(&mut view, &state, 100, 8);
        assert!(first.contains("docs needs TOKEN (1 of 2)"), "{first}");
        assert!(first.contains("Forward $TOKEN from Wisp's environment"));
        press(&mut view, &state, KeyCode::Char('1'));

        view.invalidate();
        let second = draw(&mut view, &state, 100, 8);
        assert!(second.contains("docs needs ORG (2 of 2)"), "{second}");
        press(&mut view, &state, KeyCode::Char('2'));
        // Digits are part of the value, never a choice.
        assert!(!view.key_activates(key(KeyCode::Char('1'))));
        assert!(view.key_activates(key(KeyCode::Enter)));
        for character in SECRET.chars() {
            press(&mut view, &state, KeyCode::Char(character));
        }
        let typing = draw(&mut view, &state, 100, 8);
        assert!(!typing.contains(SECRET), "{typing}");
        assert!(typing.contains(&"•".repeat(SECRET.chars().count())));
        press(&mut view, &state, KeyCode::Enter);

        for (width, height) in [(100, 30), (30, 8)] {
            for (name, palette) in palettes() {
                let rendered = text(&draw_buffer(&mut view, &state, width, height, palette));
                assert!(!rendered.contains(SECRET), "{name} {width}x{height}");
            }
        }
        view.invalidate();
        let confirm = draw(&mut view, &state, 100, 12);
        assert!(confirm.contains("Add MCP server docs"), "{confirm}");
        assert!(confirm.contains("runs: npx docs-server"));
        assert!(confirm.contains("sets: ORG (values hidden)"));
        assert!(confirm.contains("forwards: TOKEN"));
        let action = press(&mut view, &state, KeyCode::Char('1'));
        assert!(!format!("{action:?}").contains(SECRET));
        let Some(McpChange::Add {
            name,
            launch,
            env,
            headers,
            replace,
        }) = change(action)
        else {
            panic!("expected an add");
        };
        assert_eq!(name, "docs");
        assert!(!replace);
        assert_eq!(launch.env_from, ["TOKEN"]);
        assert_eq!(env.len(), 1);
        assert_eq!(env[0].0, "ORG");
        assert_eq!(env[0].1.as_str(), SECRET);
        assert!(headers.is_empty());
    }

    #[test]
    fn a_snippet_with_several_servers_or_an_error_returns_to_paste() {
        let mut state = sample_state();
        let mut view = McpView::default();
        press(&mut view, &state, KeyCode::Char('a'));
        view.handle_paste("{}", &state);
        state.mcp_preview.snapshot = Some(Arc::new(vec![
            McpServerPreview {
                name: "one".into(),
                launch: launch("a", &[]),
            },
            McpServerPreview {
                name: "two".into(),
                launch: launch("b", &[]),
            },
        ]));
        view.advance(&state);
        let rendered = draw(&mut view, &state, 100, 8);
        assert!(
            rendered.contains("This snippet has 2 servers."),
            "{rendered}"
        );

        view.handle_paste("{}", &state);
        state.mcp_preview.snapshot = None;
        state.mcp_preview.error = Some("server 'x' uses unsupported settings: headers".into());
        view.advance(&state);
        assert!(draw(&mut view, &state, 100, 8).contains("unsupported settings: headers"));
        press(&mut view, &state, KeyCode::Esc);
        assert!(!view.docked());
    }

    #[test]
    fn adding_a_known_name_is_shown_as_a_replacement() {
        let mut state = sample_state();
        let mut view = McpView::default();
        press(&mut view, &state, KeyCode::Char('a'));
        view.handle_paste("{}", &state);
        state.mcp_preview.snapshot = Some(Arc::new(vec![McpServerPreview {
            name: "github".into(),
            launch: launch("npx", &["other"]),
        }]));
        view.advance(&state);
        let confirm = draw(&mut view, &state, 100, 12);
        assert!(confirm.contains("Replace MCP server github"), "{confirm}");
        assert!(confirm.contains("Replaces the server saved under this name."));
    }

    #[test]
    fn a_paste_waits_for_the_previous_preview_and_changes_wait_for_a_prompt() {
        use crate::reducer::{CommandIdSource, CommandKind, reduce};

        #[derive(Default)]
        struct Ids(usize);
        impl CommandIdSource for Ids {
            fn next_id(&mut self, kind: CommandKind) -> String {
                self.0 += 1;
                format!("{}-{}", kind.prefix(), self.0)
            }
        }
        let mut ids = Ids::default();
        let mut state = sample_state();
        let earlier = SecretText::new("{}".into(), 64).unwrap();
        reduce(&mut state, UiAction::PreviewMcpSnippet(earlier), &mut ids).unwrap();
        let mut view = McpView::default();
        press(&mut view, &state, KeyCode::Char('a'));
        assert!(matches!(
            view.handle_paste(r#"{"mcpServers": {}}"#, &state),
            DiscoveryAction::None
        ));
        assert!(draw(&mut view, &state, 100, 8).contains("Still reading the previous snippet"));

        let mut busy = sample_state();
        reduce(&mut busy, UiAction::Submit("work".into()), &mut ids).unwrap();
        let mut view = McpView::default();
        draw(&mut view, &busy, 100, 30);
        for code in [KeyCode::Char('a'), KeyCode::Char('d')] {
            assert!(change(press(&mut view, &busy, code)).is_none());
            assert!(!view.docked());
        }
        assert!(
            draw(&mut view, &busy, 100, 30)
                .contains("Finish the current operation before changing MCP servers.")
        );
    }

    #[test]
    fn a_confirmation_is_armed_only_when_the_whole_command_is_visible() {
        let padding = "x".repeat(400);
        let state = state(vec![server(
            "files",
            McpServerStatus::Disabled,
            launch("npx", &["-y", "server-filesystem", &padding, "/"]),
        )]);
        let mut view = McpView::default();
        draw(&mut view, &state, 100, 30);
        press(&mut view, &state, KeyCode::Char('e'));

        // Too short for the wrapped command: the panel says so and cannot confirm.
        let short = draw(&mut view, &state, 100, 8);
        assert!(short.contains("Make the terminal larger"), "{short}");
        assert!(!short.contains("server-filesystem"));
        assert!(change(press(&mut view, &state, KeyCode::Char('1'))).is_none());

        // Tall enough: every row of the command, including its last argument, is shown.
        let height = view.panel_height(100);
        view.invalidate();
        let whole = draw(&mut view, &state, 100, height);
        let compact: String = whole
            .chars()
            .filter(|character| !character.is_whitespace() && *character != '│')
            .collect();
        assert!(compact.contains(&format!("{padding}/")), "{whole}");
        assert!(change(press(&mut view, &state, KeyCode::Char('1'))).is_some());
    }

    #[test]
    fn choices_stay_usable_in_the_smallest_docked_panel() {
        // At 30×8 the composer leaves a docked panel five rows.
        let state = sample_state();
        let mut view = McpView::default();
        draw(&mut view, &state, 30, 8);
        press(&mut view, &state, KeyCode::Char('d'));
        let remove = draw(&mut view, &state, 30, 5);
        assert!(remove.contains("Remove MCP server github"), "{remove}");
        assert_eq!(
            change(press(&mut view, &state, KeyCode::Char('1'))),
            Some(McpChange::Remove("github".into()))
        );

        let mut state = sample_state();
        let mut view = McpView::default();
        press(&mut view, &state, KeyCode::Char('a'));
        view.handle_paste("{}", &state);
        let mut preview_launch = launch("npx", &["docs"]);
        preview_launch.env_names = vec!["TOKEN".into()];
        state.mcp_preview.snapshot = Some(Arc::new(vec![McpServerPreview {
            name: "docs".into(),
            launch: preview_launch,
        }]));
        view.advance(&state);
        let env = draw(&mut view, &state, 30, 5);
        assert!(env.contains("1  Forward"), "{env}");
        assert!(env.contains("2  Enter a value"), "{env}");
        press(&mut view, &state, KeyCode::Char('1'));
        assert!(view.docked());
        // The add confirmation's details do not fit five rows; it asks for room.
        view.invalidate();
        let confirm = draw(&mut view, &state, 30, 5);
        assert!(confirm.contains("Make the"), "{confirm}");
        assert!(change(press(&mut view, &state, KeyCode::Char('1'))).is_none());
    }

    #[test]
    fn a_snippet_that_was_not_sent_returns_to_the_paste_step() {
        let state = sample_state();
        let mut view = McpView::default();
        press(&mut view, &state, KeyCode::Char('a'));
        view.handle_paste(r#"{"mcpServers": {}}"#, &state);
        view.request_rejected("The MCP request is too large; nothing was sent.");
        let rendered = draw(&mut view, &state, 100, 8);
        assert!(
            rendered.contains("Paste the server's config snippet."),
            "{rendered}"
        );
        assert!(rendered.contains("nothing was sent"));
    }

    #[test]
    fn an_empty_value_can_be_entered() {
        let mut state = sample_state();
        let mut view = McpView::default();
        press(&mut view, &state, KeyCode::Char('a'));
        view.handle_paste("{}", &state);
        let mut preview_launch = launch("npx", &["docs"]);
        preview_launch.env_names = vec!["EMPTY_OK".into()];
        state.mcp_preview.snapshot = Some(Arc::new(vec![McpServerPreview {
            name: "docs".into(),
            launch: preview_launch,
        }]));
        view.advance(&state);
        draw(&mut view, &state, 100, 8);
        press(&mut view, &state, KeyCode::Char('2'));
        draw(&mut view, &state, 100, 8);
        press(&mut view, &state, KeyCode::Enter);
        view.invalidate();
        let confirm = draw(&mut view, &state, 100, 12);
        assert!(
            confirm.contains("sets: EMPTY_OK (values hidden)"),
            "{confirm}"
        );
        let Some(McpChange::Add { env, .. }) = change(press(&mut view, &state, KeyCode::Char('1')))
        else {
            panic!("expected an add");
        };
        assert_eq!(env[0].1.as_str(), "");
    }

    #[test]
    fn launch_rows_name_header_values_and_the_variables_headers_send() {
        let launch = McpServerLaunch {
            url: Some("https://mcp.linear.app/mcp".into()),
            header_names: vec!["X-Workspace".into()],
            headers_from: vec![wisp_protocol::events::McpHeaderFrom {
                header: "Authorization".into(),
                variable: "LINEAR_API_KEY".into(),
                scheme: Some("Bearer".into()),
            }],
            ..Default::default()
        };

        assert_eq!(
            launch_rows(&launch),
            vec![
                "connects to: https://mcp.linear.app/mcp".to_owned(),
                "sends headers: X-Workspace (values hidden)".to_owned(),
                "sends $LINEAR_API_KEY to mcp.linear.app in header Authorization".to_owned(),
            ]
        );
    }

    #[test]
    fn header_templates_parse_only_a_variable_after_an_optional_scheme() {
        assert_eq!(
            parse_header_template("Bearer ${LINEAR_API_KEY}"),
            Some((Some("Bearer"), "LINEAR_API_KEY"))
        );
        assert_eq!(parse_header_template("${TOKEN}"), Some((None, "TOKEN")));
        for invalid in [
            "Bearer abc",
            "Bearer sk-1 ${T}",
            "${1X}",
            "$TOKEN",
            "B3arer ${T}",
            "",
        ] {
            assert_eq!(parse_header_template(invalid), None, "{invalid}");
        }
        assert_eq!(
            url_host("https://mcp.linear.app:8443/mcp"),
            "mcp.linear.app:8443"
        );
    }

    fn http_preview(headers: &[&str]) -> McpServerPreview {
        McpServerPreview {
            name: "linear".into(),
            launch: McpServerLaunch {
                url: Some("https://mcp.linear.app/mcp".into()),
                header_names: headers.iter().map(|name| (*name).to_owned()).collect(),
                headers_from: vec![wisp_protocol::events::McpHeaderFrom {
                    header: "Authorization".into(),
                    variable: "LINEAR_API_KEY".into(),
                    scheme: Some("Bearer".into()),
                }],
                ..Default::default()
            },
        }
    }

    #[test]
    fn a_snippet_header_value_is_typed_masked_and_sent_with_the_server() {
        let mut state = sample_state();
        let mut view = McpView::default();
        press(&mut view, &state, KeyCode::Char('a'));
        view.handle_paste("{}", &state);
        state.mcp_preview.snapshot = Some(Arc::new(vec![http_preview(&["X-Team"])]));
        view.advance(&state);

        let ask = draw(&mut view, &state, 100, 8);
        assert!(ask.contains("linear needs header X-Team (1 of 1)"), "{ask}");
        // An empty value cannot be sent; the step stays open.
        press(&mut view, &state, KeyCode::Enter);
        assert!(draw(&mut view, &state, 100, 8).contains("header X-Team"));
        for character in SECRET.chars() {
            press(&mut view, &state, KeyCode::Char(character));
        }
        let typed = draw(&mut view, &state, 100, 8);
        assert!(!typed.contains(SECRET), "{typed}");
        press(&mut view, &state, KeyCode::Enter);

        view.invalidate();
        let confirm = draw(&mut view, &state, 100, 12);
        assert!(
            confirm.contains("sends headers: X-Team (values hidden)"),
            "{confirm}"
        );
        assert!(
            confirm.contains("sends $LINEAR_API_KEY to mcp.linear.app in header Authorization"),
            "{confirm}"
        );
        let action = press(&mut view, &state, KeyCode::Char('1'));
        assert!(!format!("{action:?}").contains(SECRET));
        let Some(McpChange::Add {
            launch, headers, ..
        }) = change(action)
        else {
            panic!("expected an add");
        };
        assert_eq!(launch.header_names, ["X-Team"]);
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].1.as_str(), SECRET);
    }

    #[test]
    fn escape_while_typing_a_header_stops_adding() {
        let mut state = sample_state();
        let mut view = McpView::default();
        press(&mut view, &state, KeyCode::Char('a'));
        view.handle_paste("{}", &state);
        state.mcp_preview.snapshot = Some(Arc::new(vec![http_preview(&["X-Team"])]));
        view.advance(&state);

        press(&mut view, &state, KeyCode::Esc);

        assert!(!view.docked());
    }

    fn signed(sign_in: Option<McpSignIn>) -> UiState {
        let mut linear = server(
            "linear",
            McpServerStatus::Unavailable,
            http_preview(&[]).launch,
        );
        linear.error = Some("MCP server linear is unavailable: sign in".into());
        linear.sign_in = sign_in;
        state(vec![linear])
    }

    #[test]
    fn l_signs_in_to_the_shown_server_and_o_signs_out() {
        let state = signed(Some(McpSignIn::Required));
        let mut view = McpView::default();
        let list = draw(&mut view, &state, 100, 20);
        assert!(
            list.contains("linear  unavailable · sign in required"),
            "{list}"
        );
        assert!(list.contains("Press l to sign in."), "{list}");

        let action = press(&mut view, &state, KeyCode::Char('l'));
        assert_eq!(change(action), Some(McpChange::Login("linear".into())));
        draw(&mut view, &state, 100, 20);
        let action = press(&mut view, &state, KeyCode::Char('o'));
        assert_eq!(change(action), Some(McpChange::Logout("linear".into())));

        let stdio = sample_state();
        let mut view = McpView::default();
        draw(&mut view, &stdio, 100, 20);
        assert_eq!(change(press(&mut view, &stdio, KeyCode::Char('l'))), None);
        assert!(draw(&mut view, &stdio, 100, 20).contains("Only servers added by URL sign in"));
    }

    fn signing_in(url: &str, cancel_requested: bool) -> UiState {
        let mut state = signed(Some(McpSignIn::Required));
        state.mcp_sign_in = Some(crate::reducer::McpSignInState {
            command_id: "login-1".into(),
            name: "linear".into(),
            url: Some(url.to_owned()),
            cancel_requested,
        });
        state
    }

    #[test]
    fn a_long_sign_in_address_scrolls_whole_without_hiding_the_list() {
        let url = format!(
            "https://auth.example.test/authorize?state={}END",
            "s".repeat(1_000)
        );
        let state = signing_in(&url, false);
        let mut view = McpView::default();

        let first = draw(&mut view, &state, 66, 21);
        assert!(first.contains("Signing in to linear"), "{first}");
        assert!(first.contains("linear  unavailable"), "{first}");
        assert!(
            first.contains("https://auth.example.test/authorize"),
            "{first}"
        );
        // The rest of the address is reachable by scrolling, never cut off.
        let mut seen = String::new();
        for _ in 0..40 {
            press(&mut view, &state, KeyCode::PageDown);
            seen = draw(&mut view, &state, 66, 21);
        }
        assert!(seen.contains("END"), "{seen}");
    }

    #[test]
    fn escape_cancels_a_sign_in_once_then_closes() {
        let mut view = McpView::default();
        let waiting = signing_in("https://auth.example.test/authorize", false);
        assert!(matches!(
            press(&mut view, &waiting, KeyCode::Esc),
            DiscoveryAction::Refresh(UiAction::CancelMcpSignIn)
        ));

        let cancelling = signing_in("https://auth.example.test/authorize", true);
        assert!(draw(&mut view, &cancelling, 100, 20).contains("Esc close"));
        assert!(matches!(
            press(&mut view, &cancelling, KeyCode::Esc),
            DiscoveryAction::Close
        ));
    }

    #[test]
    fn a_header_value_is_saved_without_surrounding_spaces() {
        let mut state = sample_state();
        let mut view = McpView::default();
        press(&mut view, &state, KeyCode::Char('a'));
        view.handle_paste("{}", &state);
        state.mcp_preview.snapshot = Some(Arc::new(vec![http_preview(&["X-Team"])]));
        view.advance(&state);
        view.handle_paste(&format!("  {SECRET} \n"), &state);
        press(&mut view, &state, KeyCode::Enter);
        view.invalidate();
        draw(&mut view, &state, 100, 12);

        let Some(McpChange::Add { headers, .. }) =
            change(press(&mut view, &state, KeyCode::Char('1')))
        else {
            panic!("expected an add");
        };
        assert_eq!(headers[0].1.as_str(), SECRET);
    }

    #[test]
    fn the_key_hint_is_never_cut_off() {
        let state = sample_state();
        for width in [40_u16, 64, 70, 80, 100, 110, 120] {
            let mut view = McpView::default();
            let shown = draw(&mut view, &state, width, 20);
            assert!(shown.contains("Esc"), "{width}: {shown}");
        }
    }

    #[test]
    fn plugin_mcp_confirmation_shows_plugin_launch_and_requires_paint_before_confirm() {
        let state = UiState::unconfigured();
        let launch_cfg = McpServerLaunch {
            command: Some("/cache/bin/tool".into()),
            args: vec!["--serve".into()],
            env_names: vec!["API_TOKEN".into()],
            ..Default::default()
        };
        let mut view = McpView::confirm_plugin_mcp(
            "demo@market".into(),
            "demo-mcp".into(),
            launch_cfg.clone(),
        );
        assert!(view.docked());
        // Unpainted Enter is ignored.
        assert!(matches!(
            press(&mut view, &state, KeyCode::Enter),
            DiscoveryAction::None
        ));

        let rendered = draw(&mut view, &state, 100, 14);
        assert!(
            rendered.contains("Approve plugin MCP demo-mcp"),
            "{rendered}"
        );
        assert!(rendered.contains("plugin: demo@market"), "{rendered}");
        assert!(rendered.contains("/cache/bin/tool --serve"), "{rendered}");
        assert!(
            rendered.contains("sets: API_TOKEN (values hidden)"),
            "{rendered}"
        );
        assert!(
            rendered.contains("Wisp runs this command while this plugin is enabled."),
            "{rendered}"
        );

        let DiscoveryAction::CloseAndDispatch(UiAction::SetPluginMcpApproved {
            spec,
            server_name,
            approved,
            expected,
        }) = press(&mut view, &state, KeyCode::Char('1'))
        else {
            panic!("expected CloseAndDispatch action");
        };
        assert_eq!(spec, "demo@market");
        assert_eq!(server_name, "demo-mcp");
        assert!(approved);
        assert_eq!(expected, Some(launch_cfg));
    }
}
