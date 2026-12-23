//! Local TUI command routing, completion popup, and `/help` presentation.

use crate::dialog::{self, Dialog, Hint};
use crate::model_picker::ModelCommand;
use crate::mouse::Rows;
use crate::prompt_editor::PromptEditor;
use crate::startup_logo::LogoChoice;
use crate::theme::{self, Palette};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Paragraph},
};
use std::ops::Range;
use std::sync::OnceLock;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use wisp_client::commands::{
    ClassifiedCommand, LocalCommandSpec, SharedCommand, classify_with_locals,
    is_supported_token_with_locals, merge_command_descriptors, usage_with_locals,
};
use wisp_protocol::{
    commands::AgentMode,
    events::{CommandDescriptor, SkillCatalogSnapshot},
};

pub(crate) use wisp_client::commands::{CompletionItem, CompletionView, SessionCommand};
#[cfg(test)]
pub(crate) use wisp_client::commands::{MAX_SHELL_COMMAND_CHARS, session_command};

pub(crate) enum Command {
    Help,
    Reload,
    Init,
    History,
    UpdateGuidance,
    Theme(Option<&'static theme::Theme>),
    Logo(Option<LogoChoice>),
    Verbosity(Option<crate::transcript_view::Verbosity>),
    Mode(AgentMode),
    Context,
    Diff,
    Queue,
    Skills,
    Plugin(wisp_client::commands::PluginCommand),
    Mcp,
    Permissions(Option<wisp_protocol::commands::PermissionMode>),
    Codemode(Option<wisp_protocol::commands::CodemodeSetting>),
    CodemodePresentation(wisp_protocol::commands::CodemodePresentation),
    /// Show the subagents setting, or turn subagents on or off.
    Subagents(Option<bool>),
    /// Choose the model fresh subagents use; `None` clears the choice.
    SubagentModel(Option<String>),
    AutoCompaction(bool),
    Search(Option<bool>),
    Compact(Option<String>),
    /// `/cd`: the folder to work from, as typed.
    ChangeDirectory(String),
    /// `/ps`: focus the running background processes in the side panel.
    Processes,
    /// `/kill`: the process to stop, by `/ps` number or id.
    KillProcess(String),
    /// `!<command>`: run one local shell command outside model history.
    Shell(String),
    Quit,
    Model(ModelCommand),
    Session(SessionCommand),
    Invalid(String),
}

fn logo_command() -> &'static CommandDescriptor {
    static COMMAND: OnceLock<CommandDescriptor> = OnceLock::new();
    COMMAND.get_or_init(|| CommandDescriptor {
        name: "logo".into(),
        description: "Preview or choose a startup logo".into(),
        slash_command: "/logo".into(),
        slash_aliases: Vec::new(),
        order: theme::command().order + 1,
    })
}

fn verbosity_command() -> &'static CommandDescriptor {
    static COMMAND: OnceLock<CommandDescriptor> = OnceLock::new();
    COMMAND.get_or_init(|| CommandDescriptor {
        name: "verbosity".into(),
        description: "Set transcript verbosity (low, medium, high)".into(),
        slash_command: "/verbosity".into(),
        slash_aliases: Vec::new(),
        order: logo_command().order + 1,
    })
}

fn tui_local_commands() -> [LocalCommandSpec<'static>; 3] {
    [
        LocalCommandSpec {
            descriptor: theme::command(),
            usage: "/theme [name] [light|dark]",
            replace_backend: true,
        },
        LocalCommandSpec {
            descriptor: logo_command(),
            usage: "/logo [name]",
            replace_backend: false,
        },
        LocalCommandSpec {
            descriptor: verbosity_command(),
            usage: "/verbosity [low|medium|high]",
            replace_backend: false,
        },
    ]
}

/// Actual Rust syntax; descriptions and display order come from discovery.
fn usage(name: &str) -> Option<&'static str> {
    usage_with_locals(name, &tui_local_commands())
}

fn command_descriptors(catalog: Option<&[CommandDescriptor]>) -> Vec<&CommandDescriptor> {
    merge_command_descriptors(catalog, &tui_local_commands())
}

pub(crate) fn classify(text: &str, catalog: Option<&[CommandDescriptor]>) -> Option<Command> {
    let classified = classify_with_locals(text, catalog, &tui_local_commands(), "the Rust TUI")?;
    Some(match classified {
        ClassifiedCommand::Local { name, tail, .. } => match name.as_str() {
            "theme" => parse_theme(&tail),
            "logo" => parse_logo(&tail),
            "verbosity" => parse_verbosity(&tail),
            _ => unreachable!("all TUI local commands are handled"),
        },
        ClassifiedCommand::Shared(command) => match command {
            SharedCommand::Help => Command::Help,
            SharedCommand::Reload => Command::Reload,
            SharedCommand::Init => Command::Init,
            SharedCommand::History => Command::History,
            SharedCommand::UpdateGuidance => Command::UpdateGuidance,
            SharedCommand::Mode(mode) => Command::Mode(mode),
            SharedCommand::Context => Command::Context,
            SharedCommand::Diff => Command::Diff,
            SharedCommand::Queue => Command::Queue,
            SharedCommand::Skills => Command::Skills,
            SharedCommand::Plugin(command) => Command::Plugin(command),
            SharedCommand::Mcp => Command::Mcp,
            SharedCommand::Permissions(mode) => Command::Permissions(mode),
            SharedCommand::Codemode(setting) => Command::Codemode(setting),
            SharedCommand::CodemodePresentation(presentation) => {
                Command::CodemodePresentation(presentation)
            }
            SharedCommand::Subagents(enabled) => Command::Subagents(enabled),
            SharedCommand::SubagentModel(model) => Command::SubagentModel(model),
            SharedCommand::AutoCompaction(enabled) => Command::AutoCompaction(enabled),
            SharedCommand::Search(enabled) => Command::Search(enabled),
            SharedCommand::Compact(instructions) => Command::Compact(instructions),
            SharedCommand::ChangeDirectory(path) => Command::ChangeDirectory(path),
            SharedCommand::Processes => Command::Processes,
            SharedCommand::KillProcess(target) => Command::KillProcess(target),
            SharedCommand::Shell(command) => Command::Shell(command),
            SharedCommand::Quit => Command::Quit,
            SharedCommand::Model(command) => Command::Model(command),
            SharedCommand::Session(command) => Command::Session(command),
            SharedCommand::Invalid(message) => Command::Invalid(message),
        },
    })
}

