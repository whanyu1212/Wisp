//! `/plugin` TUI dialog adapter and renderer over [`wisp_client::plugin_manager::PluginManager`].

use crate::{
    dialog::{self, Dialog, Hint, Tab},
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
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
use wisp_client::plugin_manager::{
    DiscoverEntry, MarketplaceEntry, PluginAction, PluginConfirm, PluginFlow, PluginManager,
    PluginTab, PluginTextInput, discover_detail, discover_entries, installed_detail,
    marketplace_detail, marketplace_entries, pending_marketplace_detail, short_rev, snapshot_of,
};
use wisp_protocol::events::{InstalledPluginSummary, PluginScope};

const ENLARGE_HINT: &str = "Make the terminal larger to see everything before confirming.";

#[derive(Default)]
pub(crate) struct PluginView {
    manager: PluginManager,
    detail: ReportView,
}

fn into_discovery(action: PluginAction) -> DiscoveryAction {
    match action {
        PluginAction::None => DiscoveryAction::None,
        PluginAction::Close => DiscoveryAction::Close,
        PluginAction::Dispatch(action) => DiscoveryAction::Refresh(action),
    }
}

impl PluginView {
    pub fn docked(&self) -> bool {
        self.manager.is_flow_active()
    }

    pub fn rendered_selection(&self) -> Option<&str> {
        self.manager.rendered_selection()
    }

    pub fn key_activates(&self, key: KeyEvent) -> bool {
        if self.manager.is_typing_input() {
            key.code == KeyCode::Enter
        } else if self.manager.is_awaiting_choice() {
            matches!(key.code, KeyCode::Enter | KeyCode::Char('1'..='9'))
        } else {
            matches!(
                key.code,
                KeyCode::Enter | KeyCode::Char('a' | 'd' | 'e' | 'i' | 'm' | 'u' | 'U')
            )
        }
    }

    pub fn invalidate(&mut self) {
        self.manager.invalidate();
    }

    pub fn handle_paste(&mut self, text: &str) -> DiscoveryAction {
        if self.manager.is_typing_input() {
            self.manager.handle_paste(text);
        }
        DiscoveryAction::None
    }

    pub fn handle_key(&mut self, key: KeyEvent, state: &UiState) -> DiscoveryAction {
        if key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL {
            return DiscoveryAction::Close;
        }
        if key.code == KeyCode::Esc {
            return into_discovery(self.manager.escape());
        }
        if self.manager.is_typing_input() {
            match key.code {
                KeyCode::Backspace => self.manager.backspace_input(),
                KeyCode::Enter => return into_discovery(self.manager.submit_input(state)),
                KeyCode::Char(ch)
                    if matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT) =>
                {
                    self.manager.push_input_char(ch);
                }
                _ => {}
            }
            return DiscoveryAction::None;
        }
        if self.manager.is_awaiting_choice() {
            if key.modifiers != KeyModifiers::NONE {
                return DiscoveryAction::None;
            }
            return match key.code {
                KeyCode::Up => {
                    self.manager.step_choice(false);
                    DiscoveryAction::None
                }
                KeyCode::Down => {
                    self.manager.step_choice(true);
                    DiscoveryAction::None
                }
                KeyCode::Enter => into_discovery(self.manager.choose_selected(state)),
                KeyCode::Char(digit @ '1'..='9') => {
                    let index = usize::from(digit as u8 - b'1');
                    into_discovery(self.manager.choose_index(index, state))
                }
                _ => DiscoveryAction::None,
            };
        }

        match key.code {
            KeyCode::Tab | KeyCode::Right => {
                self.manager.step_tab(true);
                self.detail = ReportView::default();
                return DiscoveryAction::None;
            }
            KeyCode::BackTab | KeyCode::Left => {
                self.manager.step_tab(false);
                self.detail = ReportView::default();
                return DiscoveryAction::None;
            }
            _ => {}
        }
        if !matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT) {
            return DiscoveryAction::None;
        }
        match key.code {
            KeyCode::Char(digit @ '1'..='3') => {
                if let Some(tab) = PluginTab::from_index(usize::from(digit as u8 - b'1')) {
                    self.manager.set_tab(tab);
                    self.detail = ReportView::default();
                }
                DiscoveryAction::None
            }
            KeyCode::Char('r') => into_discovery(self.manager.refresh(state)),
            KeyCode::Char('a') => {
                self.manager.begin_add_marketplace(state);
                DiscoveryAction::None
            }
            KeyCode::Char('i') => into_discovery(self.manager.begin_install(state)),
            KeyCode::Enter
                if matches!(
                    self.manager.tab(),
                    PluginTab::Discover | PluginTab::Marketplaces
                ) =>
            {
                into_discovery(self.manager.confirm_selected(state))
            }
            KeyCode::Char('e') => into_discovery(self.manager.toggle_enabled(state)),
            KeyCode::Char('u') => into_discovery(self.manager.update_selected(false, state)),
            KeyCode::Char('U') => into_discovery(self.manager.update_selected(true, state)),
            KeyCode::Char('d') => {
                self.manager.begin_remove(state);
                DiscoveryAction::None
            }
            KeyCode::Char('m') => into_discovery(self.manager.manage_mcp(state)),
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

    pub fn panel_height(&self, width: u16) -> u16 {
        match self.manager.flow() {
            None => 0,
            Some(PluginFlow::Input(_)) => 7,
            Some(PluginFlow::Confirm(confirm)) => {
                let inner_width = panel_width(width);
                let rows = confirm
                    .kind
                    .details()
                    .iter()
                    .flat_map(|row| wrapped(row, inner_width))
                    .count();
                let choices = confirm.kind.choices().len();
                let notice_rows = self
                    .manager
                    .notice()
                    .map(|text| wrapped(text, inner_width).len() + 1)
                    .unwrap_or(0);
                u16::try_from(3 + rows + usize::from(rows > 0) + choices + notice_rows)
                    .unwrap_or(u16::MAX)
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
            Some(PluginFlow::Input(input)) => {
                render_input(frame, area, input, notice.as_deref(), palette)
            }
            Some(PluginFlow::Confirm(confirm)) => {
                let (controls, painted) =
                    render_confirm(frame, area, confirm, notice.as_deref(), palette);
                self.manager.mark_confirm_painted(painted);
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
        let active_tab = self.manager.tab();
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let shift = |ch| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::SHIFT);
        let tabs: [Tab<'static>; 3] = [
            Tab {
                label: "1 Installed",
                selected: active_tab == PluginTab::Installed,
                key: key(KeyCode::Char('1')),
            },
            Tab {
                label: "2 Discover",
                selected: active_tab == PluginTab::Discover,
                key: key(KeyCode::Char('2')),
            },
            Tab {
                label: "3 Marketplaces",
                selected: active_tab == PluginTab::Marketplaces,
                key: key(KeyCode::Char('3')),
            },
        ];
        let mut hints = match active_tab {
            PluginTab::Installed => {
                let mut rows = vec![
                    Hint {
                        label: "e",
                        description: "on/off",
                        key: key(KeyCode::Char('e')),
                    },
                    Hint {
                        label: "u",
                        description: "update",
                        key: key(KeyCode::Char('u')),
                    },
                    Hint {
                        label: "d",
                        description: "uninstall",
                        key: key(KeyCode::Char('d')),
                    },
                ];
                if area.width >= 60 {
                    rows.extend([
                        Hint {
                            label: "m",
                            description: "MCP",
                            key: key(KeyCode::Char('m')),
                        },
                        Hint {
                            label: "i",
                            description: "install",
                            key: key(KeyCode::Char('i')),
                        },
                        Hint {
                            label: "U",
                            description: "update all",
                            key: shift('U'),
                        },
                    ]);
                }
                rows
            }
            PluginTab::Discover => vec![
                Hint {
                    label: "Enter",
                    description: "install",
                    key: key(KeyCode::Enter),
                },
                Hint {
                    label: "a",
                    description: "add marketplace",
                    key: key(KeyCode::Char('a')),
                },
            ],
            PluginTab::Marketplaces => {
                let mut rows = vec![
                    Hint {
                        label: "a",
                        description: "add",
                        key: key(KeyCode::Char('a')),
                    },
                    Hint {
                        label: "u",
                        description: "update",
                        key: key(KeyCode::Char('u')),
                    },
                    Hint {
                        label: "d",
                        description: "remove",
                        key: key(KeyCode::Char('d')),
                    },
                ];
                if area.width >= 60 {
                    rows.push(Hint {
                        label: "U",
                        description: "update all",
                        key: shift('U'),
                    });
                }
                rows
            }
        };
        hints.extend([
            Hint {
                label: "r",
                description: "refresh",
                key: key(KeyCode::Char('r')),
            },
            Hint {
                label: "Esc",
                description: "close",
                key: key(KeyCode::Esc),
            },
        ]);

        let layout = Dialog {
            title: "Plugins",
            tabs: &tabs,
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
        if state.plugins.pending() {
            status.push(Line::styled(
                terminal_row("Updating plugins…", width),
                Style::default().fg(palette.muted),
            ));
        }
        if let Some(error) = &state.plugins.error {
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
        let Some(snapshot) = snapshot_of(state) else {
            status.push(Line::raw(terminal_row(
                "Plugin catalog unavailable.",
                width,
            )));
            frame.render_widget(Paragraph::new(status), inner);
            return layout.controls;
        };

        let selected_key = self.manager.selected_key(state);
        match active_tab {
            PluginTab::Installed => self.render_installed_body(
                frame,
                inner,
                snapshot.plugins.as_slice(),
                selected_key.as_deref(),
                status,
                palette,
                "No plugins installed. Switch to Discover or press i to install.",
            ),
            PluginTab::Discover => {
                let entries = discover_entries(snapshot);
                self.render_discover_body(
                    frame,
                    inner,
                    &entries,
                    selected_key.as_deref(),
                    status,
                    palette,
                );
            }
            PluginTab::Marketplaces => {
                let entries = marketplace_entries(snapshot);
                self.render_marketplaces_body(
                    frame,
                    inner,
                    &entries,
                    snapshot.plugins.as_slice(),
                    selected_key.as_deref(),
                    status,
                    palette,
                );
            }
        }
        layout.controls
    }

    #[allow(clippy::too_many_arguments)]
    fn render_installed_body(
        &mut self,
        frame: &mut Frame<'_>,
        inner: Rect,
        plugins: &[InstalledPluginSummary],
        selected_key: Option<&str>,
        mut status: Vec<Line<'static>>,
        palette: Palette,
        empty_message: &str,
    ) {
        let width = usize::from(inner.width);
        if plugins.is_empty() {
            status.push(Line::raw(terminal_row(empty_message, width)));
            frame.render_widget(Paragraph::new(status), inner);
            return;
        }
        let selected_idx = selected_key
            .and_then(|key| plugins.iter().position(|item| item.plugin_id == key))
            .unwrap_or(0);
        let rows: Vec<Line<'static>> = plugins
            .iter()
            .enumerate()
            .map(|(idx, plugin)| installed_row(plugin, idx == selected_idx, width, palette))
            .collect();
        let detail_lines = installed_detail(&plugins[selected_idx]);
        self.render_split_list(
            frame,
            inner,
            status,
            rows,
            selected_idx,
            Some(plugins[selected_idx].plugin_id.clone()),
            &detail_lines,
        );
    }

    fn render_discover_body(
        &mut self,
        frame: &mut Frame<'_>,
        inner: Rect,
        entries: &[DiscoverEntry],
        selected_key: Option<&str>,
        mut status: Vec<Line<'static>>,
        palette: Palette,
    ) {
        let width = usize::from(inner.width);
        if entries.is_empty() {
            status.push(Line::raw(terminal_row(
                "No marketplace plugins available. Press a to add a marketplace.",
                width,
            )));
            frame.render_widget(Paragraph::new(status), inner);
            return;
        }
        let selected_idx = selected_key
            .and_then(|key| entries.iter().position(|item| item.plugin_id == key))
            .unwrap_or(0);
        let rows: Vec<Line<'static>> = entries
            .iter()
            .enumerate()
            .map(|(idx, entry)| discover_row(entry, idx == selected_idx, width, palette))
            .collect();
        let detail_lines = discover_detail(&entries[selected_idx]);
        self.render_split_list(
            frame,
            inner,
            status,
            rows,
            selected_idx,
            Some(entries[selected_idx].plugin_id.clone()),
            &detail_lines,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn render_marketplaces_body(
        &mut self,
        frame: &mut Frame<'_>,
        inner: Rect,
        marketplaces: &[MarketplaceEntry<'_>],
        installed: &[InstalledPluginSummary],
        selected_key: Option<&str>,
        mut status: Vec<Line<'static>>,
        palette: Palette,
    ) {
        let width = usize::from(inner.width);
        if marketplaces.is_empty() {
            status.push(Line::raw(terminal_row(
                "No marketplaces registered. Press a to add one.",
                width,
            )));
            frame.render_widget(Paragraph::new(status), inner);
            return;
        }
        let selected_idx = selected_key
            .and_then(|key| marketplaces.iter().position(|item| item.name() == key))
            .unwrap_or(0);
        let rows: Vec<Line<'static>> = marketplaces
            .iter()
            .enumerate()
            .map(|(idx, m)| marketplace_row(*m, idx == selected_idx, width, palette))
            .collect();
        let detail_lines = match marketplaces[selected_idx] {
            MarketplaceEntry::Registered(m) => marketplace_detail(m, installed),
            MarketplaceEntry::PendingProject(p) => pending_marketplace_detail(p),
        };
        self.render_split_list(
            frame,
            inner,
            status,
            rows,
            selected_idx,
            Some(marketplaces[selected_idx].name().to_owned()),
            &detail_lines,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn render_split_list(
        &mut self,
        frame: &mut Frame<'_>,
        inner: Rect,
        status: Vec<Line<'static>>,
        rows: Vec<Line<'static>>,
        selected_idx: usize,
        selected_key: Option<String>,
        detail_lines: &[String],
    ) {
        let available = usize::from(inner.height).saturating_sub(status.len());
        let list_rows = rows.len().min((available / 2).max(1)).min(available);
        let [header, list, detail] = Layout::vertical([
            Constraint::Length(u16::try_from(status.len()).unwrap_or(u16::MAX)),
            Constraint::Length(u16::try_from(list_rows).unwrap_or(u16::MAX)),
            Constraint::Min(0),
        ])
        .areas(inner);
        frame.render_widget(Paragraph::new(status), header);

        let first = selected_idx.saturating_sub(list_rows.saturating_sub(1));
        let visible_rows: Vec<Line<'static>> =
            rows.into_iter().skip(first).take(list_rows).collect();
        frame.render_widget(Paragraph::new(visible_rows), list);
        if list.height > 0 {
            self.manager.mark_browse_rendered(selected_key);
        }
        if detail.height > 1 {
            let [_, body] =
                Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(detail);
            self.detail.render(frame, body, detail_lines);
        }
    }
}

fn select_line(text: &str, selected: bool, width: usize, palette: Palette) -> Line<'static> {
    let row = terminal_row(text, width.saturating_sub(2));
    let line = Line::from(vec![
        Span::raw(if selected { "› " } else { "  " }),
        Span::raw(row),
    ]);
    if selected {
        line.style(palette.selection())
    } else {
        line
    }
}

fn installed_row(
    plugin: &InstalledPluginSummary,
    selected: bool,
    width: usize,
    palette: Palette,
) -> Line<'static> {
    let state = if plugin.enabled {
        "enabled"
    } else {
        "disabled"
    };
    let pending_mcp = plugin
        .mcp_servers
        .iter()
        .filter(|s| !s.approved && s.error.is_none())
        .count();
    let mcp_note = if pending_mcp > 0 {
        format!(" · {pending_mcp} MCP pending")
    } else {
        String::new()
    };
    let scope = if plugin.scope == PluginScope::Project {
        " [project]"
    } else {
        ""
    };
    let text = format!("{state}{mcp_note}{scope} · {}", plugin.plugin_id);
    select_line(&text, selected, width, palette)
}

fn discover_row(
    entry: &DiscoverEntry,
    selected: bool,
    width: usize,
    palette: Palette,
) -> Line<'static> {
    let status = if entry.installed {
        "installed"
    } else if entry.project_pending {
        "project pending"
    } else {
        "available"
    };
    let text = format!("{status} · {}", entry.plugin_id);
    select_line(&text, selected, width, palette)
}

fn marketplace_row(
    entry: MarketplaceEntry<'_>,
    selected: bool,
    width: usize,
    palette: Palette,
) -> Line<'static> {
    let text = match entry {
        MarketplaceEntry::Registered(marketplace) => {
            let scope = if marketplace.scope == PluginScope::Project {
                " · project"
            } else {
                ""
            };
            format!(
                "{} [{}{scope}] · {} plugin{}, rev {}",
                marketplace.name,
                marketplace.source_kind.as_str(),
                marketplace.plugin_count,
                if marketplace.plugin_count == 1 {
                    ""
                } else {
                    "s"
                },
                short_rev(marketplace.commit_sha.as_deref()),
            )
        }
        MarketplaceEntry::PendingProject(pending) => format!(
            "{} [{} · project pending] · press Enter to add",
            pending.name,
            pending.source_kind.as_str(),
        ),
    };
    select_line(&text, selected, width, palette)
}

fn panel_width(width: u16) -> usize {
    usize::from(width.saturating_sub(4)).max(1)
}

fn inset_body(body: Rect) -> Rect {
    Rect::new(
        body.x.saturating_add(1),
        body.y,
        body.width.saturating_sub(2),
        body.height,
    )
}

fn wrapped(content: &str, width: usize) -> Vec<String> {
    let safe = sanitize_for_terminal(content).replace('\n', " ");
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

fn title_fits(title: &str, area: Rect) -> bool {
    sanitize_for_terminal(title).width() <= usize::from(area.width.saturating_sub(6))
}

fn render_input(
    frame: &mut Frame<'_>,
    area: Rect,
    input: &PluginTextInput,
    notice: Option<&str>,
    palette: Palette,
) -> dialog::Controls {
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let hints = [
        Hint {
            label: "Enter",
            description: "submit",
            key: key(KeyCode::Enter),
        },
        Hint {
            label: "Esc",
            description: "cancel",
            key: key(KeyCode::Esc),
        },
    ];
    let layout = Dialog {
        title: input.title(),
        tabs: &[],
        filter: None,
        hints: &hints,
    }
    .render(frame, area, palette);
    let inner = inset_body(layout.body);
    let width = usize::from(inner.width);
    let muted = Style::default().fg(palette.muted);
    const PROMPT: &str = "› ";
    let clean = sanitize_for_terminal(&input.value).replace('\n', " ");
    let room = width.saturating_sub(PROMPT.width() + 1);
    let visible = if clean.width() > room && room > 1 {
        let mut tail = String::new();
        for ch in clean.chars().rev() {
            let candidate_width = tail.width() + ch.width().unwrap_or(0);
            if candidate_width + 1 > room {
                break;
            }
            tail.insert(0, ch);
        }
        format!("…{tail}")
    } else {
        clean
    };
    let cursor_x = inner.x + u16::try_from(PROMPT.width() + visible.width()).unwrap_or(0);
    let mut lines = vec![
        Line::from(vec![
            Span::styled(PROMPT, Style::default().fg(palette.primary)),
            Span::raw(visible),
        ]),
        Line::default(),
        Line::styled(terminal_row(input.prompt(), width), muted),
    ];
    if let Some(notice) = notice {
        lines.push(Line::styled(
            terminal_row(notice, width),
            Style::default().fg(palette.warning),
        ));
    }
    frame.render_widget(Paragraph::new(lines), inner);
    if inner.height >= 1 && inner.width > 0 {
        frame.set_cursor_position((cursor_x.min(inner.right().saturating_sub(1)), inner.y));
    }
    layout.controls
}

fn render_confirm(
    frame: &mut Frame<'_>,
    area: Rect,
    confirm: &PluginConfirm,
    notice: Option<&str>,
    palette: Palette,
) -> (dialog::Controls, bool) {
    let title = confirm.kind.title();
    let width = panel_width(area.width);
    let details: Vec<String> = confirm
        .kind
        .details()
        .iter()
        .flat_map(|row| wrapped(row, width))
        .collect();
    let choices = confirm.kind.choices();
    let detail_rows = details.len() + usize::from(!details.is_empty());
    let footer_rows = if area.width >= 28 { 1 } else { 2 };
    let will_be_complete = detail_rows + choices.len()
        <= usize::from(area.height.saturating_sub(2 + footer_rows))
        && title_fits(&title, area);
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let hints = if will_be_complete {
        let mut items = vec![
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
            items.extend([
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
        items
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
    let inner_width = usize::from(inner.width);
    let inner_height = usize::from(inner.height);
    let complete = detail_rows + choices.len() <= inner_height && title_fits(&title, area);
    let mut lines: Vec<Line<'static>> = Vec::new();
    if complete {
        lines.extend(details.into_iter().map(Line::raw));
        if detail_rows > 0 {
            lines.push(Line::default());
        }
    } else {
        let room = inner_height.saturating_sub(choices.len());
        lines.extend(
            wrapped(ENLARGE_HINT, inner_width)
                .into_iter()
                .take(room)
                .map(|row| Line::styled(row, Style::default().fg(palette.warning))),
        );
    }
    lines.extend(choices.iter().enumerate().map(|(index, label)| {
        choice_line(
            &(index + 1).to_string(),
            label,
            confirm.pick.selected() == Some(index),
            inner_width,
            palette,
        )
    }));
    if let Some(notice) = notice
        && lines.len() + 1 < inner_height
    {
        lines.push(Line::default());
        let room = inner_height.saturating_sub(lines.len());
        lines.extend(
            wrapped(notice, inner_width)
                .into_iter()
                .take(room)
                .map(|row| Line::styled(row, Style::default().fg(palette.warning))),
        );
    }
    frame.render_widget(Paragraph::new(lines), inner);
    (layout.controls, complete)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reducer::{CommandIdSource, CommandKind, UiAction};
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};
    use std::sync::Arc;
    use wisp_protocol::events::{
        InstalledPluginSummary, MarketplacePluginEntry, MarketplaceSourceKind,
        PluginMarketplaceSummary, PluginMcpServerSummary, PluginsSnapshot,
    };

    #[derive(Default)]
    struct Ids(usize);
    impl CommandIdSource for Ids {
        fn next_id(&mut self, kind: CommandKind) -> String {
            self.0 += 1;
            format!("{}-{}", kind.prefix(), self.0)
        }
    }

    fn buffer_text(buffer: &Buffer) -> String {
        let area = buffer.area;
        let mut out = String::new();
        for y in area.y..area.bottom() {
            let mut row = String::new();
            for x in area.x..area.right() {
                row.push_str(buffer[(x, y)].symbol());
            }
            out.push_str(row.trim_end());
            out.push('\n');
        }
        out
    }

    fn sample_state() -> UiState {
        let mut state = UiState::unconfigured();
        state.plugins.snapshot = Some(Arc::new(PluginsSnapshot {
            marketplaces: vec![PluginMarketplaceSummary {
                name: "market".into(),
                source_kind: MarketplaceSourceKind::Github,
                source: "owner/market".into(),
                git_ref: Some("main".into()),
                commit_sha: Some("0123456789abcdef".into()),
                plugin_count: 2,
                plugins: vec![
                    MarketplacePluginEntry {
                        name: "demo".into(),
                        description: "Installed plugin".into(),
                        version: Some("1.0.0".into()),
                    },
                    MarketplacePluginEntry {
                        name: "extra".into(),
                        description: "New plugin".into(),
                        version: Some("0.3.0".into()),
                    },
                ],
                updated_at: "2026-12-01T00:00:00Z".into(),
                diagnostics: vec![],
                scope: PluginScope::User,
            }],
            plugins: vec![InstalledPluginSummary {
                plugin_id: "demo@market".into(),
                name: "demo".into(),
                marketplace: "market".into(),
                version: Some("1.0.0".into()),
                description: "Demo description".into(),
                enabled: true,
                commit_sha: "0123456789abcdef".into(),
                skill_names: vec!["demo:review".into()],
                command_names: vec!["demo:lint".into()],
                mcp_server_names: vec!["demo-mcp".into()],
                mcp_servers: vec![PluginMcpServerSummary {
                    name: "demo-mcp".into(),
                    approved: false,
                    launch: None,
                    error: None,
                }],
                unsupported_hooks: vec![],
                unsupported_agents: vec![],
                unsupported_lsp: vec![],
                diagnostics: vec![],
                scope: PluginScope::User,
            }],
            project_trusted: false,
            pending_marketplaces: vec![],
            pending_plugins: vec![],
            project_diagnostics: vec![],
        }));
        state
    }

    #[test]
    fn renders_tabs_and_installs_available_plugin_from_discover() {
        let state = sample_state();
        let mut view = PluginView::default();
        let palette = Palette::default();
        let mut terminal = Terminal::new(TestBackend::new(90, 24)).unwrap();

        terminal
            .draw(|frame| {
                view.render(frame, frame.area(), &state, palette);
            })
            .unwrap();
        let rendered_installed = buffer_text(terminal.backend().buffer());
        assert!(rendered_installed.contains("─ Plugins ─"));
        assert!(rendered_installed.contains("demo@market"));
        assert!(rendered_installed.contains("demo:review"));

        // Switch to Discover tab via `2`, select `extra@market`, paint, then press Enter.
        view.handle_key(
            KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE),
            &state,
        );
        view.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &state);
        terminal
            .draw(|frame| {
                view.render(frame, frame.area(), &state, palette);
            })
            .unwrap();
        let rendered_discover = buffer_text(terminal.backend().buffer());
        assert!(rendered_discover.contains("available · extra@market"));

        let action = view.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &state);
        assert!(matches!(
            action,
            DiscoveryAction::Refresh(UiAction::Plugin(wisp_client::commands::PluginCommand::Install { ref spec }))
                if spec == "extra@market"
        ));
    }

    #[test]
    fn confirm_dialog_guards_choices_until_painted_and_draws_enlarge_hint_when_cramped() {
        let state = sample_state();
        let mut view = PluginView::default();
        let palette = Palette::default();
        let mut full_terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        full_terminal
            .draw(|frame| {
                view.render(frame, frame.area(), &state, palette);
            })
            .unwrap();

        view.handle_key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &state,
        );
        assert!(view.docked());

        // Cramped terminal shows ENLARGE_HINT and refuses confirmation.
        let mut tiny_terminal = Terminal::new(TestBackend::new(60, 7)).unwrap();
        tiny_terminal
            .draw(|frame| {
                view.render(frame, frame.area(), &state, palette);
            })
            .unwrap();
        assert!(buffer_text(tiny_terminal.backend().buffer()).contains("Make the terminal larger"));
        assert!(matches!(
            view.handle_key(
                KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE),
                &state
            ),
            DiscoveryAction::None
        ));

        // Full terminal paints choices cleanly and accepts `2` (purge data).
        full_terminal
            .draw(|frame| {
                view.render(frame, frame.area(), &state, palette);
            })
            .unwrap();
        let action = view.handle_key(
            KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE),
            &state,
        );
        let mut ids = Ids::default();
        let _ = ids.next_id(CommandKind::GetPlugins);
        assert!(matches!(
            action,
            DiscoveryAction::Refresh(UiAction::Plugin(wisp_client::commands::PluginCommand::Uninstall {
                ref spec,
                purge_data: true,
            })) if spec == "demo@market"
        ));
    }

    #[test]
    fn key_activates_ignores_browse_tab_digits_and_confirm_renders_busy_notice() {
        use crate::reducer::{ActiveCommand, ActiveCommandType};

        let mut state = sample_state();
        let mut view = PluginView::default();
        let palette = Palette::default();

        // Browse-mode digits `1..=3` switch tabs without triggering `key_activates`.
        for digit in ['1', '2', '3'] {
            assert!(!view.key_activates(KeyEvent::new(KeyCode::Char(digit), KeyModifiers::NONE)));
        }

        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| {
                view.render(frame, frame.area(), &state, palette);
            })
            .unwrap();
        view.handle_key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &state,
        );
        assert!(view.key_activates(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE)));

        terminal
            .draw(|frame| {
                view.render(frame, frame.area(), &state, palette);
            })
            .unwrap();

        // Busy state during confirm sets notice and renders it visibly inside `render_confirm`.
        state.current_command = Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        });
        assert!(matches!(
            view.handle_key(
                KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE),
                &state
            ),
            DiscoveryAction::None
        ));
        terminal
            .draw(|frame| {
                view.render(frame, frame.area(), &state, palette);
            })
            .unwrap();
        assert!(
            buffer_text(terminal.backend().buffer()).contains("Wait for the current operation")
        );
    }

    #[test]
    fn renders_project_badges_and_pending_marketplace_confirmation() {
        use wisp_protocol::events::PendingProjectMarketplace;

        let mut state = sample_state();
        let mut snap = (**state.plugins.snapshot.as_ref().unwrap()).clone();
        snap.project_trusted = true;
        snap.plugins[0].scope = PluginScope::Project;
        snap.pending_marketplaces = vec![PendingProjectMarketplace {
            name: "team-market".into(),
            source_kind: MarketplaceSourceKind::Github,
            source: "acme/team-plugins".into(),
            git_ref: Some("main".into()),
            source_file: "/repo/.wisp/settings.json".into(),
            requires_confirmation: true,
        }];
        state.plugins.snapshot = Some(Arc::new(snap));

        let mut view = PluginView::default();
        let palette = Palette::default();
        let mut terminal = Terminal::new(TestBackend::new(90, 24)).unwrap();
        terminal
            .draw(|frame| {
                view.render(frame, frame.area(), &state, palette);
            })
            .unwrap();
        assert!(buffer_text(terminal.backend().buffer()).contains("[project]"));

        // Switch to Marketplaces tab (`3`) and select pending project marketplace (`Down`), then `Enter`.
        view.handle_key(
            KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE),
            &state,
        );
        view.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &state);
        terminal
            .draw(|frame| {
                view.render(frame, frame.area(), &state, palette);
            })
            .unwrap();
        assert!(buffer_text(terminal.backend().buffer()).contains("project pending"));

        view.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &state);
        assert!(view.docked());
        terminal
            .draw(|frame| {
                view.render(frame, frame.area(), &state, palette);
            })
            .unwrap();
        let confirm_text = buffer_text(terminal.backend().buffer());
        assert!(confirm_text.contains("Add project marketplace team-market"));
        assert!(confirm_text.contains("Confirm and add remote marketplace"));
    }
}