fn parse_theme(tail: &str) -> Command {
    let choice = match tail.split_whitespace().collect::<Vec<_>>().as_slice() {
        [] => return Command::Theme(None),
        [name] => theme::resolve(name),
        [family, mode] => theme::resolve_mode(family, mode),
        _ => return Command::Invalid("Usage: /theme [name] [light|dark]".into()),
    };
    match choice {
        Some(theme) => Command::Theme(Some(theme)),
        None => Command::Invalid("Unknown theme or mode. Use /theme to browse Wisp themes.".into()),
    }
}

fn parse_logo(tail: &str) -> Command {
    match tail.split_whitespace().collect::<Vec<_>>().as_slice() {
        [] => Command::Logo(None),
        [name] => match LogoChoice::resolve(name) {
            Some(choice) => Command::Logo(Some(choice)),
            None => Command::Invalid(
                "Unknown startup logo. Use /logo to browse available logos.".into(),
            ),
        },
        _ => Command::Invalid("Usage: /logo [name]".into()),
    }
}

fn parse_verbosity(tail: &str) -> Command {
    match tail.split_whitespace().collect::<Vec<_>>().as_slice() {
        [] => Command::Verbosity(None),
        [level] => match crate::transcript_view::Verbosity::resolve(level) {
            Some(verbosity) => Command::Verbosity(Some(verbosity)),
            None => Command::Invalid("Usage: /verbosity [low|medium|high]".into()),
        },
        _ => Command::Invalid("Usage: /verbosity [low|medium|high]".into()),
    }
}

pub(crate) fn is_supported_token(token: &str, catalog: Option<&[CommandDescriptor]>) -> bool {
    is_supported_token_with_locals(token, catalog, &tui_local_commands())
}

#[derive(Default)]
pub(crate) struct Completion(wisp_client::commands::Completion);

impl Completion {
    // The scheduler preserves this painted choice while draining a finite event prefix.
    pub fn rendered_selection(&self) -> Option<&str> {
        self.0.rendered_selection()
    }

    /// Follows the composer, listing folders again when a `/cd` path changes.
    /// `cwd` is where a relative path starts: the folder the backend reports.
    pub fn sync(&mut self, editor: &PromptEditor, cwd: Option<&str>) {
        self.0.sync(
            editor.text(),
            editor.cursor_offset(),
            editor.selection_range().is_some(),
            cwd,
        );
    }

    pub fn invalidate(&mut self) {
        self.0.invalidate();
    }

    pub fn dismiss(&mut self) {
        self.0.dismiss();
    }

    pub fn view<'a>(
        &'a self,
        catalog: Option<&'a [CommandDescriptor]>,
        skills: Option<&'a SkillCatalogSnapshot>,
    ) -> Option<CompletionView<'a>> {
        self.0
            .view_with_locals(catalog, skills, &tui_local_commands())
    }

    pub fn move_selection(&mut self, down: bool, count: usize) {
        self.0.move_selection(down, count);
    }

    pub fn select_mouse(&mut self, index: usize, count: usize) -> bool {
        self.0.select_mouse(index, count)
    }

    pub fn mark_rendered(&mut self, name: String) {
        self.0.mark_rendered(name);
    }

    /// A selection may fill text only after that exact choice has been displayed.
    pub fn replacement(
        &self,
        item: CompletionItem<'_>,
        editor: &PromptEditor,
    ) -> Option<(Range<usize>, String)> {
        self.0
            .replacement_with_locals(item, editor.text(), &tui_local_commands())
    }

    /// Whether the typed text is already complete, so Enter submits it rather than
    /// taking the selection. For `/cd` that is a path naming a folder: Enter moves
    /// there, while Tab still descends into the selected subfolder.
    pub fn is_exact(&self, item: CompletionItem<'_>) -> bool {
        self.0.is_exact(item)
    }
}

fn highlighted_match_spans(
    label: &str,
    query: &str,
    normal: Style,
    matched: Style,
) -> Vec<Span<'static>> {
    let graphemes: Vec<&str> = label.graphemes(true).collect();
    if graphemes.is_empty() {
        return Vec::new();
    }
    let query_lower: Vec<String> = query.graphemes(true).map(str::to_lowercase).collect();
    if query_lower.is_empty() {
        return vec![Span::styled(label.to_owned(), normal)];
    }
    let label_lower: Vec<String> = graphemes.iter().map(|g| g.to_lowercase()).collect();
    let mut flags = vec![false; graphemes.len()];

    if label_lower.len() >= query_lower.len() && label_lower[..query_lower.len()] == query_lower[..]
    {
        flags[..query_lower.len()].fill(true);
    } else if label.ends_with('…') && label_lower.len() > 1 {
        let prefix_len = (label_lower.len() - 1).min(query_lower.len());
        if prefix_len > 0 && label_lower[..prefix_len] == query_lower[..prefix_len] {
            flags[..prefix_len].fill(true);
        }
    }
    if !flags.iter().any(|&m| m) && query_lower.len() <= label_lower.len() {
        if let Some(start) = (0..=(label_lower.len() - query_lower.len()))
            .find(|&idx| label_lower[idx..idx + query_lower.len()] == query_lower[..])
        {
            flags[start..start + query_lower.len()].fill(true);
        } else {
            let mut matched_indices = Vec::with_capacity(query_lower.len());
            let mut q_idx = 0;
            for (l_idx, grapheme) in label_lower.iter().enumerate() {
                if grapheme == &query_lower[q_idx] {
                    matched_indices.push(l_idx);
                    q_idx += 1;
                    if q_idx == query_lower.len() {
                        break;
                    }
                }
            }
            if q_idx == query_lower.len() {
                for idx in matched_indices {
                    flags[idx] = true;
                }
            }
        }
    }

    let mut spans = Vec::new();
    let mut current = String::new();
    let mut current_match = flags[0];
    for (grapheme, is_match) in graphemes.into_iter().zip(flags) {
        if is_match != current_match && !current.is_empty() {
            spans.push(Span::styled(
                std::mem::take(&mut current),
                if current_match { matched } else { normal },
            ));
        }
        current_match = is_match;
        current.push_str(grapheme);
    }
    if !current.is_empty() {
        spans.push(Span::styled(
            current,
            if current_match { matched } else { normal },
        ));
    }
    spans
}

pub(crate) fn render_completion(
    frame: &mut Frame<'_>,
    area: Rect,
    view: &CompletionView<'_>,
    palette: Palette,
) -> Rows {
    const PREFIX_W: usize = 1;
    const LABEL_DESC_GAP: usize = 2;

    if area.width == 0 || area.height == 0 || view.items.is_empty() {
        return Rows::default();
    }
    let height = usize::from(area.height);
    let offset = view.selected.saturating_sub(height.saturating_sub(1));
    let (content_x, content_w) = if usize::from(area.width) > PREFIX_W * 2 {
        (
            area.x + PREFIX_W as u16,
            usize::from(area.width) - PREFIX_W * 2,
        )
    } else {
        (area.x, usize::from(area.width))
    };
    let clean_line = |text: &str| crate::ui::sanitize_for_terminal(text).replace('\n', " ");
    let has_desc = view
        .items
        .iter()
        .any(|item| !clean_line(&item.description()).is_empty());
    let widest_label = view
        .items
        .iter()
        .map(|item| clean_line(&item.spelling()).width())
        .max()
        .unwrap_or(0);
    let (label_col_w, desc_x, desc_w) = if has_desc && content_w >= 16 {
        let max_label_w = (content_w / 2)
            .max(12)
            .min(content_w.saturating_sub(LABEL_DESC_GAP + 6));
        let label_col_w = widest_label.max(1).min(max_label_w);
        let desc_x = content_x + label_col_w as u16 + LABEL_DESC_GAP as u16;
        let desc_w = content_w.saturating_sub(label_col_w + LABEL_DESC_GAP);
        (label_col_w, desc_x, desc_w)
    } else {
        (content_w, content_x, 0)
    };
    let clean_query = clean_line(view.query);

    for (row_idx, item) in view.items.iter().enumerate().skip(offset).take(height) {
        let selected = row_idx == view.selected;
        let row_area = Rect::new(area.x, area.y + (row_idx - offset) as u16, area.width, 1);
        let base = if selected {
            palette.selection()
        } else {
            palette.base()
        };
        frame.render_widget(Block::default().style(base), row_area);

        let (normal, matched, desc_style) = if selected {
            (
                palette
                    .selected_row(Style::default().fg(palette.foreground))
                    .remove_modifier(Modifier::BOLD),
                palette
                    .selected_row(Style::default().fg(palette.primary))
                    .add_modifier(Modifier::BOLD),
                palette
                    .selected_row(Style::default().fg(palette.muted))
                    .remove_modifier(Modifier::BOLD),
            )
        } else {
            (
                Style::default().fg(palette.foreground),
                Style::default()
                    .fg(palette.primary)
                    .add_modifier(Modifier::BOLD),
                Style::default().fg(palette.muted),
            )
        };

        let raw_label = clean_line(&item.spelling());
        let label_text = crate::session_picker::terminal_row(&raw_label, label_col_w);
        let spans = highlighted_match_spans(&label_text, &clean_query, normal, matched);
        frame.render_widget(
            Paragraph::new(Line::from(spans)),
            Rect::new(content_x, row_area.y, label_col_w as u16, 1),
        );

        if desc_w > 0 {
            let raw_desc = clean_line(&item.description());
            if !raw_desc.is_empty() {
                let desc_text = crate::session_picker::terminal_row(&raw_desc, desc_w);
                frame.render_widget(
                    Paragraph::new(Span::styled(desc_text, desc_style)),
                    Rect::new(desc_x, row_area.y, desc_w as u16, 1),
                );
            }
        }
    }
    Rows::new(area, offset, view.items.len(), 1)
}

#[derive(Default)]
pub(crate) struct Help {
    pub offset: usize,
}

impl Help {
    pub fn scroll(&mut self, key: crossterm::event::KeyCode, rows: usize) {
        use crossterm::event::KeyCode;
        self.offset = match key {
            KeyCode::Up => self.offset.saturating_sub(1),
            KeyCode::Down => self.offset.saturating_add(1),
            KeyCode::PageUp => self.offset.saturating_sub(5),
            KeyCode::PageDown => self.offset.saturating_add(5),
            KeyCode::Home => 0,
            KeyCode::End => rows.saturating_sub(1),
            _ => self.offset,
        }
        .min(rows.saturating_sub(1));
    }
}

pub(crate) fn help_rows(
    catalog: Option<&[CommandDescriptor]>,
    palette: Palette,
    bindings: &crate::keybindings::Bindings,
) -> Vec<Line<'static>> {
    command_descriptors(catalog)
        .into_iter()
        .filter_map(|item| {
            let syntax = usage(&item.name)?;
            let mut rows = vec![
                Line::styled(syntax, Style::default().fg(palette.primary)),
                Line::raw(if item.name == "update" {
                    "Show external update and matching Rust rebuild instructions (no installation)."
                        .into()
                } else {
                    crate::ui::sanitize_for_terminal(&item.description)
                }),
            ];
            if !item.slash_aliases.is_empty() {
                rows.push(Line::raw(format!(
                    "Aliases: {}",
                    crate::ui::sanitize_for_terminal(&item.slash_aliases.join(", "))
                )));
            }
            Some(rows)
        })
        .flatten()
        .chain([
            Line::styled("@ project files", Style::default().fg(palette.primary)),
            Line::raw("Type @ to find paths; ↑↓ select, Enter insert (not submit)."),
            Line::raw(
                "Tab fuzzy/tree; ←/→ folders; Esc close; Tab at a dismissed reference refreshes.",
            ),
            Line::raw(
                "Only paths are inserted. Limited snapshots may omit files; discovery stays in Python.",
            ),
            Line::raw(
                match bindings.label(crate::keybindings::Action::ToggleTheme).as_str() {
                    "Unbound" => {
                        "/theme previews families. ← light, → dark. Enter applies, Esc restores. Bind theme.toggle to switch modes."
                            .to_owned()
                    }
                    key => format!(
                        "{key} toggles light and dark. /theme previews families. Enter applies, Esc restores."
                    ),
                },
            ),
            Line::raw(format!(
                "{} opens the session tree to switch branches (/tree).",
                bindings.label(crate::keybindings::Action::SessionTree)
            )),
            Line::raw("Ctrl+G shows the resolved shortcuts for the focused workflow."),
            Line::raw("Mouse navigation is on by default; WISP_TUI_MOUSE=0 disables it."),
            Line::raw(
                "Wheel scrolls; click selects; Enter activates. Outside click closes a popup.",
            ),
            Line::raw(format!(
                "Approvals/trust remain keyboard-only. Drag in the transcript, or browse ({}) and press y, to copy.",
                bindings.label(crate::keybindings::Action::Browse)
            )),
        ])
        .chain(
            bindings
                .help_entries()
                .into_iter()
                .map(|entry| Line::raw(format!("{}: {}", entry.label, entry.description))),
        )
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_help(
    frame: &mut Frame<'_>,
    area: Rect,
    help: &Help,
    catalog: Option<&[CommandDescriptor]>,
    loading: bool,
    error: Option<&str>,
    palette: Palette,
    bindings: &crate::keybindings::Bindings,
) -> dialog::Controls {
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let mut hints = vec![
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
        Hint {
            label: "↑",
            description: "up",
            key: key(KeyCode::Up),
        },
        Hint {
            label: "↓",
            description: "down",
            key: key(KeyCode::Down),
        },
    ];
    if area.width >= 56 {
        hints.extend([
            Hint {
                label: "PgUp",
                description: "page",
                key: key(KeyCode::PageUp),
            },
            Hint {
                label: "PgDn",
                description: "page",
                key: key(KeyCode::PageDown),
            },
        ]);
    }
    let layout = Dialog {
        title: "Commands",
        tabs: &[],
        filter: None,
        hints: &hints,
    }
    .render(frame, area, palette);
    if layout.body.width == 0 || layout.body.height == 0 {
        return layout.controls;
    }
    let mut rows = Vec::new();
    if loading {
        rows.push(Line::raw("Loading commands…"));
    }
    if let Some(error) = error {
        rows.push(Line::raw(crate::ui::sanitize_for_terminal(error)));
    }
    rows.extend(help_rows(catalog, palette, bindings));
    if rows.is_empty() {
        rows.push(Line::raw("No commands available. Press r to retry."));
    }
    let offset = help.offset.min(rows.len().saturating_sub(1));
    frame.render_widget(
        Paragraph::new(rows.into_iter().skip(offset).collect::<Vec<_>>()),
        layout.body,
    );
    layout.controls
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    #[test]
    fn search_command_accepts_only_on_off_or_status() {
        assert!(matches!(
            classify("/search", None),
            Some(Command::Search(None))
        ));
        assert!(matches!(
            classify("/search on", None),
            Some(Command::Search(Some(true)))
        ));
        assert!(matches!(
            classify("/search off", None),
            Some(Command::Search(Some(false)))
        ));
        assert!(matches!(
            classify("/search maybe", None),
            Some(Command::Invalid(_))
        ));
    }

    #[test]
    fn subagents_arguments() {
        let parsed = |input| match classify(input, None) {
            Some(Command::Subagents(enabled)) => Ok((enabled, None)),
            Some(Command::SubagentModel(model)) => Ok((None, Some(model))),
            Some(Command::Invalid(_)) => Err(()),
            _ => panic!("{input} is not a subagents command"),
        };
        assert_eq!(parsed("/subagents"), Ok((None, None)));
        assert_eq!(parsed("/subagents on"), Ok((Some(true), None)));
        assert_eq!(parsed("/subagents off"), Ok((Some(false), None)));
        assert_eq!(
            parsed("/subagents model small-model"),
            Ok((None, Some(Some("small-model".to_owned()))))
        );
        // A dash clears the choice, as it clears an effort in `/model`.
        assert_eq!(parsed("/subagents model -"), Ok((None, Some(None))));
        for invalid in [
            "/subagents maybe",
            "/subagents model",
            "/subagents model a b",
        ] {
            assert_eq!(parsed(invalid), Err(()), "{invalid}");
        }
    }

    #[test]
    fn codemode_takes_one_setting() {
        use wisp_protocol::commands::CodemodeSetting;
        let parsed = |input| match classify(input, None) {
            Some(Command::Codemode(setting)) => Ok(setting),
            Some(Command::Invalid(_)) => Err(()),
            _ => panic!("{input} is not a codemode command"),
        };
        assert_eq!(parsed("/codemode"), Ok(None));
        assert_eq!(
            parsed("/codemode automatic"),
            Ok(Some(CodemodeSetting::Automatic))
        );
        assert_eq!(
            parsed("/codemode always"),
            Ok(Some(CodemodeSetting::Always))
        );
        assert_eq!(parsed("/codemode never"), Ok(Some(CodemodeSetting::Never)));
        assert_eq!(parsed("/codemode sometimes"), Err(()));
    }

    #[test]
    fn codemode_presentation_is_independent() {
        use wisp_protocol::commands::CodemodePresentation;
        for (choice, expected) in [
            (
                "direct_and_codemode",
                CodemodePresentation::DirectAndCodemode,
            ),
            ("codemode_only", CodemodePresentation::CodemodeOnly),
        ] {
            assert!(matches!(
                classify(&format!("/codemode presentation {choice}"), None),
                Some(Command::CodemodePresentation(actual)) if actual == expected
            ));
        }
        for invalid in [
            "/codemode presentation",
            "/codemode codemode_only",
            "/codemode presentation always",
            "/codemode never presentation codemode_only",
        ] {
            assert!(matches!(classify(invalid, None), Some(Command::Invalid(_))));
        }
    }

    #[test]
    fn reload_is_a_no_argument_command() {
        assert!(matches!(classify("/reload", None), Some(Command::Reload)));
        assert!(matches!(classify("/RELOAD", None), Some(Command::Reload)));
        assert!(matches!(
            classify("/reload now", None),
            Some(Command::Invalid(_))
        ));
    }

    #[test]
    fn cd_takes_whole_path() {
        assert!(matches!(
            classify("/cd ~/my work/app ", None),
            Some(Command::ChangeDirectory(path)) if path == "~/my work/app"
        ));
        assert!(matches!(
            classify("/cd", None),
            Some(Command::Invalid(usage)) if usage == "Usage: /cd <path>"
        ));
    }

    #[test]
    fn ps_and_kill_parse() {
        assert!(matches!(classify("/ps", None), Some(Command::Processes)));
        assert!(matches!(
            classify("/kill 2", None),
            Some(Command::KillProcess(target)) if target == "2"
        ));
        for invalid in ["/kill", "/kill 1 2", "/ps 1"] {
            assert!(
                matches!(classify(invalid, None), Some(Command::Invalid(_))),
                "{invalid}"
            );
        }
    }

    #[test]
    fn cd_completes_folders() {
        let root = std::env::temp_dir().join(format!("wisp-cd-composer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src/ui")).unwrap();
        std::fs::create_dir_all(root.join("scripts")).unwrap();
        let cwd = root.to_str().unwrap();
        let mut completion = Completion::default();
        let mut editor = PromptEditor::default();
        editor.insert_paste("/cd s");
        completion.sync(&editor, Some(cwd));
        let view = completion.view(None, None).unwrap();
        let spellings: Vec<_> = view.items.iter().map(|item| item.spelling()).collect();
        assert_eq!(spellings, ["scripts/", "src/"]);
        // A partial name is not a folder yet, so Enter takes the selection.
        assert!(!completion.is_exact(view.items[1]));
        completion.mark_rendered("src/".into());
        let item = completion.view(None, None).unwrap().items[1];
        let (range, replacement) = completion.replacement(item, &editor).unwrap();
        editor.replace_range(range, &replacement);
        assert_eq!(editor.text(), "/cd src/");

        // A typed folder submits on Enter, while Tab can still go deeper.
        completion.sync(&editor, Some(cwd));
        let view = completion.view(None, None).unwrap();
        assert_eq!(view.items[0].spelling(), "src/ui/");
        assert!(completion.is_exact(view.items[0]));
        // A folder reported after the path was typed lists it then.
        let mut late = Completion::default();
        late.sync(&editor, None);
        assert!(late.view(None, None).is_none());
        late.sync(&editor, Some(cwd));
        assert_eq!(
            late.view(None, None).unwrap().items[0].spelling(),
            "src/ui/"
        );
        // Only the path after `/cd ` completes, with the cursor at its end.
        editor.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        completion.sync(&editor, Some(cwd));
        assert!(completion.view(None, None).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn context_accepts_auto_on_off() {
        assert!(matches!(classify("/context", None), Some(Command::Context)));
        assert!(matches!(
            classify("/context auto on", None),
            Some(Command::AutoCompaction(true))
        ));
        assert!(matches!(
            classify("/context auto off", None),
            Some(Command::AutoCompaction(false))
        ));
        assert!(matches!(
            classify("/context auto", None),
            Some(Command::Invalid(_))
        ));
    }

    pub(crate) fn catalog() -> Vec<CommandDescriptor> {
        [
            "help", "init", "plan", "build", "model", "provider", "connect", "resume", "new",
            "name", "clone", "tree", "unrevert", "context", "compact", "skills", "mcp", "history",
            "update", "quit",
        ]
        .into_iter()
        .enumerate()
        .map(|(order, name)| CommandDescriptor {
            name: name.into(),
            description: format!("Describe {name}"),
            slash_command: format!("/{name}"),
            slash_aliases: if name == "quit" {
                vec!["/exit".into(), ":q".into()]
            } else {
                vec![]
            },
            order: order as i64,
        })
        .collect()
    }

    pub(crate) fn skills() -> SkillCatalogSnapshot {
        serde_json::from_value(
            serde_json::from_str::<serde_json::Value>(include_str!(
                "../../../tests/fixtures/rust_tui_discovery.json"
            ))
            .unwrap()["rpc.skills"]["catalog"]
                .clone(),
        )
        .unwrap()
    }

    #[test]
    fn combined_menu_keeps_commands_before_skills_and_preserves_canonical_identity() {
        let catalog = catalog();
        let mut skills = skills();
        skills.entries[0].name = "unsafe\n/quit".into();
        let mut editor = PromptEditor::default();
        editor.insert_paste("/");
        let mut completion = Completion::default();
        completion.sync(&editor, None);
        let view = completion.view(Some(&catalog), Some(&skills)).unwrap();
        let first_skill = view
            .items
            .iter()
            .position(|item| matches!(item, CompletionItem::Skill(_)))
            .unwrap();
        assert!(
            view.items[..first_skill]
                .iter()
                .all(|item| matches!(item, CompletionItem::Command(_)))
        );
        assert!(
            !view
                .items
                .iter()
                .any(|item| item.spelling().contains("unsafe"))
        );
        assert!(view.items.iter().any(|item| item.spelling() == "/build"));
        assert!(
            view.items
                .iter()
                .any(|item| item.spelling() == "/skill:build")
        );
        editor.clear();
        editor.insert_paste("/SKILL:BU 候選  arguments");
        editor.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        for _ in 0..9 {
            editor.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        }
        completion.sync(&editor, None);
        let view = completion.view(Some(&catalog), Some(&skills)).unwrap();
        assert_eq!(view.items.len(), 1);
        let item = view.items[0];
        assert_eq!(item.spelling(), "/skill:build");
        assert!(completion.replacement(item, &editor).is_none());
        let spelling = item.spelling().into_owned();
        completion.mark_rendered(spelling);
        let item = completion
            .view(Some(&catalog), Some(&skills))
            .unwrap()
            .items[0];
        let (range, replacement) = completion.replacement(item, &editor).unwrap();
        editor.replace_range(range, &replacement);
        assert_eq!(editor.text(), "/skill:build 候選  arguments");
        assert!(classify(editor.text(), Some(&catalog)).is_none());
        completion.invalidate();
        let item = completion
            .view(Some(&catalog), Some(&skills))
            .unwrap()
            .items[0];
        assert!(completion.replacement(item, &editor).is_none());
    }

    #[test]
    fn skill_completion_requires_a_directive_at_byte_zero_and_adds_a_space() {
        let skills = skills();
        let mut completion = Completion::default();
        let mut editor = PromptEditor::default();
        for literal in ["  /skill:re", "\t/skill:re", "/skill:re\nrequest"] {
            editor.clear();
            editor.insert_paste(literal);
            completion.sync(&editor, None);
            assert!(completion.view(None, Some(&skills)).is_none(), "{literal}");
        }
        editor.clear();
        editor.insert_paste("/skill:re");
        completion.sync(&editor, None);
        let spelling = completion.view(None, Some(&skills)).unwrap().items[0]
            .spelling()
            .into_owned();
        completion.mark_rendered(spelling);
        let item = completion.view(None, Some(&skills)).unwrap().items[0];
        let (range, replacement) = completion.replacement(item, &editor).unwrap();
        editor.replace_range(range, &replacement);
        assert_eq!(editor.text(), "/skill:review ");
        assert!(classify("/skill:unknown request", None).is_none());
    }

    #[test]
    fn classification_keeps_literals_and_recognizes_commands_without_discovery() {
        for literal in [
            "hello",
            "/etc/hosts",
            "/todo remember \"this",
            "/ note",
            "/model\nexplain this",
            "/init\nexplain the initialization plan",
            "/initiate a discussion",
            "/help\r",
            "/skill:review",
        ] {
            assert!(classify(literal, Some(&catalog())).is_none(), "{literal}");
        }
        for invalid in ["/missing", "/tmp", "/quit now", "/plan unexpected"] {
            assert!(
                matches!(classify(invalid, None), Some(Command::Invalid(_))),
                "{invalid}"
            );
        }
        for quit in ["/quit", "/exit", ":q", " /QUIT "] {
            assert!(matches!(classify(quit, None), Some(Command::Quit)));
        }
        assert!(
            matches!(classify("/compact instructions", Some(&catalog())), Some(Command::Compact(Some(instructions))) if instructions == "instructions")
        );
        assert!(matches!(
            classify("/init", Some(&catalog())),
            Some(Command::Init)
        ));
        assert!(matches!(
            classify("/init extra", Some(&catalog())),
            Some(Command::Invalid(message)) if message == "Usage: /init"
        ));
        assert!(matches!(
            classify("/init", None),
            Some(Command::Invalid(message)) if message == "/init is not available from this backend."
        ));
        assert!(matches!(
            classify("/init extra", None),
            Some(Command::Invalid(message)) if message == "Usage: /init"
        ));
        assert!(
            matches!(classify("/name  release  候選", None), Some(Command::Session(SessionCommand::Name(name))) if name == "release  候選")
        );
        assert!(matches!(
            classify("/connect alpha", None),
            Some(Command::Session(SessionCommand::Invalid("Usage: /connect")))
        ));
        for name in [
            "help", "plan", "build", "model", "provider", "connect", "resume", "new", "name",
            "clone", "tree", "unrevert", "logo",
        ] {
            assert!(classify(&format!("/{name}"), None).is_some());
        }
    }

    #[test]
    fn theme_command_resolves_modes_and_preserves_legacy_names() {
        for (query, name) in [
            ("wisp", "wisp"),
            ("wisp-light", "wisp-light"),
            ("paper", "wisp-light"),
            ("paper dark", "wisp-paper-dark"),
            ("vapor light", "wisp-vapor-light"),
            ("GitHub LIGHT", "wisp-github-light"),
            ("ember-dark", "wisp-ember"),
            ("dali light", "wisp-dali-light"),
        ] {
            assert!(
                matches!(
                    classify(&format!("/theme {query}"), None),
                    Some(Command::Theme(Some(theme))) if theme.name == name
                ),
                "{query}"
            );
        }
    }

    #[test]
    fn logo_command_opens_the_picker_or_resolves_a_named_choice() {
        assert!(matches!(classify("/logo", None), Some(Command::Logo(None))));
        for name in [
            "random",
            "classic",
            "adal-braille",
            "adal-mark-braille",
            "wisp-braille",
        ] {
            assert!(
                matches!(classify(&format!("/logo {name}"), None), Some(Command::Logo(Some(choice))) if choice.name() == name),
                "{name}"
            );
        }
        assert!(matches!(
            classify("/logo unknown", None),
            Some(Command::Invalid(message))
                if message == "Unknown startup logo. Use /logo to browse available logos."
        ));
        assert!(matches!(
            classify("/logo classic extra", None),
            Some(Command::Invalid(message)) if message == "Usage: /logo [name]"
        ));
    }

    #[test]
    fn verbosity_command_reports_or_sets_level() {
        use crate::transcript_view::Verbosity;
        assert!(matches!(
            classify("/verbosity", None),
            Some(Command::Verbosity(None))
        ));
        for (input, expected) in [
            ("low", Verbosity::Low),
            ("MEDIUM", Verbosity::Medium),
            ("high", Verbosity::High),
        ] {
            assert!(
                matches!(
                    classify(&format!("/verbosity {input}"), None),
                    Some(Command::Verbosity(Some(level))) if level == expected
                ),
                "{input}"
            );
        }
        for bad in ["/verbosity verbose", "/verbosity low extra"] {
            assert!(
                matches!(
                    classify(bad, None),
                    Some(Command::Invalid(message)) if message == "Usage: /verbosity [low|medium|high]"
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn completion_preserves_unicode_arguments_and_requires_rendered_selection() {
        let catalog = catalog();
        let mut editor = PromptEditor::default();
        editor.insert_paste("  /mo 候選 arguments");
        editor.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        for _ in 0..4 {
            editor.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        }
        let mut completion = Completion::default();
        completion.sync(&editor, None);
        let view = completion.view(Some(&catalog), None).unwrap();
        assert_eq!(view.items.len(), 1);
        let model = view.items[0];
        assert!(completion.replacement(model, &editor).is_none());
        let spelling = model.spelling().into_owned();
        completion.mark_rendered(spelling);
        let model = completion.view(Some(&catalog), None).unwrap().items[0];
        let (range, text) = completion.replacement(model, &editor).unwrap();
        assert!(editor.replace_range(range, &text).changed);
        assert_eq!(editor.text(), "  /model 候選 arguments");
        completion.sync(&editor, None);
        completion.dismiss();
        assert!(completion.view(Some(&catalog), None).is_none());
        editor.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        completion.sync(&editor, None);
        assert!(completion.view(Some(&catalog), None).is_some());
    }

    #[test]
    fn help_and_completion_exclude_unsupported_handlers_and_use_rust_syntax() {
        let catalog = catalog();
        let rows = help_rows(
            Some(&catalog),
            Palette::default(),
            &crate::keybindings::Bindings::default(),
        );
        let text = rows
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("/connect\n"));
        assert!(text.contains("/init\n"));
        assert!(!text.contains("/connect ["));
        assert!(text.contains("/compact [instructions]"));
        assert!(text.contains("/context [auto on|off]"));
        assert!(text.contains("/skills"));
        assert!(text.contains("/mcp"));
        assert!(text.contains("/history"));
        assert!(text.contains("/update"));
        assert!(text.contains("/logo [name]"));
        assert!(text.contains("Preview or choose a startup logo"));
        assert!(text.contains("Aliases: /exit, :q"));
        let mut editor = PromptEditor::default();
        editor.insert_paste("/");
        let mut completion = Completion::default();
        completion.sync(&editor, None);
        assert!(
            completion
                .view(Some(&catalog), None)
                .unwrap()
                .items
                .iter()
                .any(|item| item.spelling() == "/update")
        );
        let local = completion.view(None, None).unwrap();
        assert_eq!(local.items.len(), 4);
        assert!(local.items.iter().any(|item| item.spelling() == "/theme"));
        assert!(local.items.iter().any(|item| item.spelling() == "/logo"));
        assert!(
            local
                .items
                .iter()
                .any(|item| item.spelling() == "/verbosity")
        );

        let without_init = catalog
            .iter()
            .filter(|command| command.name != "init")
            .cloned()
            .collect::<Vec<_>>();
        let rows = help_rows(
            Some(&without_init),
            Palette::default(),
            &crate::keybindings::Bindings::default(),
        );
        assert!(!rows.iter().any(|row| row.to_string() == "/init"));
        assert!(
            completion
                .view(Some(&without_init), None)
                .unwrap()
                .items
                .iter()
                .all(|item| item.spelling() != "/init")
        );
    }

    #[test]
    fn backend_logo_descriptor_takes_precedence_over_local_metadata() {
        let mut catalog = catalog();
        catalog.push(CommandDescriptor {
            name: "logo".into(),
            description: "Backend logo description".into(),
            slash_command: "/logo".into(),
            slash_aliases: vec!["/mark".into()],
            order: 2,
        });
        let logos = command_descriptors(Some(&catalog))
            .into_iter()
            .filter(|command| command.name == "logo")
            .collect::<Vec<_>>();
        assert_eq!(logos.len(), 1);
        assert_eq!(logos[0].description, "Backend logo description");
        assert!(matches!(
            classify("/mark", Some(&catalog)),
            Some(Command::Logo(None))
        ));
    }

    #[test]
    fn completion_menu_highlights_matches_aligns_descriptions_and_fills_selection_band() {
        use ratatui::{Terminal, backend::TestBackend};

        let catalog = catalog();
        let mut skills = skills();
        let mut extra = skills.entries[0].clone();
        extra.name = "refactor-long-skill".into();
        extra.description = "Refactor carefully".into();
        let expected_tag = format!("[{}]", extra.source.as_str());
        skills.entries.push(extra);
        let items = vec![
            CompletionItem::Command(catalog.iter().find(|cmd| cmd.name == "mcp").unwrap()),
            CompletionItem::Command(catalog.iter().find(|cmd| cmd.name == "model").unwrap()),
            CompletionItem::Skill(skills.entries.last().unwrap()),
        ];
        let view = CompletionView {
            items,
            selected: 1,
            query: "/m",
        };
        let mut terminal = Terminal::new(TestBackend::new(72, 4)).unwrap();
        let mut rows = Rows::default();
        let palette = Palette::default();
        terminal
            .draw(|frame| {
                rows = render_completion(frame, Rect::new(0, 0, 72, 4), &view, palette);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();

        // Row 0 (/mcp): no leading cursor glyph, "/m" bold + primary, "cp" normal foreground.
        assert_eq!(buffer[(0, 0)].symbol(), " ");
        assert_eq!(buffer[(1, 0)].symbol(), "/");
        assert_eq!(buffer[(2, 0)].symbol(), "m");
        assert!(buffer[(1, 0)].modifier.contains(Modifier::BOLD));
        assert!(buffer[(2, 0)].modifier.contains(Modifier::BOLD));
        assert_eq!(buffer[(1, 0)].fg, palette.primary);
        assert_eq!(buffer[(2, 0)].fg, palette.primary);
        assert!(!buffer[(3, 0)].modifier.contains(Modifier::BOLD));
        assert_eq!(buffer[(3, 0)].fg, palette.foreground);

        // Row 1 (/model, selected): full-width band with no › marker, "/m" bold, "odel" unbolded.
        assert_eq!(buffer[(0, 1)].symbol(), " ");
        assert!(buffer[(1, 1)].modifier.contains(Modifier::BOLD));
        assert!(buffer[(2, 1)].modifier.contains(Modifier::BOLD));
        assert!(!buffer[(3, 1)].modifier.contains(Modifier::BOLD));
        for x in 0..72 {
            assert_eq!(buffer[(x, 1)].bg, palette.selected, "x={x}");
        }

        // Descriptions align at the exact same column (1 + widest_label(19) + 2 = 22).
        let desc_col = |row_y: u16, prefix: &str| {
            let line: String = (0..72).map(|x| buffer[(x, row_y)].symbol()).collect();
            line.find(prefix)
                .unwrap_or_else(|| panic!("missing {prefix:?} in {line:?}"))
        };
        let x0 = desc_col(0, "Describe mcp") as u16;
        let x1 = desc_col(1, "Describe model") as u16;
        let x2 = desc_col(2, &expected_tag) as u16;
        assert_eq!(x0, x1);
        assert_eq!(x1, x2);
        assert_eq!(buffer[(x0, 0)].fg, palette.muted);
        assert!(!buffer[(x1, 1)].modifier.contains(Modifier::BOLD));

        // Substring query highlighting also marks matching graphemes across a skill label.
        let spans = highlighted_match_spans(
            "/skill:refactor-long-skill",
            "re",
            Style::default().fg(palette.foreground),
            Style::default()
                .fg(palette.primary)
                .add_modifier(Modifier::BOLD),
        );
        assert_eq!(spans[0].content.as_ref(), "/skill:");
        assert!(!spans[0].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(spans[1].content.as_ref(), "re");
        assert!(spans[1].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(spans[1].style.fg, Some(palette.primary));

        // Monochrome selected row reverses full width and keeps matched chars bold.
        let mono = crate::theme::resolve("glass").unwrap().palette(true);
        let mut mono_terminal = Terminal::new(TestBackend::new(72, 4)).unwrap();
        mono_terminal
            .draw(|frame| {
                render_completion(frame, Rect::new(0, 0, 72, 4), &view, mono);
            })
            .unwrap();
        let mono_buf = mono_terminal.backend().buffer();
        for x in 0..72 {
            assert!(mono_buf[(x, 1)].modifier.contains(Modifier::REVERSED));
        }
        assert!(mono_buf[(1, 1)].modifier.contains(Modifier::BOLD));
        assert!(!mono_buf[(3, 1)].modifier.contains(Modifier::BOLD));

        // Click hits resolve to the rendered row index.
        let hit = rows.hit(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 5,
            row: 2,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(hit, Some(2));
    }

    #[test]
    fn shell_command_requires_single_line_nonempty_input() {
        assert!(matches!(
            classify("!git status", None),
            Some(Command::Shell(cmd)) if cmd == "git status"
        ));
        assert!(matches!(
            classify("  ! cargo test  ", None),
            Some(Command::Shell(cmd)) if cmd == "cargo test"
        ));
        assert!(matches!(
            classify("!   ", None),
            Some(Command::Invalid(msg))
                if msg == "Usage: !<command> (for example, !git status)"
        ));
        let max_cmd = "a".repeat(MAX_SHELL_COMMAND_CHARS);
        assert!(matches!(
            classify(&format!("!{max_cmd}"), None),
            Some(Command::Shell(cmd)) if cmd == max_cmd
        ));
        let over_limit = format!("!{max_cmd}a");
        assert!(over_limit.len() > MAX_SHELL_COMMAND_CHARS);
        assert!(matches!(
            classify(&over_limit, None),
            Some(Command::Invalid(msg)) if msg.contains("32768")
        ));
        assert!(classify("!git status\nmore", None).is_none());
    }

    #[test]
    fn plugin_commands_parse_and_plugin_prompt_directives_pass_through() {
        use wisp_client::commands::PluginCommand;
        use wisp_protocol::events::{PluginCommandEntry, SkillSource};

        assert!(matches!(
            classify("/plugin", None),
            Some(Command::Plugin(PluginCommand::Open))
        ));
        assert!(matches!(
            classify("/plugin list", None),
            Some(Command::Plugin(PluginCommand::List {
                enabled_only: false
            }))
        ));
        assert!(matches!(
            classify("/plugin list --enabled-only", None),
            Some(Command::Plugin(PluginCommand::List { enabled_only: true }))
        ));
        assert!(matches!(
            classify("/plugin marketplace", None),
            Some(Command::Plugin(PluginCommand::MarketplaceList))
        ));
        assert!(matches!(
            classify(
                "/plugin marketplace add '/tmp/my repo' --name local-m --ref=v1",
                None
            ),
            Some(Command::Plugin(PluginCommand::MarketplaceAdd {
                source,
                name: Some(name),
                git_ref: Some(git_ref),
            })) if source == "/tmp/my repo" && name == "local-m" && git_ref == "v1"
        ));
        assert!(matches!(
            classify("/plugin marketplace remove local-m --force", None),
            Some(Command::Plugin(PluginCommand::MarketplaceRemove {
                name,
                force: true
            })) if name == "local-m"
        ));
        assert!(matches!(
            classify("/plugin marketplace update", None),
            Some(Command::Plugin(PluginCommand::MarketplaceUpdate {
                name: None
            }))
        ));
        assert!(matches!(
            classify("/plugin install demo@local-m", None),
            Some(Command::Plugin(PluginCommand::Install { spec })) if spec == "demo@local-m"
        ));
        assert!(matches!(
            classify("/plugin uninstall demo@local-m --purge-data", None),
            Some(Command::Plugin(PluginCommand::Uninstall {
                spec,
                purge_data: true
            })) if spec == "demo@local-m"
        ));
        assert!(matches!(
            classify("/plugin enable demo@local-m", None),
            Some(Command::Plugin(PluginCommand::SetEnabled {
                spec,
                enabled: true
            })) if spec == "demo@local-m"
        ));
        assert!(matches!(
            classify("/plugin disable demo@local-m", None),
            Some(Command::Plugin(PluginCommand::SetEnabled {
                spec,
                enabled: false
            })) if spec == "demo@local-m"
        ));
        assert!(matches!(
            classify("/plugin update", None),
            Some(Command::Plugin(PluginCommand::Update { spec: None }))
        ));
        assert!(matches!(
            classify("/plugin marketplace add \"unclosed", None),
            Some(Command::Invalid(_))
        ));
        assert!(matches!(
            classify("/plugin unknown", None),
            Some(Command::Invalid(_))
        ));

        // Plugin prompt commands pass through to Python prompt expansion.
        assert!(classify("/beautiful-rust:review check ownership", None).is_none());
        assert!(classify("/demo:lint\nfile.rs", None).is_none());

        // Plugin prompt commands complete at byte 0 with argument hints.
        let mut skills = skills();
        skills.commands.push(PluginCommandEntry {
            name: "demo:review".into(),
            description: "Review module".into(),
            argument_hint: Some("<path>".into()),
            source: SkillSource::UserPlugin,
        });
        let mut completion = Completion::default();
        let mut editor = PromptEditor::default();
        editor.insert_paste("  /demo:re");
        completion.sync(&editor, None);
        assert!(completion.view(None, Some(&skills)).is_none());

        editor.clear();
        editor.insert_paste("/demo:re");
        completion.sync(&editor, None);
        let view = completion.view(None, Some(&skills)).unwrap();
        assert_eq!(view.items.len(), 1);
        let item = view.items[0];
        assert_eq!(item.spelling(), "/demo:review");
        assert_eq!(item.description(), "[user:plugin] Review module (<path>)");
        assert!(!completion.is_exact(item));
        completion.mark_rendered("/demo:review".into());
        let item = completion.view(None, Some(&skills)).unwrap().items[0];
        let (range, replacement) = completion.replacement(item, &editor).unwrap();
        editor.replace_range(range, &replacement);
        assert_eq!(editor.text(), "/demo:review ");
        completion.sync(&editor, None);
        assert!(completion.view(None, Some(&skills)).is_none());
    }
}
