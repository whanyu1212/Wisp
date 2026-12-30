use crate::approval::{self, Choice};
use crate::detail_view::{DetailView, DetailViewRow};
use crate::dialog::{self, Dialog, Hint};
use crate::keybindings::{Action as KeyAction, Bindings};
use crate::markdown::{BlockStyle, InlineStyle, TranscriptSpanStyle};
use crate::mouse;
use crate::prompt_editor::{PromptEditor, PromptProjection};
use crate::prompt_highlighting::{self, Highlight, Kind as PromptHighlightKind};
use crate::reducer::{AgentMode, UiState, ViewStatus};
use crate::side_panel::{self, SidePanel};
use crate::startup_logo::{self, LogoChoice};
use crate::syntax::SyntaxClass;
use crate::theme::{MotionMode, Palette};
use crate::tool_cards::{ProcessDisplayState, ToolStatus};
use crate::tool_detail::{DetailAvailability, DetailRowKind, ToolDetailPresentation};
use crate::transcript::{TranscriptEntry, TranscriptEntryId, TranscriptRole};
use crate::transcript_view::{
    ActionFamily, ActionMark, BrowseTarget, CardGroups, RESULT_CONNECTOR, RESULT_INDENT, RowAnchor,
    RowGutter, RowPosition, TranscriptRow, TranscriptRowCache, TranscriptRowKind,
    TranscriptRowTone, TranscriptViewport,
};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph, Wrap};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

mod footer;

const MIN_TERMINAL_WIDTH: u16 = 30;
pub(crate) const MIN_TERMINAL_HEIGHT: u16 = 8;
const COMPOSER_TAB_WIDTH: usize = 4;
const DECISION_PREVIEW_GRAPHEMES: usize = 160;
const DECISION_PREVIEW_JSON_BYTES: usize = 1024;
pub(crate) const EMPTY_TRANSCRIPT_HINT: &str = "Type a prompt or / for commands.";
const EMPTY_TRANSCRIPT_TAGLINE: &str = "A coding agent that stays in sync";
const EMPTY_TRANSCRIPT_PANEL_WIDTH: usize = 40;
const PINNED_USER_ROWS: usize = 4;
/// What ends a pinned prompt with more rows than [`PINNED_USER_ROWS`].
const PINNED_PROMPT_CLIPPED: &str = "… more · scroll up to read";
/// Below this surface height the decision panel owns the whole surface, with no
/// transcript or footer, so its choices stay visible down to the 30x8 minimum.
const DECISION_PANEL_SHARED_MIN_HEIGHT: u16 = 11;
/// Rows a docked decision panel leaves for the transcript and footer above and below it.
const DECISION_PANEL_RESERVED_ROWS: u16 = 3;
const DECISION_DETAIL_MAX_ROWS: usize = 3;
const DECISION_PREVIEW_MAX_ROWS: usize = 8;
pub(crate) const TRUST_CHOICES: usize = 2;
const COMPOSER_PREFIX: &str = "› ";
const CONTENT_PADDING: u16 = 1;
/// The conversation height below which the background strip gives its row back to
/// the transcript and composer.
const BACKGROUND_STRIP_MIN_HEIGHT: u16 = 12;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConnectionInfo {
    pub backend_version: String,
}

pub fn decision_context_visible(area: Rect) -> bool {
    area.width >= MIN_TERMINAL_WIDTH && area.height >= MIN_TERMINAL_HEIGHT
}

fn composer_height(
    area: Rect,
    state: &UiState,
    layout: Option<&ComposerLayout>,
    panel_docked: bool,
) -> u16 {
    let padded = area.height >= 16;
    // A draft grows to half the conversation, and never past the transcript's two
    // rows and the rows around the composer.
    let ceiling = (area.height / 2)
        .min(
            area.height
                .saturating_sub(2 + rows_around_composer(area, state, panel_docked)),
        )
        .max(2);
    if editable(state) {
        u16::try_from(
            layout
                .map_or(1, |layout| {
                    layout.rows.len() + usize::from(!layout.chips.is_empty())
                })
                // Reserve top and bottom padding for shortcuts and notices.
                .saturating_add(if padded { 2 } else { 0 }),
        )
        .unwrap_or(u16::MAX)
        .clamp(2, ceiling)
    } else {
        2
    }
}

fn conversation_surface(area: Rect) -> Rect {
    area.inner(Margin {
        horizontal: if area.width >= 60 { 2 } else { 1 },
        vertical: 0,
    })
}

fn content_area(area: Rect) -> Rect {
    area.inner(Margin {
        horizontal: CONTENT_PADDING,
        vertical: 0,
    })
}

pub(crate) fn decision_pending(state: &UiState) -> bool {
    matches!(
        state.view_status,
        ViewStatus::WaitingForApproval | ViewStatus::WaitingForTrust
    )
}

/// Anchor suggestions above the composer without changing transcript geometry.
pub(crate) fn file_picker_area(
    area: Rect,
    state: &UiState,
    editor: &PromptEditor,
    layout_cache: &mut ComposerLayoutCache,
    panel_docked: bool,
) -> Option<Rect> {
    if !decision_context_visible(area) {
        return None;
    }
    // At short sizes a tall draft leaves no free strip. Cover the upper rows rather
    // than hide all choices or change the transcript's layout to make room.
    let composer = conversation_surface(area);
    let editor_width = composer_editor_width(composer.width);
    let layout = editable(state).then(|| layout_cache.layout(editor, editor_width));
    let bottom = area
        .bottom()
        .saturating_sub(
            composer_height(composer, state, layout, panel_docked)
                + rows_around_composer(composer, state, panel_docked),
        )
        .max(area.y + 4);
    let height = (bottom - area.y).min(12);
    Some(Rect::new(
        area.x,
        bottom - height,
        area.width.min(100),
        height,
    ))
}

/// Dock a popup of up to `height` rows directly above the composer, spanning the
/// conversation's width, like the `/` command suggestions.
pub(crate) fn docked_popup_area(
    area: Rect,
    state: &UiState,
    editor: &PromptEditor,
    layout_cache: &mut ComposerLayoutCache,
    height: u16,
    panel_docked: bool,
) -> Option<Rect> {
    if !decision_context_visible(area) {
        return None;
    }
    let surface = conversation_surface(area);
    let editor_width = composer_editor_width(surface.width);
    let layout = editable(state).then(|| layout_cache.layout(editor, editor_width));
    let bottom = surface
        .bottom()
        .saturating_sub(
            composer_height(surface, state, layout, panel_docked)
                + rows_around_composer(surface, state, panel_docked),
        )
        .max(surface.y + 4);
    let height = (bottom - surface.y).min(height);
    Some(Rect::new(surface.x, bottom - height, surface.width, height))
}

/// Center a bounded popup within supported terminal sizes.
pub fn overlay_area(area: Rect) -> Option<Rect> {
    if !decision_context_visible(area) {
        return None;
    }
    let width = (area.width.saturating_mul(4) / 5).clamp(MIN_TERMINAL_WIDTH, 100);
    let height = (area.height.saturating_mul(4) / 5).clamp(MIN_TERMINAL_HEIGHT, 28);
    Some(Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    ))
}

pub fn clear_overlay(frame: &mut Frame<'_>, area: Rect, palette: Palette) {
    if area.x > frame.area().x {
        for y in area.y..area.bottom() {
            let cell = &mut frame.buffer_mut()[(area.x - 1, y)];
            // A wide glyph crossing the left edge would make the terminal skip the border.
            // Its leading cell cannot remain visible without its covered trailing cell.
            if cell.symbol().width() > 1 {
                cell.reset();
                cell.set_style(palette.base());
            }
        }
    }
    frame.render_widget(Clear, area);
    frame.render_widget(Block::default().style(palette.overlay()), area);
}

pub(super) fn render_feedback(
    frame: &mut Frame<'_>,
    area: Rect,
    feedback: &crate::approval_view::Feedback,
    palette: Palette,
) -> dialog::Controls {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let width = area.width.min(80);
    let height = area.height.min(9);
    let panel = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    clear_overlay(frame, panel, palette);
    let dialog = Dialog {
        title: "Deny with feedback",
        filter: None,
        tabs: &[],
        hints: &[
            Hint {
                label: "Enter",
                description: if width >= 36 { "deny and send" } else { "deny" },
                key: KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            },
            Hint {
                label: "Esc",
                description: "back",
                key: KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            },
        ],
    }
    .render(frame, panel, palette);
    let mut body = dialog.body.inner(Margin {
        horizontal: 1,
        vertical: 0,
    });
    let (label, color) = feedback
        .warning
        .map_or(("Reason for the agent:", palette.muted), |warning| {
            (warning, palette.warning)
        });
    frame.render_widget(
        Paragraph::new(label).style(Style::default().fg(color)),
        body,
    );
    body.y += 1;
    body.height -= 1;
    let layout = composer_layout(&feedback.editor, usize::from(body.width));
    let top = layout
        .cursor_row
        .saturating_sub(usize::from(body.height - 1));
    let rows = layout
        .rows
        .iter()
        .skip(top)
        .take(usize::from(body.height))
        .map(|row| {
            styled_composer_line(
                row,
                &[],
                layout.lines[row.logical_row].selection.as_ref(),
                usize::from(body.width),
                palette,
            )
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(rows), body);
    frame.set_cursor_position((
        body.x + layout.cursor_column as u16,
        body.y + (layout.cursor_row - top) as u16,
    ));
    dialog.controls
}

#[cfg(test)]
pub fn render(
    frame: &mut Frame<'_>,
    state: &UiState,
    viewport: &mut TranscriptViewport,
    row_cache: &mut TranscriptRowCache,
    editor: &PromptEditor,
    connection: &ConnectionInfo,
    notice: Option<&str>,
) {
    render_test_background(
        frame, state, viewport, row_cache, editor, connection, notice, None,
    );
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_test_background(
    frame: &mut Frame<'_>,
    state: &UiState,
    viewport: &mut TranscriptViewport,
    row_cache: &mut TranscriptRowCache,
    editor: &PromptEditor,
    connection: &ConnectionInfo,
    notice: Option<&str>,
    panel: Option<&SidePanel>,
) {
    let mut composer_layout_cache = ComposerLayoutCache::default();
    render_interactive(
        frame,
        frame.area(),
        state,
        viewport,
        row_cache,
        &mut composer_layout_cache,
        editor,
        connection,
        notice.map(|text| FooterNotice {
            text,
            shown_for: std::time::Duration::ZERO,
        }),
        None,
        true,
        None,
        0,
        Palette::default(),
        &Bindings::default(),
        Welcome::default(),
        None,
        Motion::default(),
        StatusTimers::default(),
        None,
        panel,
    );
    if let Some(panel) = panel {
        crate::top_bar::render_tabs(frame, panel, Palette::default());
    }
}

#[allow(clippy::too_many_arguments)]
pub fn render_interactive(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &UiState,
    viewport: &mut TranscriptViewport,
    row_cache: &mut TranscriptRowCache,
    composer_layout_cache: &mut ComposerLayoutCache,
    editor: &PromptEditor,
    connection: &ConnectionInfo,
    notice: Option<FooterNotice<'_>>,
    browse_selected: Option<BrowseTarget>,
    composer_focused: bool,
    completion: Option<&crate::commands::CompletionView<'_>>,
    activity_frame: u8,
    palette: Palette,
    bindings: &Bindings,
    welcome: Welcome,
    decision_choice: Option<usize>,
    motion: Motion<'_>,
    timers: StatusTimers,
    pointer: Option<(u16, u16)>,
    side_panel: Option<&SidePanel>,
) -> mouse::Conversation {
    row_cache.painted_images.clear();
    row_cache.painted_links.clear();
    if !decision_context_visible(area) {
        // The notice takes the whole frame, including the top bar's row above `area`,
        // and names the frame size that leaves `area` its minimum.
        let whole = frame.area();
        let minimum_height = MIN_TERMINAL_HEIGHT + whole.height.saturating_sub(area.height);
        frame.render_widget(Block::default().style(palette.base()), whole);
        frame.render_widget(
            Paragraph::new(format!(
                "Wisp: terminal too small (minimum {MIN_TERMINAL_WIDTH}x{minimum_height})"
            ))
            .alignment(Alignment::Center)
            .wrap(Wrap { trim: true }),
            whole,
        );
        return mouse::Conversation::default();
    }
    frame.render_widget(Block::default().style(palette.base()), area);

    let body_area = area;
    let slide = side_panel.and_then(|panel| panel.slide_geometry(body_area.width));
    // A wide terminal docks the side panel at its right; the conversation lays out in
    // the column beside it. While sliding, the conversation stays at full width so
    // prose does not reflow on every animation frame.
    let column = if slide.is_some() {
        body_area
    } else {
        match side_panel.filter(|panel| panel.docked()) {
            Some(panel) => {
                let (column, panel_area) = panel.split(body_area);
                let border_hovered = pointer.is_some_and(|(col, row)| {
                    crate::side_panel::border_hit_area(panel_area).contains((col, row).into())
                });
                side_panel::render_panel(
                    frame,
                    panel_area,
                    state,
                    panel,
                    bindings,
                    palette,
                    false,
                    border_hovered,
                );
                column
            }
            None => body_area,
        }
    };
    let panel_docked = column.width < body_area.width;
    let docked_panel = side_panel.filter(|_| panel_docked);
    let area = conversation_surface(column);

    let finish_slide = |frame: &mut Frame<'_>, conversation: &mut mouse::Conversation| {
        if let (Some(panel), Some((direction, full_width, visible_width))) = (side_panel, slide) {
            side_panel::render_sliding_panel(
                frame,
                body_area,
                full_width,
                visible_width,
                direction,
                state,
                panel,
                bindings,
                palette,
            );
            let visible_width = visible_width.min(body_area.width);
            if visible_width > 0 && body_area.height > 0 {
                let covered = Rect {
                    x: body_area.right().saturating_sub(visible_width),
                    y: body_area.y,
                    width: visible_width,
                    height: body_area.height,
                };
                mask_covered_conversation(conversation, covered);
            }
        }
    };

    // A pending approval or trust decision docks above the footer in place of the
    // composer (the draft is kept). Approval choices are clickable once painted.
    if decision_pending(state) {
        if area.height < DECISION_PANEL_SHARED_MIN_HEIGHT {
            let (decision_choices, inspect_request) = render_decision_panel(
                frame,
                area,
                state,
                notice.map(|notice| notice.text),
                decision_choice,
                motion.decision_pulse().then_some(activity_frame),
                palette,
            );
            let mut conversation = mouse::Conversation {
                decision_choices,
                inspect_request,
                ..mouse::Conversation::default()
            };
            finish_slide(frame, &mut conversation);
            return conversation;
        }
        let panel_height = decision_panel_height(state, area);
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(2),
                Constraint::Length(panel_height),
                Constraint::Length(1),
            ])
            .split(area);
        let (jump_painted, _, _) = render_transcript(
            frame,
            chunks[0],
            None,
            state,
            viewport,
            row_cache,
            browse_selected,
            connection,
            activity_frame,
            palette,
            bindings,
            welcome,
            motion,
        );
        let (decision_choices, inspect_request) = render_decision_panel(
            frame,
            chunks[1],
            state,
            notice.map(|notice| notice.text),
            decision_choice,
            motion.decision_pulse().then_some(activity_frame),
            palette,
        );
        let mut conversation = mouse::Conversation {
            decision_choices,
            inspect_request,
            ..mouse::Conversation::default()
        };
        conversation.notice_scrolls = footer::render(
            frame,
            content_area(chunks[2]),
            None,
            notice,
            state,
            viewport,
            palette,
            bindings,
            jump_painted.is_some(),
            FooterFocus::Decision {
                prefix_visible: conversation.prefix_visible(),
            },
            docked_panel,
            row_cache.fold().verbosity(),
        );
        finish_slide(frame, &mut conversation);
        // The jump label is drawn but not clickable: only painted approval choices respond.
        return conversation;
    }

    let editor_width = composer_editor_width(area.width);
    let editor_is_empty = editor.text().is_empty();
    let composer_layout =
        editable(state).then(|| composer_layout_cache.layout(editor, editor_width));
    let composer_height = composer_height(area, state, composer_layout, panel_docked);
    let status_height = status_line_height(state);
    let strip_height = background_strip_height(area, state, panel_docked);
    let completion_height =
        completion.map_or(0, |view| {
            (view.items.len().min(5) as u16).min(area.height.saturating_sub(
                composer_height + rows_around_composer(area, state, panel_docked) + 2,
            ))
        });
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(if completion_height > 0 { 0 } else { 2 }),
            Constraint::Length(completion_height),
            Constraint::Length(status_height),
            Constraint::Length(composer_height),
            Constraint::Length(strip_height),
            Constraint::Length(1),
        ])
        .split(area);

    let verbosity = row_cache.fold().verbosity();
    let mut status_area = chunks[2];
    let (jump_to_latest, fold_rows, welcome_rows) = render_transcript(
        frame,
        chunks[0],
        (completion_height == 0 && status_height > 0).then_some(&mut status_area),
        state,
        viewport,
        row_cache,
        browse_selected,
        connection,
        activity_frame,
        palette,
        bindings,
        welcome,
        motion,
    );
    let completion_rows = completion
        .filter(|_| completion_height > 0)
        .map(|view| crate::commands::render_completion(frame, chunks[1], view, palette))
        .unwrap_or_default();
    let stop_button = if status_height > 0 {
        render_status_line(
            frame,
            content_area(status_area),
            state,
            activity_frame,
            motion.mode,
            timers,
            panel_docked,
            pointer,
            palette,
        )
    } else {
        None
    };
    let padded = area.height >= 16;
    let editor = render_composer(
        frame,
        chunks[3],
        state,
        composer_layout,
        composer_focused,
        padded,
        palette,
        bindings,
    );
    // Browsing and the welcome menu take Down first, so only an empty composer
    // without them offers it.
    let down_focuses_strip =
        editor_is_empty && browse_selected.is_none() && welcome_rows.is_empty();
    let background_strip = (strip_height > 0).then(|| {
        render_background_strip(
            frame,
            content_area(chunks[4]),
            state,
            down_focuses_strip,
            palette,
            bindings,
        )
    });
    let mut footer_area = content_area(chunks[5]);
    if !panel_docked && let Some(panel) = side_panel {
        let tabs = crate::top_bar::tabs_area(frame.area(), panel);
        if tabs.intersects(footer_area) {
            footer_area.width = tabs.x.saturating_sub(footer_area.x + 2);
        }
    }
    let notice_scrolls = footer::render(
        frame,
        footer_area,
        composer_padded(state, padded, chunks[3]).then_some(chunks[3]),
        notice,
        state,
        viewport,
        palette,
        bindings,
        jump_to_latest.is_some(),
        FooterFocus::Composer {
            menu: !welcome_rows.is_empty(),
        },
        docked_panel,
        verbosity,
    );
    let mut conversation = mouse::Conversation {
        transcript: if state.history_preview().is_some() {
            Rect::default()
        } else {
            Rect {
                width: column.right().saturating_sub(chunks[0].x),
                ..chunks[0]
            }
        },
        // The jump label sits on the transcript's last row, which holds no transcript text.
        selectable: if state.history_preview().is_some() {
            Rect::default()
        } else {
            Rect {
                height: chunks[0]
                    .height
                    .min(status_area.y.saturating_sub(chunks[0].y))
                    .saturating_sub(u16::from(jump_to_latest.is_some())),
                ..content_area(chunks[0])
            }
        },
        jump_to_latest,
        background_strip,
        stop_button,
        editor,
        completion: completion_rows,
        completion_visible: completion_height > 0,
        fold_rows,
        welcome_rows,
        decision_choices: Vec::new(),
        inspect_request: None,
        notice_scrolls,
    };
    finish_slide(frame, &mut conversation);
    conversation
}

fn clip_left_of(rect: Rect, covered: Rect) -> Rect {
    if rect.intersects(covered) {
        Rect {
            width: covered.x.saturating_sub(rect.x).min(rect.width),
            ..rect
        }
    } else {
        rect
    }
}

fn mask_covered_conversation(conversation: &mut mouse::Conversation, covered: Rect) {
    conversation.transcript = clip_left_of(conversation.transcript, covered);
    conversation.selectable = clip_left_of(conversation.selectable, covered);
    if conversation
        .jump_to_latest
        .is_some_and(|rect| rect.intersects(covered))
    {
        conversation.jump_to_latest = None;
    }
    if conversation
        .background_strip
        .is_some_and(|rect| rect.intersects(covered))
    {
        conversation.background_strip = None;
    }
    if conversation
        .stop_button
        .is_some_and(|rect| rect.intersects(covered))
    {
        conversation.stop_button = None;
    }
    if let Some(editor) = &mut conversation.editor {
        editor.area = clip_left_of(editor.area, covered);
        if editor.area.is_empty() {
            conversation.editor = None;
        }
    }
    conversation
        .decision_choices
        .retain(|choice| !choice.area.intersects(covered));
    conversation.inspect_request = conversation
        .inspect_request
        .filter(|area| !area.intersects(covered));
}

fn header_identity(state: &UiState) -> Option<String> {
    let provider = state.provider.as_deref()?;
    let mut identity = provider.to_string();
    if let Some(model) = state
        .model_catalog
        .as_ref()
        .and_then(|catalog| catalog.selection.effective_model.as_deref())
        .or(state.model.as_deref())
    {
        identity.push('/');
        identity.push_str(model);
    }
    if let Some(effort) = shown_effort(state) {
        identity.push_str(" · ");
        identity.push_str(effort.level);
    }
    if state.model_selection_stale {
        identity.push_str(" (last confirmed; selection unavailable)");
    }
    Some(identity)
}

/// The effort level the next request runs at, as the identity shows it.
struct ShownEffort<'a> {
    level: &'a str,
    /// True when no level is chosen, so the provider applies its default.
    is_default: bool,
}

/// The chosen effort, or with none chosen, the current model's documented default
/// from the model catalog. A model with effort levels but no documented default
/// shows `default`; a model without effort levels shows none.
fn shown_effort(state: &UiState) -> Option<ShownEffort<'_>> {
    if let Some(level) = state.effort.as_deref() {
        return Some(ShownEffort {
            level,
            is_default: false,
        });
    }
    if state.model_selection_stale {
        return None;
    }
    let selection = &state.model_catalog.as_ref()?.selection;
    let catalog_model = selection.catalog_model.as_deref()?;
    let model = state
        .model_catalog
        .as_ref()?
        .providers
        .iter()
        .find(|provider| provider.name == selection.provider)?
        .models
        .iter()
        .find(|model| model.id == catalog_model)?;
    if model.effort_levels.is_empty() {
        return None;
    }
    let level = model.default_effort.as_deref().unwrap_or("default");
    Some(ShownEffort {
        level,
        is_default: true,
    })
}

/// Folders longer than this show only their last component.
const WORKSPACE_MAX_COLUMNS: usize = 32;

/// Branch names longer than this end in `…`.
const BRANCH_MAX_COLUMNS: usize = 32;

/// Shorten `text` to `columns` display columns, ending in `…` when cut.
pub(crate) fn clip_columns(text: &str, columns: usize) -> String {
    if text.width() <= columns {
        return text.to_owned();
    }
    let mut clipped = String::new();
    for character in text.chars() {
        if clipped.width() + character.to_string().width() + 1 > columns {
            break;
        }
        clipped.push(character);
    }
    clipped.push('…');
    clipped
}

fn display_workspace(cwd: &str) -> String {
    let home = std::env::var("HOME").ok().filter(|home| !home.is_empty());
    workspace_label(cwd, home.as_deref())
}

/// Show a workspace folder compactly: `~` for the home folder, and only the last
/// component of a long path.
fn workspace_label(cwd: &str, home: Option<&str>) -> String {
    let shown = match home {
        Some(home) if cwd == home => "~".to_owned(),
        Some(home) => cwd
            .strip_prefix(home)
            .filter(|rest| rest.starts_with('/'))
            .map_or_else(|| cwd.to_owned(), |rest| format!("~{rest}")),
        None => cwd.to_owned(),
    };
    if shown.width() <= WORKSPACE_MAX_COLUMNS {
        return shown;
    }
    let last = shown
        .rsplit('/')
        .find(|part| !part.is_empty())
        .unwrap_or(&shown);
    format!("…/{last}")
}

/// Whether a run is going, so the status line above the composer replaces the
/// footer's status and the transcript's working row.
pub(crate) fn run_in_status_line(state: &UiState) -> bool {
    !state.configuration_active()
        && (state.view_status == ViewStatus::Running
            || state.interaction_status == crate::reducer::InteractionStatus::Compacting)
}

/// Where commands run, for the footer's left side. Folder and branch names come from
/// the file system and the repository, so they are cleaned of terminal controls.
pub(crate) fn footer_workspace_parts(state: &UiState) -> Vec<String> {
    let mut parts = Vec::new();
    if let Some(cwd) = state.workspace_cwd.as_deref() {
        parts.push(display_workspace(&sanitize_for_terminal(cwd)));
    }
    if let Some(branch) = state.git_branch.as_deref() {
        parts.push(clip_columns(
            &sanitize_for_terminal(branch),
            BRANCH_MAX_COLUMNS,
        ));
    }
    parts
}

fn pinned_user_rows(
    state: &UiState,
    viewport: &TranscriptViewport,
    row_cache: &mut TranscriptRowCache,
    width: usize,
) -> Option<(TranscriptEntryId, Vec<TranscriptRow>)> {
    let user = state
        .transcript
        .entries()
        .iter()
        .rev()
        .find(|entry| entry.role == TranscriptRole::User)?;
    // The live view pins the prompt above its reply. Keep it pinned while reading back through
    // that reply, or the first wheel tick up would drop it; once the top reaches the prompt's
    // own content, the contiguous view shows it in place. While newer history is evicted, the
    // last loaded prompt is not the latest one, so nothing pins.
    let user_index = state.transcript.entry_index(user.id)?;
    let reading_reply = !state.history.tail_evicted
        && viewport.scrolled_top().is_some_and(|top| {
            (top.entry_id == user.id
                && matches!(top.position, RowPosition::Spacer | RowPosition::UserLeadOut))
                || state
                    .transcript
                    .entry_index(top.entry_id)
                    .is_some_and(|index| index > user_index)
        });
    if !viewport.follows_tail() && !reading_reply {
        return None;
    }
    let mut rows = Vec::new();
    let mut anchor = RowAnchor {
        entry_id: user.id,
        position: RowPosition::Header,
    };
    let mut text_rows = 0_usize;
    let mut clipped = false;
    loop {
        let cached = row_cache.row_at(&state.transcript, anchor, width)?;
        if cached.row.kind == TranscriptRowKind::Spacer || cached.row.anchor.entry_id != user.id {
            break;
        }
        if cached.row.kind == TranscriptRowKind::Image {
            rows.push(cached.row);
        } else {
            if text_rows == PINNED_USER_ROWS {
                clipped = true;
                break;
            }
            text_rows += 1;
            rows.push(cached.row);
        }
        let Some(next) = cached.next.filter(|next| next.entry_id == user.id) else {
            break;
        };
        anchor = next;
    }
    if clipped {
        mark_pinned_prompt_clipped(&mut rows);
    }
    (!rows.is_empty()).then_some((user.id, rows))
}

/// End a pinned prompt that does not fit with a muted note instead of its paragraph gap,
/// so a prompt cut short does not read as the whole prompt.
fn mark_pinned_prompt_clipped(rows: &mut Vec<TranscriptRow>) {
    while rows
        .last()
        .is_some_and(|row| row.kind == TranscriptRowKind::Content && row.spans.is_empty())
    {
        rows.pop();
    }
    let Some(mut note) = rows
        .last()
        .filter(|row| row.kind == TranscriptRowKind::Content)
        .cloned()
    else {
        return;
    };
    note.spans.truncate(1);
    note.spans[0].text = PINNED_PROMPT_CLIPPED.into();
    note.tone = TranscriptRowTone::Muted;
    rows.push(note);
}

/// Never trade the last content line for a heading above an empty code
/// fence line or a run summary.
fn has_response_body(state: &UiState, rows: &[TranscriptRow]) -> bool {
    rows.iter().any(|row| {
        !matches!(
            row.kind,
            TranscriptRowKind::Header
                | TranscriptRowKind::RunSummary
                | TranscriptRowKind::DirectoryChange
        ) && row.spans.iter().any(|span| !span.text.trim().is_empty())
            && !state
                .transcript
                .entry(row.anchor.entry_id)
                .and_then(TranscriptEntry::tool_card)
                .is_some_and(|card| card.user_shell)
    })
}

/// A tail-pinned reading surface, separate from transcript anchors and hit targets.
fn render_history_preview(frame: &mut Frame<'_>, area: Rect, preview: &[String], palette: Palette) {
    if area.is_empty() {
        return;
    }
    let rows = complete_detail_rows(&preview.join("\n"), usize::from(area.width));
    let start = rows
        .len()
        .saturating_sub(usize::from(area.height.saturating_sub(1)));
    let lines = std::iter::once(Line::styled(
        "Latest history · loading…",
        Style::default().fg(palette.muted),
    ))
    .chain(rows.into_iter().skip(start).map(Line::from))
    .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines), area);
}

/// Keyboard navigation and painting must agree on which rows fit under a pinned prompt.
pub(crate) fn visible_transcript_rows(
    state: &UiState,
    viewport: &mut TranscriptViewport,
    row_cache: &mut TranscriptRowCache,
) -> Vec<TranscriptRow> {
    let (content_width, visible_lines) = viewport.geometry();
    let pinned = pinned_user_rows(state, viewport, row_cache, content_width);
    // Start each paint with the full height, then reserve the prompt's actual
    // footprint for navigation once its padding and optional images are known.
    viewport.set_group_height(None);
    let mut rows = viewport.visible_rows(&state.transcript, row_cache);
    let Some((user_id, mut user_rows)) = pinned else {
        return rows;
    };
    let user_index = state.transcript.entry_index(user_id).unwrap_or(usize::MAX);
    rows.retain(|row| {
        state
            .transcript
            .entry_index(row.anchor.entry_id)
            .is_some_and(|index| index > user_index)
    });
    let verbosity = row_cache.fold().verbosity();
    let first_reply =
        crate::transcript_view::shown_after_for(&state.transcript, user_id, verbosity);
    let has_reply = first_reply.is_some();
    let prompt_gap = first_reply.map_or_else(
        || active_prompt_index(state).is_some(),
        |next| crate::transcript_view::needs_prompt_gap(next, verbosity),
    );
    let base_reply_reserve = if has_reply {
        visible_lines.saturating_sub(1).min(2)
    } else {
        0
    };
    let has_images = user_rows
        .iter()
        .any(|row| row.kind == TranscriptRowKind::Image);
    let reply_overflows = rows
        .len()
        .saturating_add(user_rows.len())
        .saturating_add(usize::from(has_reply) + usize::from(prompt_gap))
        > visible_lines;
    let reply_reserve = if has_reply && has_images && reply_overflows {
        base_reply_reserve.max(visible_lines / 2)
    } else {
        base_reply_reserve
    };
    let prompt_budget = visible_lines.saturating_sub(reply_reserve);
    // Prefer the submitted text to top padding when a live prompt has one row.
    if prompt_budget == 1 && user_rows.len() > 1 && active_prompt_index(state).is_some() {
        user_rows.remove(0);
    }
    user_rows.truncate(prompt_budget);
    if visible_lines > user_rows.len() + base_reply_reserve {
        let mut spacer = user_rows.last().expect("nonempty user projection").clone();
        spacer.kind = TranscriptRowKind::Spacer;
        spacer.anchor.position = RowPosition::Spacer;
        spacer.spans.clear();
        spacer.image = None;
        user_rows.push(spacer.clone());
        // While waiting for the first event there is no response row to pin yet.
        if !has_reply && prompt_gap && visible_lines > user_rows.len() {
            spacer.role = TranscriptRole::Assistant;
            spacer.anchor.position = RowPosition::UserLeadOut;
            user_rows.push(spacer);
        }
    }
    let tail_budget = visible_lines.saturating_sub(user_rows.len());
    // Once the disclosure scrolls above the pin, keep using the same row
    // budget through the answer. Otherwise a single step skips its first lines.
    let reading_activity = row_cache.has_completed_turn(&state.transcript, user_id);
    let grouped = reading_activity
        || rows.iter().any(|row| {
            row.kind == TranscriptRowKind::CardGroup || row.group_gutter != RowGutter::None
        });
    let anchored = !viewport.follows_tail() && (grouped || rows.first().is_some_and(|row| {
        let within_output = matches!(row.anchor.position, RowPosition::Card(position)
            if matches!(position.section, crate::transcript_view::CardSection::Omission | crate::transcript_view::CardSection::Detail));
        matches!(BrowseTarget::for_row(row), BrowseTarget::Output(_))
            || (within_output && row_cache.fold().is_output_expanded(row.anchor.entry_id))
    }));
    let visible_range = |budget| {
        if anchored {
            // Preserve the group or output anchor while the reader scrolls.
            0..rows.len().min(budget)
        } else {
            rows.len().saturating_sub(budget)..rows.len()
        }
    };
    // Pin the opening slot even when prose has turned into progress and the
    // visible tail consists entirely of cards. Keep the final line of an answer.
    let mut visible = visible_range(tail_budget);
    if tail_budget >= 2
        && let Some(first) = first_reply
        && !first.tool_card().is_some_and(|card| card.user_shell)
        && !rows[visible.clone()].first().is_some_and(speaker_slot)
        && has_response_body(state, &rows[visible_range(tail_budget - 1)])
    {
        let anchor =
            crate::transcript_view::reply_label_anchor(first, verbosity).unwrap_or(RowAnchor {
                entry_id: user_id,
                position: RowPosition::UserLeadOut,
            });
        visible = visible_range(tail_budget - 1);
        user_rows.push(TranscriptRow::speaker(anchor, TranscriptRole::Assistant));
    }
    viewport.set_group_height(grouped.then_some(visible_lines.saturating_sub(user_rows.len())));
    user_rows.extend(rows.drain(visible));
    user_rows
}

#[allow(clippy::too_many_arguments)]
fn render_transcript(
    frame: &mut Frame<'_>,
    area: Rect,
    status: Option<&mut Rect>,
    state: &UiState,
    viewport: &mut TranscriptViewport,
    row_cache: &mut TranscriptRowCache,
    browse_selected: Option<BrowseTarget>,
    connection: &ConnectionInfo,
    activity_frame: u8,
    palette: Palette,
    bindings: &Bindings,
    welcome: Welcome,
    motion: Motion<'_>,
) -> (Option<Rect>, Vec<mouse::FoldRow>, Vec<mouse::WelcomeRow>) {
    if let Some(preview) = state.history_preview() {
        render_history_preview(frame, content_area(area), preview, palette);
        return (None, Vec::new(), Vec::new());
    }
    row_cache.painted_images.retain(|img| {
        !matches!(
            img.placement,
            crate::terminal_images::PlacementKey::Transcript { .. }
        )
    });
    let padding = u16::from(
        !state.transcript.entries().is_empty()
            && area.height >= if decision_pending(state) { 10 } else { 8 },
    );
    let outer = area;
    let conversation = area.inner(Margin {
        horizontal: 0,
        vertical: padding,
    });
    let status_width = usize::from(content_area(conversation).width);
    // Why the last prompt failed; a run in progress shows in the status line.
    let status_lines = failure_lines(state, status_width, palette);
    let activity_height = if status_lines.is_empty() {
        0
    } else {
        let gap = u16::from(conversation.height >= 8);
        let lines = u16::try_from(status_lines.len()).unwrap_or(u16::MAX);
        conversation.height.saturating_sub(1).min(lines + gap)
    };
    let rows_area = Rect {
        height: conversation.height.saturating_sub(activity_height),
        ..conversation
    };
    let content = content_area(rows_area);
    let content_width = usize::from(content.width).max(1);
    let visible_lines = usize::from(rows_area.height).max(1);
    let active = active_prompt_index(state);
    let turn = active.map_or(&[][..], |start| &state.transcript.entries()[start..]);
    if row_cache.fold_mut().sync_active_edit(turn) {
        viewport.reanchor(&state.transcript, row_cache);
    }
    // Size first: a resize can normalize the scrolled top that decides whether the prompt pins.
    viewport.set_geometry(&state.transcript, row_cache, content_width, visible_lines);
    let mut links = Vec::new();
    let mut painted_images = Vec::new();
    let verbosity = row_cache.fold().verbosity();
    let mut rows = visible_transcript_rows(state, viewport, row_cache);
    place_speaker_headings(&mut rows, state, verbosity);
    let painted_rows = rows.len();
    let selected_rows = selected_browse_rows(state, &rows, browse_selected);
    let mut fold_rows = Vec::new();
    let mut welcome_rows = Vec::new();
    if rows.is_empty() && status_lines.is_empty() {
        let panel = welcome_panel(
            state,
            connection,
            palette,
            bindings,
            visible_lines,
            content_width,
            welcome,
            motion.logo,
        );
        // Only rows painted whole, while the menu takes keys, answer a click.
        welcome_rows = panel
            .menu
            .iter()
            .filter(|_| welcome.selected.is_some())
            .filter(|(line, _)| *line < usize::from(content.height))
            .filter_map(|(line, index)| {
                Some(mouse::WelcomeRow {
                    y: content.y + u16::try_from(*line).ok()?,
                    index: *index,
                })
            })
            .collect();
        frame.render_widget(Paragraph::new(Text::from(panel.lines)), content);
    } else {
        for (offset, row) in rows.iter().enumerate() {
            let area = Rect::new(
                conversation.x,
                conversation.y + offset as u16,
                conversation.width,
                1,
            );
            if (matches!(
                row.kind,
                TranscriptRowKind::CardAction
                    | TranscriptRowKind::CardGroup
                    | TranscriptRowKind::Thought
            ) || (row.kind == TranscriptRowKind::CardOmission && row.fold_arrow.is_some()))
                && !matches!(row.anchor.position, RowPosition::ThoughtContent(_))
            {
                fold_rows.push(mouse::FoldRow {
                    y: area.y,
                    target: BrowseTarget::for_row(row),
                    opens_review: false,
                    opens_turn_diff: None,
                });
            } else if is_diff_more_row(state, row) {
                fold_rows.push(mouse::FoldRow {
                    y: area.y,
                    target: BrowseTarget::Entry(row.anchor.entry_id),
                    opens_review: true,
                    opens_turn_diff: None,
                });
            } else if row.kind == TranscriptRowKind::RunSummary
                && state
                    .transcript
                    .entry(row.anchor.entry_id)
                    .and_then(|entry| entry.run_summary_changes())
                    .is_some()
                && let Some(turn) = state.transcript.turn_number_of_entry(row.anchor.entry_id)
            {
                fold_rows.push(mouse::FoldRow {
                    y: area.y,
                    target: BrowseTarget::RunSummary(row.anchor.entry_id),
                    opens_review: false,
                    opens_turn_diff: Some(turn),
                });
            }
            let user_surface =
                row.role == TranscriptRole::User && row.anchor.position != RowPosition::UserLeadIn;
            let pulse = (state.view_status == ViewStatus::Running
                && row_tool_in_progress(state, row))
            .then_some(if motion.mode == MotionMode::Still {
                0
            } else {
                activity_frame
            });
            let live_elapsed = pulse
                .filter(|_| row.live_timer)
                .and_then(|_| state.transcript.entry(row.anchor.entry_id))
                .and_then(TranscriptEntry::running_elapsed);
            let glow = finished_age(state, row, motion, activity_frame, row_cache.fold())
                .and_then(|age| palette.finish_glow(motion.mode, age));
            render_transcript_row(
                frame,
                area,
                row.clone(),
                selected_rows.contains(row),
                user_surface,
                palette,
                pulse,
                live_elapsed,
                turn_rail(state, row, active, palette),
                glow,
                &mut links,
                &mut painted_images,
            );
        }
    }
    // End the active turn at its last row, leaving spare space below the status.
    // Keep the reserved composer-side slot for scrollback and overlays.
    if let Some(status) = status
        && active.is_some()
        && viewport.follows_tail()
        && !status.is_empty()
        && !rows.is_empty()
    {
        let style = Style::default().fg(palette.running_rail());
        let buffer = frame.buffer_mut();
        let end = conversation.y.saturating_add(painted_rows as u16);
        // A full viewport keeps its single padding row as the reply scrolls.
        if end == conversation.bottom() && end < status.y {
            buffer[(rail_column(*status), end)]
                .set_symbol("│")
                .set_style(style);
        } else {
            status.y = status.y.min(end);
        }
        buffer[(rail_column(*status), status.y)]
            .set_symbol("╰")
            .set_style(style);
    }
    if activity_height > 0 {
        let first = (conversation.y + painted_rows as u16 + u16::from(painted_rows > 0))
            .min(conversation.bottom().saturating_sub(1));
        for (offset, line) in (0_u16..).zip(status_lines) {
            let y = first + offset;
            if y >= conversation.bottom() {
                break;
            }
            frame.render_widget(
                Paragraph::new(line),
                Rect::new(content.x, y, content.width, 1),
            );
        }
    }
    // Scrolled back, the blank row above the composer offers the jump to the latest output.
    let jump_to_latest = (padding > 0 && !viewport.follows_tail())
        .then(|| {
            let row = Rect {
                y: outer.bottom().saturating_sub(1),
                height: 1,
                ..outer
            };
            render_jump_to_latest(frame, content_area(row), viewport, palette, bindings)
        })
        .flatten();
    row_cache.painted_links = links;
    row_cache.painted_images.extend(painted_images);
    (jump_to_latest, fold_rows, welcome_rows)
}

/// Draw the centered jump-to-latest label in `row`, naming its key when it fits.
///
/// Returns:
///     Option<Rect>: The painted label, which the caller makes clickable; `None` when even the
///     short form does not fit.
fn render_jump_to_latest(
    frame: &mut Frame<'_>,
    row: Rect,
    viewport: &TranscriptViewport,
    palette: Palette,
    bindings: &Bindings,
) -> Option<Rect> {
    let what = if viewport.has_unseen_output() {
        "↓ new output"
    } else {
        "↓ latest"
    };
    let key = primary_label(bindings, KeyAction::Tail);
    let label = [
        (key != "Unbound").then(|| format!(" {what} · {key} ")),
        Some(format!(" {what} ")),
    ]
    .into_iter()
    .flatten()
    .find(|label| label.width() <= usize::from(row.width))?;
    let width = label.width() as u16;
    let area = Rect {
        x: row.x + (row.width - width) / 2,
        width,
        ..row
    };
    frame.render_widget(
        Paragraph::new(label).style(Style::default().fg(palette.primary).bg(palette.panel)),
        area,
    );
    Some(area)
}

fn tool_in_progress(entry: &TranscriptEntry) -> bool {
    entry
        .tool_card()
        .is_some_and(|card| matches!(card.status, ToolStatus::Requested | ToolStatus::Running))
        || entry.process_card().is_some_and(|card| {
            matches!(
                card.display_state,
                ProcessDisplayState::Running
                    | ProcessDisplayState::Polling
                    | ProcessDisplayState::Cancelling
            )
        })
}

fn row_tool_in_progress(state: &UiState, row: &TranscriptRow) -> bool {
    match row.kind {
        TranscriptRowKind::CardAction => state
            .transcript
            .entry(row.anchor.entry_id)
            .is_some_and(tool_in_progress),
        // A live sibling must never animate over a failed or approval marker.
        TranscriptRowKind::CardGroup => {
            matches!(row.tone, TranscriptRowTone::Action(_, ActionMark::Running))
        }
        _ => false,
    }
}

/// One row above the composer while a run is going, so it never takes a row at idle.
fn status_line_height(state: &UiState) -> u16 {
    u16::from(run_in_status_line(state))
}

/// One row under the composer while background processes run, on a conversation
/// tall enough to spare it. A docked side panel lists the same processes, so the
/// strip leaves its row to the transcript then.
fn background_strip_height(area: Rect, state: &UiState, panel_docked: bool) -> u16 {
    u16::from(
        !panel_docked
            && !state.background_processes.running().is_empty()
            && area.height >= BACKGROUND_STRIP_MIN_HEIGHT,
    )
}

/// The rows stacked against the composer: the status line above it, and the
/// background strip and the footer below it. Popups docked above the composer and
/// the composer's own ceiling both leave room for them.
fn rows_around_composer(area: Rect, state: &UiState, panel_docked: bool) -> u16 {
    status_line_height(state) + background_strip_height(area, state, panel_docked) + 1
}

/// The strip under the composer: how many background processes run and their
/// commands, clipped to fit, with the key that focuses them in the side panel on the
/// right. Returns the strip's area, which a click also focuses.
fn render_background_strip(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &UiState,
    down_focuses_strip: bool,
    palette: Palette,
    bindings: &Bindings,
) -> Rect {
    let muted = Style::default().fg(palette.muted);
    let running = state.background_processes.running();
    // Where Down does not focus the strip, only a bound key does, so the hint names
    // it or says nothing.
    let key = if down_focuses_strip {
        Some("↓".to_owned())
    } else {
        Some(primary_label(bindings, KeyAction::FocusBackground)).filter(|key| key != "Unbound")
    };
    let hint = key.map(|key| format!("{key} open")).unwrap_or_default();
    let width = usize::from(area.width);
    let count = format!("{} background", running.len());
    // Two columns for the dot, three for the separator, and one keeping the hint apart.
    let room = width.saturating_sub(count.width() + hint.width() + 6);
    let commands = running
        .iter()
        .map(|process| crate::reducer::background_processes::command_line(&process.command))
        .collect::<Vec<_>>()
        .join(", ");
    let mut left = vec![
        Span::styled("● ", Style::default().fg(palette.secondary)),
        Span::styled(count, muted),
    ];
    if room > 0 {
        left.push(Span::styled(" · ", muted));
        left.push(Span::raw(clip_columns(&commands, room)));
    }
    let line = crate::side_panel::spread(left, vec![Span::styled(hint, muted)], width);
    frame.render_widget(Paragraph::new(line), area);
    area
}

/// Run-total and active-phase timers shown in the live status row.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct StatusTimers {
    pub run: Option<std::time::Duration>,
    /// Elapsed for the displayed tool, or the non-tool phase when no tool is active.
    pub activity: Option<std::time::Duration>,
}

/// Format streamed output tokens compactly for the live status row (`⇣420`, `⇣9.45k`,
/// `⇣12.3k`, `⇣1.23m`).
pub(crate) fn format_streamed_tokens(tokens: u64) -> String {
    if tokens < 1_000 {
        return format!("⇣{tokens}");
    }
    let hundredths_k = tokens.saturating_add(5) / 10;
    if hundredths_k < 1_000 {
        return format!("⇣{}.{:02}k", hundredths_k / 100, hundredths_k % 100);
    }
    let tenths_k = tokens.saturating_add(50) / 100;
    if tenths_k < 10_000 {
        return format!("⇣{}.{}k", tenths_k / 10, tenths_k % 10);
    }
    let hundredths_m = tokens.saturating_add(5_000) / 10_000;
    format!("⇣{}.{:02}m", hundredths_m / 100, hundredths_m % 100)
}

fn right_rendered_width(telemetry: &[(u8, Span<'_>)], include_stop: bool) -> usize {
    let telemetry_width = if telemetry.is_empty() {
        0
    } else {
        telemetry
            .iter()
            .map(|(_, span)| span.width())
            .sum::<usize>()
            + 3 * (telemetry.len() - 1)
    };
    if !include_stop {
        return telemetry_width;
    }
    let gap = usize::from(telemetry_width > 0) * 2;
    telemetry_width + gap + "[stop]".width()
}

/// The live status row above the composer: spinner, activity (`Responding…`,
/// `Thinking…`, or the running tool), and activity elapsed on the left; run total
/// time, streamed tokens, queued count, compact context figure, and clickable `[stop]`
/// on the right. Returns the painted `[stop]` rectangle when shown.
#[allow(clippy::too_many_arguments)]
fn render_status_line(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &UiState,
    activity_frame: u8,
    motion: MotionMode,
    timers: StatusTimers,
    panel_docked: bool,
    pointer: Option<(u16, u16)>,
    palette: Palette,
) -> Option<Rect> {
    if area.width == 0 || area.height == 0 {
        return None;
    }
    let width = usize::from(area.width);
    let running = Style::default().fg(palette.secondary);
    let muted = Style::default().fg(palette.muted);
    let dim = muted.add_modifier(Modifier::DIM);

    // The indicator breathes beside its spinner; the label beside it stays solid,
    // so it keeps its contrast.
    let mut lead = vec![
        Span::styled(
            spinner_frame_for(activity_frame, motion),
            palette.breathe(running, motion, activity_frame),
        ),
        Span::raw(" "),
    ];
    let mut detail = String::new();
    let timer_style = if let Some((_, card)) = active_tool(state) {
        let label = sanitize_for_terminal(&card.action_label());
        let style = palette.chip(&label);
        lead.push(Span::styled(label, style));
        detail = sanitize_for_terminal(
            &card
                .display_arguments()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" "),
        );
        if !detail.is_empty() {
            lead.push(Span::raw(" "));
        }
        running
    } else {
        lead.push(Span::styled(activity_phase(state), running));
        muted
    };
    let mut timer_text = timers.activity.map(|elapsed| {
        crate::tool_cards::format_duration(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
    });

    let mut telemetry: Vec<(u8, Span<'static>)> = Vec::new();
    if let Some(elapsed) = timers.run {
        telemetry.push((
            1,
            Span::styled(
                crate::tool_cards::format_duration(
                    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
                ),
                muted,
            ),
        ));
    }
    let manual_compact = state
        .current_command
        .as_ref()
        .is_some_and(|command| command.command_type == crate::reducer::ActiveCommandType::Compact);
    if !manual_compact {
        if let Some(tokens) = state
            .run_progress
            .map(|progress| progress.streamed_tokens())
            .filter(|tokens| *tokens > 0)
        {
            telemetry.push((2, Span::styled(format_streamed_tokens(tokens), muted)));
        }
    }
    let queued = state
        .queued_steering()
        .saturating_add(state.queued_follow_ups());
    if queued > 0 {
        telemetry.push((3, Span::styled(format!("{queued} queued"), running)));
    }
    let fill = crate::context_view::fill(state);
    let pressured = fill.is_some_and(|fill| fill >= CONTEXT_WARNING_FILL);
    if pressured || !panel_docked {
        telemetry.push((
            4,
            Span::styled(
                crate::context_view::status_text(state),
                Style::default().fg(context_fill_color(fill, palette)),
            ),
        ));
    }
    let mut include_stop = state.current_command.is_some() && !state.cancel_requested;

    // Protect the spinner, label, and at least a short preview of a running tool's
    // argument before sizing the right-hand telemetry and `[stop]`.
    const MIN_DETAIL_COLUMNS: usize = 8;
    let lead_width = Line::from(lead.clone()).width();
    let min_detail = if detail.is_empty() {
        0
    } else {
        detail.width().min(MIN_DETAIL_COLUMNS)
    };
    let left_floor = lead_width + min_detail;
    let right_budget = width.saturating_sub(left_floor + 2);
    loop {
        if right_rendered_width(&telemetry, include_stop) <= right_budget {
            break;
        }
        if let Some((pos, _)) = telemetry
            .iter()
            .enumerate()
            .min_by_key(|(_, (priority, _))| *priority)
        {
            telemetry.remove(pos);
        } else if include_stop {
            include_stop = false;
        } else {
            break;
        }
    }

    let right_width = right_rendered_width(&telemetry, include_stop);
    let left_budget = if right_width > 0 {
        width.saturating_sub(right_width + 2)
    } else {
        width
    };
    let mut left = lead;
    if !detail.is_empty() {
        let timer_width = timer_text.as_ref().map_or(0, |timer| timer.width() + 1);
        let detail_room_with_timer = left_budget
            .saturating_sub(lead_width)
            .saturating_sub(timer_width);
        if detail_room_with_timer >= min_detail {
            left.push(Span::styled(
                clip_columns(&detail, detail_room_with_timer),
                Style::default().fg(palette.foreground),
            ));
        } else {
            timer_text = None;
            let detail_room = left_budget.saturating_sub(lead_width);
            if detail_room > 0 {
                left.push(Span::styled(
                    clip_columns(&detail, detail_room),
                    Style::default().fg(palette.foreground),
                ));
            }
        }
    }
    if let Some(timer) = timer_text
        .filter(|timer| Line::from(left.clone()).width() + 1 + timer.width() <= left_budget)
    {
        left.push(Span::raw(" "));
        left.push(Span::styled(timer, timer_style));
    }
    frame.render_widget(Paragraph::new(Line::from(left)), area);

    let mut stop_rect = None;
    if right_width > 0 {
        let mut right_spans: Vec<Span<'static>> = Vec::new();
        for (index, (_, span)) in telemetry.into_iter().enumerate() {
            if index > 0 {
                right_spans.push(Span::styled(" · ", dim));
            }
            right_spans.push(span);
        }
        if include_stop {
            const STOP_LABEL: &str = "[stop]";
            let stop_width = u16::try_from(STOP_LABEL.width()).unwrap_or(6);
            let rect = Rect::new(
                area.right().saturating_sub(stop_width),
                area.y,
                stop_width,
                1,
            );
            stop_rect = Some(rect);
            if !right_spans.is_empty() {
                right_spans.push(Span::raw("  "));
            }
            let hovered = pointer.is_some_and(|(column, row)| rect.contains((column, row).into()));
            let stop_style = if hovered {
                Style::default()
                    .fg(palette.error)
                    .add_modifier(Modifier::BOLD)
            } else {
                muted
            };
            right_spans.push(Span::styled(STOP_LABEL, stop_style));
        }
        let right_line = Line::from(right_spans);
        let columns = u16::try_from(right_line.width())
            .unwrap_or(u16::MAX)
            .min(area.width);
        frame.render_widget(
            Paragraph::new(right_line),
            Rect {
                x: area.right() - columns,
                width: columns,
                ..area
            },
        );
    }
    stop_rect
}

/// The tool that names and times the active status row. Only calls after the latest
/// reply qualify; cancellation takes precedence over any tool still running.
pub(crate) fn active_tool(
    state: &UiState,
) -> Option<(&TranscriptEntry, &crate::tool_cards::ToolCardSnapshot)> {
    if state.cancel_requested {
        return None;
    }
    current_turn(state)
        .iter()
        .rev()
        .take_while(|entry| !matches!(entry.kind, crate::transcript::TranscriptEntryKind::Message))
        .find_map(|entry| {
            let card = entry.tool_card()?;
            matches!(card.status, ToolStatus::Requested | ToolStatus::Running)
                .then_some((entry, card))
        })
}

/// The entries of the run in progress: everything after the prompt that started it,
/// including steers and follow-ups it took in, or after the latest prompt otherwise.
pub(crate) fn current_turn(state: &UiState) -> &[TranscriptEntry] {
    let entries = state.transcript.entries();
    let start = run_prompt_index(state)
        .map_or(0, |index| index + 1)
        .min(entries.len());
    &entries[start..]
}

/// Where the prompt that started the run in progress sits, or the latest prompt.
fn run_prompt_index(state: &UiState) -> Option<usize> {
    state
        .run_progress
        .and_then(|run| state.transcript.entry_index(run.prompt))
        .or_else(|| {
            state
                .transcript
                .entries()
                .iter()
                .rposition(|entry| entry.role == TranscriptRole::User)
        })
}

/// Why the last prompt failed, as up to three rows starting with `✗`, while nothing is
/// running. The backend's message already names the fix, such as `/connect` for
/// missing credentials, so it is shown as sent (sanitized and bounded).
fn failure_lines(state: &UiState, width: usize, palette: Palette) -> Vec<Line<'static>> {
    if state.current_command.is_some() || state.view_status != ViewStatus::Idle {
        return Vec::new();
    }
    let Some(error) = state.last_command_error.as_deref() else {
        return Vec::new();
    };
    wrapped_decision_rows(&format!("✗ Prompt failed: {error}"), width, 3)
        .into_iter()
        .map(|row| Line::styled(row, Style::default().fg(palette.error)))
        .collect()
}

/// Non-tool activity phase displayed by the live status row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ActivityPhase {
    Compacting,
    Cancelling,
    Thinking,
    Responding,
    Working,
}

/// Which non-tool phase the active run is currently in.
pub(crate) fn activity_phase_kind(state: &UiState) -> ActivityPhase {
    // Automatic compaction runs inside a prompt, so only the compaction event marks it.
    if state.interaction_status == crate::reducer::InteractionStatus::Compacting
        || state.context.compaction.is_some()
    {
        return ActivityPhase::Compacting;
    }
    if state.cancel_requested {
        return ActivityPhase::Cancelling;
    }
    let mut thinking = false;
    for entry in state
        .transcript
        .entries()
        .iter()
        .rev()
        .take_while(|entry| entry.role != TranscriptRole::User)
    {
        if entry.role == TranscriptRole::Assistant {
            if entry.is_responding() {
                return ActivityPhase::Responding;
            }
            if entry.is_thinking() {
                thinking = true;
            }
        }
    }
    if thinking {
        ActivityPhase::Thinking
    } else {
        ActivityPhase::Working
    }
}

/// What the run is doing when no call names it: compacting, cancelling, thinking,
/// responding, or otherwise working.
pub(crate) fn activity_phase(state: &UiState) -> String {
    match activity_phase_kind(state) {
        ActivityPhase::Compacting => "Compacting context…",
        ActivityPhase::Cancelling => "Cancelling…",
        ActivityPhase::Thinking => "Thinking…",
        ActivityPhase::Responding => "Responding…",
        ActivityPhase::Working => "Working…",
    }
    .into()
}

fn tone_style(tone: TranscriptRowTone, palette: Palette) -> Style {
    match tone {
        TranscriptRowTone::Action(family, mark) => palette.action_marker(family, mark),
        TranscriptRowTone::Success => Style::default().fg(palette.success),
        TranscriptRowTone::Warning => Style::default().fg(palette.warning),
        TranscriptRowTone::Error => Style::default().fg(palette.error),
        TranscriptRowTone::DiffAddition => palette.diff_line(false),
        TranscriptRowTone::DiffDeletion => palette.diff_line(true),
        TranscriptRowTone::DiffMore => Style::default().fg(palette.secondary),
        TranscriptRowTone::Surface => Style::default().fg(palette.foreground).bg(palette.surface),
        TranscriptRowTone::SurfaceNote => Style::default().fg(palette.muted).bg(palette.surface),
        _ => Style::default().fg(palette.muted),
    }
}

/// Match the run that owns the prompt, including any steers it accepted. A
/// terminal result can arrive before the command finishes syncing history.
fn active_prompt_index(state: &UiState) -> Option<usize> {
    use crate::reducer::ActiveCommandType;
    if !matches!(
        state.view_status,
        ViewStatus::Running | ViewStatus::WaitingForApproval | ViewStatus::WaitingForTrust
    ) || state.history.tail_evicted
        || !state.current_command.as_ref().is_some_and(|command| {
            matches!(
                command.command_type,
                ActiveCommandType::Prompt | ActiveCommandType::Wake | ActiveCommandType::Init
            )
        })
    {
        return None;
    }
    let index = match state.run_progress {
        Some(run) => state.transcript.entry_index(run.prompt)?,
        None => run_prompt_index(state)?,
    };
    state.transcript.entries()[index]
        .run_result()
        .is_none()
        .then_some(index)
}

/// A progress update still owns the row where its label was first painted.
fn speaker_slot(row: &TranscriptRow) -> bool {
    row.role == TranscriptRole::Assistant
        && (row.kind == TranscriptRowKind::Header
            || (row.anchor.position == RowPosition::Header
                && row.kind == TranscriptRowKind::Spacer))
}

/// Claim just one heading slot per visible response. The gap before a tool or
/// thought and the reserved header of a progress update can both host it.
/// Keep the original row anchors so browsing and copying still target the source.
fn place_speaker_headings(
    rows: &mut [TranscriptRow],
    state: &UiState,
    verbosity: crate::transcript_view::Verbosity,
) {
    let mut labelled = false;
    for row in rows {
        if row.role == TranscriptRole::User {
            labelled = false;
            continue;
        }
        let heading = row.kind == TranscriptRowKind::Header;
        let before_activity = row.anchor.position == RowPosition::UserLeadOut
            && !crate::transcript_view::shown_after_for(
                &state.transcript,
                row.anchor.entry_id,
                verbosity,
            )
            .and_then(TranscriptEntry::tool_card)
            .is_some_and(|card| card.user_shell);
        if !labelled && (before_activity || speaker_slot(row)) {
            if !heading {
                *row = TranscriptRow::speaker(row.anchor, TranscriptRole::Assistant);
            }
            labelled = true;
        } else if heading {
            row.kind = TranscriptRowKind::Spacer;
            row.spans.clear();
        }
    }
}

/// Use the outer margin for the marker and keep the content inset as a space.
fn rail_column(surface: Rect) -> u16 {
    surface.x.saturating_sub(1)
}

fn turn_rail(
    state: &UiState,
    row: &TranscriptRow,
    active: Option<usize>,
    palette: Palette,
) -> Option<(&'static str, Color)> {
    if row.anchor.position == RowPosition::UserLeadIn {
        return None;
    }
    if row.role == TranscriptRole::User {
        return Some(("▎", palette.primary));
    }
    let prompt = active?;
    let index = state.transcript.entry_index(row.anchor.entry_id)?;
    if index < prompt
        || (index == prompt && row.anchor.position != RowPosition::UserLeadOut)
        || matches!(
            row.kind,
            TranscriptRowKind::DirectoryChange | TranscriptRowKind::RunSummary
        )
    {
        return None;
    }
    let marker = if row.kind == TranscriptRowKind::Header {
        "╭"
    } else {
        "│"
    };
    Some((marker, palette.running_rail()))
}

enum SelectedRows {
    None,
    Anchor(RowAnchor),
    Message(TranscriptEntryId),
    CodeBlock {
        entry_id: TranscriptEntryId,
        source: std::ops::Range<usize>,
    },
}

impl SelectedRows {
    fn contains(&self, row: &TranscriptRow) -> bool {
        match self {
            Self::None => false,
            Self::Anchor(anchor) => row.anchor == *anchor,
            Self::Message(entry_id) => {
                row.anchor.entry_id == *entry_id
                    && row.anchor.position != RowPosition::UserLeadOut
                    && matches!(
                        row.kind,
                        TranscriptRowKind::Header | TranscriptRowKind::Content
                    )
            }
            Self::CodeBlock { entry_id, source } => {
                row.anchor.entry_id == *entry_id
                    && row.kind == TranscriptRowKind::Content
                    && row.spans.iter().any(|span| {
                        span.style.block == BlockStyle::Code
                            && span.affinity.source_offset >= source.start
                            && span.affinity.source_offset <= source.end
                    })
            }
        }
    }
}

fn selected_browse_rows(
    state: &UiState,
    rows: &[TranscriptRow],
    browse_selected: Option<BrowseTarget>,
) -> SelectedRows {
    let Some(target) = browse_selected else {
        return SelectedRows::None;
    };
    match target {
        BrowseTarget::Message(entry_id) => SelectedRows::Message(entry_id),
        BrowseTarget::RunSummary(entry_id) => rows
            .iter()
            .find(|row| {
                row.anchor.entry_id == entry_id && row.kind == TranscriptRowKind::RunSummary
            })
            .map_or(SelectedRows::None, |row| SelectedRows::Anchor(row.anchor)),
        BrowseTarget::CodeBlock {
            entry_id,
            source_start,
        } => state
            .transcript
            .entry(entry_id)
            .and_then(|entry| crate::markdown::code_block_at(&entry.content, source_start))
            .map_or(SelectedRows::None, |block| SelectedRows::CodeBlock {
                entry_id,
                source: block.source,
            }),
        BrowseTarget::Entry(_)
        | BrowseTarget::Turn(_)
        | BrowseTarget::Group(_)
        | BrowseTarget::Subgroup(_)
        | BrowseTarget::Output(_) => rows
            .iter()
            .find(|row| {
                BrowseTarget::for_row(row) == target
                    && matches!(
                        row.kind,
                        TranscriptRowKind::CardAction
                            | TranscriptRowKind::CardGroup
                            | TranscriptRowKind::Thought
                    )
                    && !matches!(
                        row.anchor.position,
                        crate::transcript_view::RowPosition::ThoughtContent(_)
                    )
            })
            .or_else(|| {
                rows.iter().find(|row| {
                    BrowseTarget::for_row(row) == target
                        && matches!(
                            row.kind,
                            TranscriptRowKind::CardDetail | TranscriptRowKind::CardOmission
                        )
                })
            })
            .map_or(SelectedRows::None, |row| SelectedRows::Anchor(row.anchor)),
    }
}

#[allow(clippy::too_many_arguments)]
fn render_transcript_row(
    frame: &mut Frame<'_>,
    area: Rect,
    row: TranscriptRow,
    selected: bool,
    user_surface: bool,
    palette: Palette,
    pulse: Option<u8>,
    live_elapsed: Option<std::time::Duration>,
    rail: Option<(&'static str, Color)>,
    glow: Option<Color>,
    links: &mut Vec<crate::hyperlink::PaintedLink>,
    painted_images: &mut Vec<crate::terminal_images::PaintedImage>,
) {
    let diff = matches!(
        row.tone,
        TranscriptRowTone::DiffAddition | TranscriptRowTone::DiffDeletion
    );
    let palette = if diff { palette.inline_diff() } else { palette };
    let user = user_surface;
    let code = row
        .spans
        .iter()
        .any(|span| span.style.block == BlockStyle::Code);
    let base = if user {
        palette.user_text()
    } else {
        palette.base()
    };
    // A card whose call just finished glows briefly under its action row; a selected
    // row's band covers the glow and every fill below.
    let approval = matches!(row.tone, TranscriptRowTone::Action(_, ActionMark::Approval));
    let base = if approval && palette.shows_bands() {
        base.bg(palette.surface)
    } else {
        glow.map_or(base, |glow| base.bg(glow))
    };
    // Everything drawn on a selected row goes through its band, which keeps text
    // readable on it.
    let on_row = |style: Style| {
        if selected {
            palette.selected_row(style)
        } else {
            style
        }
    };
    let base = on_row(base);
    frame.render_widget(Block::default().style(base), area);
    let mut content = content_area(area);
    // Use the existing inset: decoration must not shift wrapping, copied text, or
    // mouse hit targets.
    if let Some((glyph, color)) = rail.filter(|_| content.x > area.x) {
        frame.render_widget(
            Paragraph::new(Span::styled(glyph, on_row(base.fg(color)))),
            Rect::new(rail_column(area), area.y, 1, 1),
        );
    }
    // A group member hangs under its group's line, then its own rows' gutter follows.
    // Both sit beside a code or diff row's fill rather than inside it.
    for gutter in [row.group_gutter, row.gutter] {
        let gutter = match gutter {
            RowGutter::None => continue,
            RowGutter::Connector => RESULT_CONNECTOR,
            RowGutter::Indent => RESULT_INDENT,
            RowGutter::NestedConnector => "  └ ",
            RowGutter::NestedIndent => "    ",
            RowGutter::Disclosure { expanded: true } => "▾ ",
            RowGutter::Disclosure { expanded: false } => "▸ ",
        };
        let columns = u16::try_from(gutter.width())
            .unwrap_or(u16::MAX)
            .min(content.width);
        frame.render_widget(
            Paragraph::new(Span::styled(gutter, on_row(base.fg(palette.muted)))),
            Rect::new(content.x, content.y, columns, 1),
        );
        content.x += columns;
        content.width -= columns;
    }
    // A selected row's band stands in for the code and diff fills; a reversed
    // selection keeps them.
    if !(selected && palette.shows_bands()) {
        paint_row_fill(frame, content, &row, code, base, palette);
    }
    let style = match row.kind {
        TranscriptRowKind::Header if row.role == TranscriptRole::Assistant => base
            .patch(palette.speaker_label())
            .fg(palette.assistant_color()),
        TranscriptRowKind::CardAction
        | TranscriptRowKind::CardGroup
        | TranscriptRowKind::Evidence
        | TranscriptRowKind::Thought => base.fg(palette.muted),
        _ if user && row.tone != TranscriptRowTone::Muted => base,
        _ if matches!(
            row.tone,
            TranscriptRowTone::Success
                | TranscriptRowTone::Warning
                | TranscriptRowTone::Error
                | TranscriptRowTone::DiffAddition
                | TranscriptRowTone::DiffDeletion
                | TranscriptRowTone::DiffMore
                | TranscriptRowTone::Surface
                | TranscriptRowTone::SurfaceNote
        ) =>
        {
            base.patch(tone_style(row.tone, palette))
        }
        _ if row.tone == TranscriptRowTone::Muted => base.fg(palette.muted),
        _ => base,
    };
    // While the run is active, an in-progress marker animates as a spinner. The
    // shape changes rather than the brightness, so it reads the same in monochrome.
    let spinner = pulse.map(|frame| format!("{} ", spinner_frame(frame)));
    let mode = (row.kind == TranscriptRowKind::RunSummary)
        .then(|| {
            row.spans
                .iter()
                .position(|span| span.style.inline == InlineStyle::RunMode)
        })
        .flatten();
    // Where each linked span lands: its first column and width in the row.
    let mut linked = Vec::new();
    let mut column = 0_u16;
    let mut spans = row
        .spans
        .into_iter()
        .map(|span| {
            let mut semantic = match row.tone {
                TranscriptRowTone::Action(family, mark) => {
                    action_span_style(base, span.style, palette, family, mark)
                }
                _ => markdown_span_style(style, span.style, palette),
            };
            if diff && span.style.inline == InlineStyle::DiffGutter {
                semantic.bg = Some(base.bg.unwrap_or(Color::Reset));
            }
            let semantic = on_row(semantic);
            let painted = match &spinner {
                Some(spinner) if span.style.inline == InlineStyle::ToolStatus => {
                    Span::styled(spinner.clone(), semantic)
                }
                _ => Span::styled(span.text, semantic),
            };
            let width = u16::try_from(painted.width()).unwrap_or(u16::MAX);
            if let Some(link) = span.link {
                linked.push((column, width, link));
            }
            column = column.saturating_add(width);
            painted
        })
        .collect::<Vec<_>>();
    if let Some(mode) = mode {
        let style = palette.run_mode(spans[mode].content.trim());
        spans[mode].style = on_row(spans[mode].style.patch(style));
    }
    // Keep the time in the same column while browsing. Show the hint in the
    // space reserved between the action and its trailing metadata.
    let live = live_elapsed.map(|elapsed| {
        crate::tool_cards::format_duration(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
    });
    let trailing = match (row.trailing.as_deref(), live.as_deref()) {
        (Some(trailing), _) => Some((trailing, palette.muted)),
        (None, Some(live)) => Some((live, palette.muted)),
        (None, None) => None,
    };
    if let Some(hint) = row.fold_hint.text().filter(|_| selected) {
        spans.push(Span::styled(hint, on_row(base.fg(palette.muted))));
    }
    if let Some((text, color)) = trailing {
        let gap = if matches!(
            row.kind,
            TranscriptRowKind::CardAction | TranscriptRowKind::CardGroup
        ) {
            let used = spans.iter().map(Span::width).sum::<usize>() + text.width();
            usize::from(content.width).saturating_sub(used).max(1)
        } else {
            1
        };
        spans.push(Span::styled(" ".repeat(gap), on_row(base)));
        spans.push(Span::styled(text.to_owned(), on_row(base.fg(color))));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), content);
    for (start, width, link) in linked {
        let width = width.min(content.width.saturating_sub(start));
        if width > 0 {
            let area = Rect::new(content.x + start, content.y, width, 1);
            links.push(crate::hyperlink::record(frame.buffer_mut(), area, link));
        }
    }
    // The arrow takes the blank middle of the label gap. A row cut short can put
    // its `…` there instead, which stays.
    if let Some(arrow) = row.fold_arrow.filter(|arrow| arrow.column < content.width) {
        let position = (content.x + arrow.column, content.y);
        if frame.buffer_mut()[position].symbol() == " " {
            frame.buffer_mut()[position]
                .set_symbol(arrow.symbol())
                .set_style(on_row(Style::default().fg(palette.muted)));
        }
    }
    if let Some(spec) = row.image {
        let img_width = spec.cols.min(content.width);
        if img_width > 0 && content.height > 0 {
            let img_rect = Rect::new(content.x, content.y, img_width, 1);
            let bg = base.bg.unwrap_or(Color::Reset);
            let placement = crate::terminal_images::PlacementKey::Transcript {
                entry_id: row.anchor.entry_id,
                image_index: spec.index,
            };
            let buffer = frame.buffer_mut();
            let row_cells: Vec<ratatui::buffer::Cell> = (img_rect.left()..img_rect.right())
                .map(|x| buffer[(x, img_rect.y)].clone())
                .collect();
            if let Some(last) = painted_images.last_mut().filter(|last| {
                last.placement == placement
                    && last.rect.x == img_rect.x
                    && last.rect.width == img_rect.width
                    && last.rect.bottom() == img_rect.y
                    && last.first_image_row.saturating_add(last.rect.height) == spec.image_row
                    && last.bg == bg
            }) {
                last.rect.height += 1;
                last.snapshot.extend(row_cells);
            } else {
                painted_images.push(crate::terminal_images::PaintedImage {
                    placement,
                    key: spec.key,
                    rect: img_rect,
                    total_rows: spec.total_rows,
                    first_image_row: spec.image_row,
                    bg,
                    snapshot: row_cells,
                    ignore_overlay_rect: false,
                });
            }
        }
    }
}

/// Paints the fill under a code, diff or surface row. A changed line's band starts after
/// its line numbers, which stay on the plain background beside it.
fn paint_row_fill(
    frame: &mut Frame<'_>,
    content: Rect,
    row: &TranscriptRow,
    code: bool,
    base: Style,
    palette: Palette,
) {
    if code {
        frame.render_widget(Block::default().style(palette.composer()), content);
        return;
    }
    let line_numbers = match row.tone {
        TranscriptRowTone::DiffAddition | TranscriptRowTone::DiffDeletion => row
            .spans
            .iter()
            .take_while(|span| span.style.inline == InlineStyle::DiffGutter)
            .map(|span| u16::try_from(span.text.width()).unwrap_or(u16::MAX))
            .fold(0_u16, u16::saturating_add)
            .min(content.width),
        TranscriptRowTone::Surface | TranscriptRowTone::SurfaceNote => 0,
        _ => return,
    };
    let band = Rect {
        x: content.x + line_numbers,
        width: content.width - line_numbers,
        ..content
    };
    frame.render_widget(
        Block::default().style(base.patch(tone_style(row.tone, palette))),
        band,
    );
}

/// How a frame moves: the motion the terminal and settings allow, and the tool cards
/// still glowing after their call finished.
#[derive(Clone, Copy, Debug, Default)]
pub struct Motion<'a> {
    pub mode: MotionMode,
    /// Cards whose call finished lately, each with the activity frame it finished on.
    pub finished: &'a [(TranscriptEntryId, u8)],
    /// How far the welcome logo's entrance has got.
    pub logo: startup_logo::Entrance,
}

impl Motion<'_> {
    /// Whether a pending decision's border breathes, which needs a smooth blend.
    fn decision_pulse(self) -> bool {
        self.mode == MotionMode::Smooth
    }

    /// How many frames ago `entry`'s call finished, while it still glows.
    fn finished_age(self, entry: TranscriptEntryId, frame: u8) -> Option<u8> {
        self.finished
            .iter()
            .find(|(id, _)| *id == entry)
            .map(|(_, finished)| frame.wrapping_sub(*finished))
    }
}

/// How many frames ago the call a card row shows finished, while it still glows. A
/// folded group row glows for its most recent member.
fn finished_age(
    state: &UiState,
    row: &TranscriptRow,
    motion: Motion<'_>,
    frame: u8,
    fold: &crate::transcript_view::FoldState,
) -> Option<u8> {
    if motion.finished.is_empty() {
        return None;
    }
    match row.kind {
        TranscriptRowKind::CardAction => motion.finished_age(row.anchor.entry_id, frame),
        TranscriptRowKind::CardGroup => {
            CardGroups::for_entry(&state.transcript, row.anchor.entry_id, fold).and_then(|groups| {
                groups
                    .for_target(BrowseTarget::for_row(row))?
                    .members
                    .iter()
                    .filter_map(|member| motion.finished_age(*member, frame))
                    .min()
            })
        }
        _ => None,
    }
}

/// Braille spinner frames, one per 125 ms activity tick.
/// Each frame is one display column wide so active lines never jitter horizontally.
pub(crate) const SPINNER_FRAMES: [&str; 8] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"];

pub(crate) fn spinner_frame(frame: u8) -> &'static str {
    SPINNER_FRAMES[usize::from(frame) % SPINNER_FRAMES.len()]
}

pub(crate) fn spinner_frame_for(frame: u8, motion: MotionMode) -> &'static str {
    if motion == MotionMode::Still {
        SPINNER_FRAMES[0]
    } else {
        spinner_frame(frame)
    }
}

/// Whether `row` is the note under a diff card's preview that stands for its hidden
/// changes, which a click opens as the diff's review.
fn is_diff_more_row(state: &UiState, row: &TranscriptRow) -> bool {
    row.kind == TranscriptRowKind::CardDetail
        && matches!(
            row.tone,
            TranscriptRowTone::DiffMore | TranscriptRowTone::SurfaceNote
        )
        && row.spans.first().is_some_and(|span| {
            span.text
                .trim_start()
                .starts_with(crate::diff_card::MORE_MARKER)
        })
        && state
            .transcript
            .entry(row.anchor.entry_id)
            .and_then(|entry| entry.tool_card())
            .is_some_and(|card| {
                matches!(
                    &card.structured_detail,
                    DetailAvailability::LiveRetained(detail) if crate::diff_review::is_diff(detail)
                )
            })
}

fn selected_detail<'a>(
    state: &'a UiState,
    view: &DetailView,
) -> Option<&'a ToolDetailPresentation> {
    let selected = view.selected_entry()?;
    if let Some(detail) = state
        .history
        .active_exact_detail
        .as_ref()
        .filter(|detail| detail.target == selected)
    {
        return Some(&detail.presentation);
    }
    let entry = state.transcript.entry(selected)?;
    let card = entry.tool_card()?;
    let DetailAvailability::LiveRetained(detail) = &card.structured_detail else {
        return None;
    };
    Some(detail)
}

pub fn render_detail_overlay(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &UiState,
    view: &mut DetailView,
    palette: Palette,
) -> dialog::Controls {
    if let Some(card) = view
        .selected_entry()
        .and_then(|entry_id| crate::script_detail::script_card(state, entry_id))
    {
        return crate::script_detail::render(frame, area, &mut view.script, card, palette);
    }
    if let Some(presentation) = selected_detail(state, view) {
        return render_detail(frame, area, view, presentation, palette);
    }
    dialog::Controls::default()
}

fn render_detail(
    frame: &mut Frame<'_>,
    area: Rect,
    view: &mut DetailView,
    presentation: &ToolDetailPresentation,
    palette: Palette,
) -> dialog::Controls {
    let is_diff = view.shows_diff_review(presentation);
    let title = match (is_diff, presentation.truncated) {
        (true, true) => "review · this tool edit · before ↔ after · retained content incomplete",
        (true, false) => "review · this tool edit · before ↔ after",
        (false, true) => "live retained detail · retained content incomplete",
        (false, false) => "live retained detail",
    };
    let key = |code| crossterm::event::KeyEvent::new(code, crossterm::event::KeyModifiers::NONE);
    let hints = if is_diff {
        vec![
            Hint {
                label: "Esc",
                description: "close",
                key: key(crossterm::event::KeyCode::Esc),
            },
            Hint {
                label: "s",
                description: "split",
                key: key(crossterm::event::KeyCode::Char('s')),
            },
            Hint {
                label: "c",
                description: "context",
                key: key(crossterm::event::KeyCode::Char('c')),
            },
            Hint {
                label: "Tab",
                description: "edit",
                key: key(crossterm::event::KeyCode::Tab),
            },
            Hint {
                label: "[",
                description: "prev",
                key: key(crossterm::event::KeyCode::Char('[')),
            },
            Hint {
                label: "]",
                description: "next",
                key: key(crossterm::event::KeyCode::Char(']')),
            },
        ]
    } else {
        let mut hints = vec![
            Hint {
                label: "Esc",
                description: "close",
                key: key(crossterm::event::KeyCode::Esc),
            },
            Hint {
                label: "↑",
                description: "up",
                key: key(crossterm::event::KeyCode::Up),
            },
            Hint {
                label: "↓",
                description: "down",
                key: key(crossterm::event::KeyCode::Down),
            },
        ];
        if area.width >= 56 {
            hints.extend([
                Hint {
                    label: "PgUp",
                    description: "page",
                    key: key(crossterm::event::KeyCode::PageUp),
                },
                Hint {
                    label: "PgDn",
                    description: "page",
                    key: key(crossterm::event::KeyCode::PageDown),
                },
            ]);
        }
        hints
    };
    let layout = Dialog {
        title,
        tabs: &[],
        filter: None,
        hints: &hints,
    }
    .render(frame, area, palette);
    if layout.body.width == 0 || layout.body.height == 0 {
        return layout.controls;
    }
    let content_area = if layout.body.height >= 3 {
        let heading = if presentation.summary.is_empty() {
            presentation.title.clone()
        } else {
            format!("{}  {}", presentation.title, presentation.summary)
        };
        frame.render_widget(
            Paragraph::new(sanitize_for_terminal(&heading).replace('\n', " ")),
            Rect::new(layout.body.x, layout.body.y, layout.body.width, 1),
        );
        frame.render_widget(
            Paragraph::new("─".repeat(usize::from(layout.body.width))).style(palette.border()),
            Rect::new(layout.body.x, layout.body.y + 1, layout.body.width, 1),
        );
        Rect::new(
            layout.body.x,
            layout.body.y + 2,
            layout.body.width,
            layout.body.height - 2,
        )
    } else {
        layout.body
    };

    let width = usize::from(content_area.width).max(1);
    let height = usize::from(content_area.height).max(1);
    let lines = if is_diff {
        view.review.lines(presentation, width, height, palette)
    } else {
        view.set_geometry(presentation, width, height);
        let rows = view.visible_rows(presentation);
        if rows.is_empty() {
            vec![Line::styled(
                "(no retained detail rows)",
                Style::default().fg(palette.muted),
            )]
        } else {
            rows.into_iter()
                .map(|row| detail_line(row, palette))
                .collect()
        }
    };
    frame.render_widget(Paragraph::new(Text::from(lines)), content_area);
    layout.controls
}

fn detail_line(row: DetailViewRow, palette: Palette) -> Line<'static> {
    let style = match row.kind {
        DetailRowKind::Addition => palette.diff_line(false),
        DetailRowKind::Deletion => palette.diff_line(true),
        DetailRowKind::Hunk | DetailRowKind::Header => Style::default()
            .fg(palette.primary)
            .add_modifier(Modifier::BOLD),
        DetailRowKind::GrepMatch => Style::default().fg(palette.accent),
        DetailRowKind::Omission | DetailRowKind::Note => Style::default().fg(palette.warning),
        DetailRowKind::Context | DetailRowKind::ReadLine | DetailRowKind::FindPath => {
            Style::default()
        }
    };
    Line::styled(row.text, style)
}

fn action_span_style(
    base: Style,
    span: TranscriptSpanStyle,
    palette: Palette,
    family: ActionFamily,
    mark: ActionMark,
) -> Style {
    let muted = base.fg(palette.muted);
    match span.inline {
        InlineStyle::ToolArgument
            if family == ActionFamily::Summary && mark == ActionMark::Done =>
        {
            base.fg(palette.foreground)
        }
        InlineStyle::ToolName => base.patch(palette.action_verb(family, mark)),
        InlineStyle::ToolStatus => base.patch(palette.action_marker(family, mark)),
        InlineStyle::ToolPath if family == ActionFamily::Change && mark == ActionMark::Done => {
            base.patch(palette.tool_path()).add_modifier(Modifier::BOLD)
        }
        InlineStyle::ToolArgument | InlineStyle::ToolPath
            if matches!(family, ActionFamily::Exploration | ActionFamily::Summary)
                && mark == ActionMark::Done =>
        {
            muted
        }
        InlineStyle::ToolArgument | InlineStyle::ToolPath | InlineStyle::ToolCommand
            if matches!(mark, ActionMark::Approval | ActionMark::Failed) =>
        {
            markdown_span_style(base, span, palette).add_modifier(Modifier::BOLD)
        }
        InlineStyle::Normal
            if matches!(
                mark,
                ActionMark::Failed | ActionMark::Denied | ActionMark::Approval
            ) =>
        {
            base.patch(palette.action_marker(family, mark))
                .add_modifier(Modifier::BOLD)
        }
        _ => markdown_span_style(muted, span, palette),
    }
}

fn markdown_span_style(base: Style, semantic: TranscriptSpanStyle, palette: Palette) -> Style {
    let base = semantic
        .tone
        .map_or(base, |tone| base.patch(tone_style(tone, palette)));
    let mut style = match semantic.block {
        BlockStyle::Normal => base,
        BlockStyle::Heading(level) => base.patch(palette.semantic_heading(level)),
        BlockStyle::Code => base.fg(palette.foreground).bg(palette.surface),
        BlockStyle::RawHtml => base.fg(palette.muted),
    };
    style = match semantic.inline {
        InlineStyle::Normal => style,
        InlineStyle::Code => style.patch(palette.semantic_inline_code()),
        InlineStyle::Link => style.fg(palette.link()).add_modifier(Modifier::UNDERLINED),
        InlineStyle::QuoteMarker => style.fg(palette.muted),
        InlineStyle::ListMarker => style.patch(palette.semantic_list_marker()),
        InlineStyle::TableBorder => style.fg(palette.muted),
        InlineStyle::ToolName | InlineStyle::ToolStatus => style,
        InlineStyle::ToolCommand => style.patch(palette.tool_command()),
        InlineStyle::ToolPath => style.patch(palette.tool_path()),
        InlineStyle::ToolArgument => style.patch(palette.tool_argument()),
        InlineStyle::ApprovalTag => style
            .fg(palette.warning)
            .bg(palette.surface)
            .add_modifier(Modifier::BOLD),
        InlineStyle::DiffChange => style,
        InlineStyle::DiffGutter => style.fg(palette.muted),
        // Coloured by its name where the row is drawn.
        InlineStyle::RunMode => style,
        InlineStyle::RunDuration => style.fg(palette.foreground),
        InlineStyle::DiffSign => style.fg(if style.bg == Some(palette.deletion_background) {
            palette.error
        } else if style.bg == Some(palette.addition_background) {
            palette.success
        } else {
            palette.muted
        }),
    };
    style = palette.syntax(style, semantic.syntax);
    if semantic.inline == InlineStyle::DiffChange {
        style = palette.diff_change(style);
    }
    if semantic.syntax == SyntaxClass::Comment {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if semantic.syntax == SyntaxClass::Keyword {
        style = style.add_modifier(Modifier::BOLD);
    }
    if semantic.strong {
        style = style.add_modifier(Modifier::BOLD);
    }
    if semantic.emphasis {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if semantic.struck {
        style = style.add_modifier(Modifier::CROSSED_OUT);
    }
    style
}

/// Whether the composer has spare rows for keys and notices.
fn composer_padded(state: &UiState, padded: bool, area: Rect) -> bool {
    editable(state) && padded && area.height >= 3
}

/// Use the provider as a fallback while its model is unknown. A stale selection
/// keeps its qualifier wherever the footer displays it.
fn footer_model(state: &UiState) -> Vec<Span<'static>> {
    let Some(provider) = state.provider.as_deref() else {
        return Vec::new();
    };
    let model = state
        .model_catalog
        .as_ref()
        .and_then(|catalog| catalog.selection.effective_model.as_deref())
        .or(state.model.as_deref())
        .unwrap_or(provider);
    let mut spans = vec![Span::raw(sanitize_for_terminal(model))];
    if let Some(effort) = shown_effort(state) {
        let style = if effort.is_default {
            Style::default()
        } else {
            Style::default().bold()
        };
        spans.extend([
            Span::raw(" · "),
            Span::styled(sanitize_for_terminal(effort.level), style),
        ]);
    }
    if state.model_selection_stale {
        spans.push(Span::raw(" (last confirmed)"));
    }
    spans
}

/// Inline hints and notices stay inside the same horizontal inset as the draft.
fn composer_hint_room(area: Rect) -> usize {
    usize::from(area.width.saturating_sub(2 * CONTENT_PADDING))
}

fn render_composer_hint(frame: &mut Frame<'_>, area: Rect, y: u16, text: Line<'static>) {
    frame.render_widget(
        Paragraph::new(text.right_aligned()),
        content_area(Rect {
            y,
            height: 1,
            ..area
        }),
    );
}

/// During a run that takes input, the keys that follow up or steer, in the
/// composer's top padding. They stay beside the draft they act on, whatever notice
/// the footer is showing; a composer too narrow for both leaves them out.
fn render_composer_run_keys(
    frame: &mut Frame<'_>,
    area: Rect,
    bindings: &Bindings,
    palette: Palette,
) {
    let keys = keycap_hints(
        &format!(
            "{} follow-up · {} steer",
            primary_label(bindings, KeyAction::Submit),
            primary_label(bindings, KeyAction::AlternateSubmit)
        ),
        palette,
    )
    .style(Style::default().fg(palette.muted));
    if keys.width() <= composer_hint_room(area) {
        render_composer_hint(frame, area, area.y, keys);
    }
}

/// Draw the draft's attached images as one row of chips, eliding what does not fit.
fn render_composer_chips(frame: &mut Frame<'_>, area: Rect, chips: &[String], palette: Palette) {
    let chip_style = Style::default().fg(palette.secondary);
    let mut spans = Vec::new();
    let mut used = 0usize;
    let width = usize::from(area.width);
    for (index, chip) in chips.iter().enumerate() {
        let text = format!("[{}]", sanitize_for_terminal(chip));
        let separator = usize::from(index > 0);
        if used + separator + text.width() > width {
            let more = format!(" +{}", chips.len() - index);
            if used + more.width() <= width {
                spans.push(Span::styled(more, Style::default().fg(palette.muted)));
            }
            break;
        }
        if separator == 1 {
            spans.push(Span::raw(" "));
        }
        used += separator + text.width();
        spans.push(Span::styled(text, chip_style));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

#[allow(clippy::too_many_arguments)]
fn render_composer(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &UiState,
    layout: Option<&ComposerLayout>,
    focused: bool,
    padded: bool,
    palette: Palette,
    bindings: &Bindings,
) -> Option<mouse::Editor> {
    let padded = composer_padded(state, padded, area);
    let block = Block::default()
        .padding(Padding::new(
            CONTENT_PADDING,
            CONTENT_PADDING,
            u16::from(padded),
            u16::from(padded),
        ))
        .style(if editable(state) {
            palette.draft_surface()
        } else {
            palette.base()
        });
    let mut inner = block.inner(area);
    if editable(state) {
        frame.render_widget(block, area);
        if padded && state.active_prompt_editable() {
            render_composer_run_keys(frame, area, bindings, palette);
        }
        let layout = layout.expect("editable composer requires a visual layout");
        let prefix_width = u16::try_from(COMPOSER_PREFIX.width()).unwrap_or(2);
        if !layout.chips.is_empty() && inner.height >= 2 {
            // Indented past the prompt prefix so the chips line up with the draft.
            let chips_area = Rect {
                x: inner.x.saturating_add(prefix_width).min(inner.right()),
                y: inner.y,
                width: inner.width.saturating_sub(prefix_width),
                height: 1,
            };
            render_composer_chips(frame, chips_area, &layout.chips, palette);
            inner.y += 1;
            inner.height -= 1;
        }
        let prefix_area = Rect {
            x: inner.x,
            y: inner.y,
            width: prefix_width.min(inner.width),
            height: 1,
        };
        if prefix_area.width > 0 && prefix_area.y < inner.bottom() {
            let marker = if state.view_status == ViewStatus::Error {
                palette.error
            } else if state.mode_confirmed && state.mode == AgentMode::Plan {
                palette.warning
            } else if state.active_prompt_editable() {
                palette.secondary
            } else {
                palette.accent
            };
            frame.render_widget(
                Paragraph::new(COMPOSER_PREFIX)
                    .style(Style::default().fg(palette.draft_marker(marker)).bold()),
                prefix_area,
            );
        }
        let editor_area = Rect {
            x: inner.x.saturating_add(prefix_width).min(inner.right()),
            y: inner.y,
            width: inner.width.saturating_sub(prefix_width),
            height: inner.height,
        };
        let vertical_scroll = layout
            .cursor_row
            .saturating_sub(usize::from(editor_area.height.saturating_sub(1)));
        let visible_rows = layout
            .rows
            .iter()
            .skip(vertical_scroll)
            .take(usize::from(editor_area.height))
            .collect::<Vec<_>>();
        if layout.is_empty {
            let placeholder = if state.active_prompt_editable() {
                "Steer Wisp…"
            } else {
                "Ask Wisp anything…"
            };
            frame.render_widget(
                Paragraph::new(placeholder)
                    .style(Style::default().fg(palette.draft_marker(palette.muted))),
                editor_area,
            );
        } else {
            let context = prompt_highlighting::Context::new(
                state.command_catalog.as_deref(),
                state.project_files.snapshot.as_deref(),
            )
            .with_skills(state.skills.snapshot.as_deref());
            let mut highlighted_line = None;
            let mut highlights = Vec::new();
            let rows = visible_rows
                .iter()
                .map(|row| {
                    if highlighted_line != Some(row.logical_row) {
                        let line = &layout.lines[row.logical_row];
                        highlights = prompt_highlighting::merge_highlights(
                            line.markdown_highlights.clone(),
                            prompt_highlighting::line_highlights(
                                &line.text,
                                line.truncated,
                                row.logical_row,
                                layout.raw_line_count,
                                &context,
                            ),
                            prompt_highlighting::MAX_HIGHLIGHTS_PER_LINE,
                        );
                        highlighted_line = Some(row.logical_row);
                    }
                    styled_composer_line(
                        row,
                        &highlights,
                        layout.lines[row.logical_row].selection.as_ref(),
                        usize::from(editor_area.width),
                        palette,
                    )
                })
                .collect::<Vec<_>>();
            frame.render_widget(Paragraph::new(rows), editor_area);
        }
        let cursor_x = editor_area
            .x
            .saturating_add(u16::try_from(layout.cursor_column).unwrap_or(u16::MAX));
        let cursor_y = editor_area.y.saturating_add(
            u16::try_from(layout.cursor_row.saturating_sub(vertical_scroll)).unwrap_or(u16::MAX),
        );
        if focused && cursor_x < editor_area.right() && cursor_y < editor_area.bottom() {
            frame.set_cursor_position((cursor_x, cursor_y));
        }
        return Some(mouse::Editor {
            area: editor_area,
            revision: layout.revision,
            rows: visible_rows
                .into_iter()
                .map(|row| mouse::EditorRow {
                    logical_row: row.logical_row,
                    column_start: row.column_start,
                    column_end: row.column_start.saturating_add(row.text.width()),
                })
                .collect(),
        });
    }

    let message = if let Some(operation) = state.session_operation.as_ref() {
        operation.label().into()
    } else {
        match state.view_status {
            ViewStatus::Running if state.cancel_requested => "Cancelling current prompt…".into(),
            ViewStatus::Running => {
                "Prompt in progress. Esc/Ctrl-C cancels; steering arrives in #466.".into()
            }
            ViewStatus::Error => "Wisp's backend stopped. Ctrl-C exits.".into(),
            ViewStatus::Idle | ViewStatus::WaitingForApproval | ViewStatus::WaitingForTrust => {
                String::new()
            }
        }
    };
    frame.render_widget(
        Paragraph::new(message)
            .block(block)
            .alignment(Alignment::Center)
            .wrap(Wrap { trim: true }),
        area,
    );
    None
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ComposerVisualRow {
    logical_row: usize,
    column_start: usize,
    text: String,
}

struct ComposerLogicalLine {
    text: String,
    truncated: bool,
    selection: Option<std::ops::Range<usize>>,
    markdown_highlights: Vec<Highlight>,
}

struct ComposerLayout {
    revision: u64,
    is_empty: bool,
    /// Labels of the images attached to the draft, drawn as one row above it.
    chips: Vec<String>,
    raw_line_count: usize,
    lines: Vec<ComposerLogicalLine>,
    rows: Vec<ComposerVisualRow>,
    cursor_row: usize,
    cursor_column: usize,
}

/// Reuse the expensive Unicode-aware draft layout until its inputs change.
#[derive(Default)]
pub(crate) struct ComposerLayoutCache {
    revision: Option<u64>,
    width: usize,
    layout: Option<ComposerLayout>,
    chips: Vec<String>,
    #[cfg(test)]
    rebuilds: usize,
}

impl ComposerLayoutCache {
    /// Show these image chips above the draft; the draft's own layout is kept.
    pub(crate) fn set_chips(&mut self, chips: Vec<String>) {
        self.chips = chips;
    }

    fn layout(&mut self, editor: &PromptEditor, width: usize) -> &ComposerLayout {
        let width = width.max(1);
        if self.revision != Some(editor.revision()) || self.width != width {
            self.layout = Some(composer_layout(editor, width));
            self.revision = Some(editor.revision());
            self.width = width;
            #[cfg(test)]
            {
                self.rebuilds += 1;
            }
        }
        let layout = self.layout.as_mut().expect("composer layout was cached");
        if layout.chips != self.chips {
            layout.chips.clone_from(&self.chips);
        }
        layout
    }

    #[cfg(test)]
    fn rebuilds(&self) -> usize {
        self.rebuilds
    }
}

fn composer_editor_width(area_width: u16) -> usize {
    usize::from(area_width.saturating_sub(2))
        .saturating_sub(COMPOSER_PREFIX.width())
        .max(1)
}

#[cfg(test)]
fn composer_visual_row_count(projection: &PromptProjection<'_>, width: usize) -> usize {
    let width = width.max(1);
    projection
        .text()
        .split('\n')
        .map(|line| visual_row_count(line, width))
        .sum::<usize>()
        .saturating_add(usize::from(cursor_needs_continuation_row(
            projection, width,
        )))
}

#[cfg(test)]
fn visual_row_count(line: &str, width: usize) -> usize {
    visual_row_metrics(line, width).0
}

fn visual_row_metrics(line: &str, width: usize) -> (usize, usize, usize) {
    let mut rows = Vec::new();
    append_composer_visual_rows(&mut rows, 0, line, width);
    let final_width = rows.last().map_or(0, |row| row.text.width());
    (
        rows.len(),
        final_width,
        crate::prompt_editor::display_width(line),
    )
}

fn cursor_needs_continuation_row(projection: &PromptProjection<'_>, width: usize) -> bool {
    let Some(line) = projection.text().split('\n').nth(projection.cursor_row()) else {
        return false;
    };
    let (_, final_row_width, line_width) = visual_row_metrics(line, width);
    projection.cursor_column() == line_width && final_row_width == width
}

fn composer_layout(editor: &PromptEditor, width: usize) -> ComposerLayout {
    let width = width.max(1);
    let projection = editor.projection();
    let selection = projection.selection();
    let mut line_start = 0;
    let mut lines = projection
        .text()
        .split('\n')
        .map(|line| {
            let mut end = line.len().min(prompt_highlighting::MAX_LINE_BYTES);
            while !line.is_char_boundary(end) {
                end -= 1;
            }
            let line_end = line_start + line.len();
            let selected_columns = selection.as_ref().and_then(|range| {
                let start = range.start.max(line_start);
                let end = range.end.min(line_end);
                let newline = range.start <= line_end && range.end > line_end;
                (start < end || newline).then(|| {
                    crate::prompt_editor::display_width(
                        &line[..start.saturating_sub(line_start).min(line.len())],
                    )
                        ..crate::prompt_editor::display_width(
                            &line[..end.saturating_sub(line_start)],
                        ) + usize::from(newline)
                })
            });
            line_start = line_end + 1;
            ComposerLogicalLine {
                text: line[..end].to_owned(),
                truncated: end < line.len(),
                selection: selected_columns,
                markdown_highlights: Vec::new(),
            }
        })
        .collect::<Vec<_>>();
    let document_lines = lines
        .iter()
        .map(|line| prompt_highlighting::DocumentLine {
            text: &line.text,
            truncated: line.truncated,
        })
        .collect::<Vec<_>>();
    let markdown_highlights = prompt_highlighting::document_highlights(&document_lines, None);
    for (line, highlights) in lines.iter_mut().zip(markdown_highlights) {
        line.markdown_highlights = highlights;
    }
    let mut rows = Vec::new();
    let mut cursor_row = 0_usize;
    let mut cursor_column = 0_usize;
    for (logical_row, line) in projection.text().split('\n').enumerate() {
        let first_row = rows.len();
        append_composer_visual_rows(&mut rows, logical_row, line, width);
        let line_columns = crate::prompt_editor::display_width(line);
        let selected_newline_wraps = lines[logical_row].selection.as_ref().is_some_and(|range| {
            range.end > line_columns && rows.last().is_some_and(|row| row.text.width() == width)
        });
        if selected_newline_wraps
            || (logical_row == projection.cursor_row()
                && cursor_needs_continuation_row(&projection, width))
        {
            rows.push(ComposerVisualRow {
                logical_row,
                column_start: line_columns,
                text: String::new(),
            });
        }
        if logical_row != projection.cursor_row() {
            continue;
        }
        let relative = rows[first_row..]
            .iter()
            .rposition(|row| row.column_start <= projection.cursor_column())
            .unwrap_or(0);
        cursor_row = first_row + relative;
        cursor_column = projection
            .cursor_column()
            .saturating_sub(rows[cursor_row].column_start);
    }
    ComposerLayout {
        revision: editor.revision(),
        is_empty: editor.text().is_empty(),
        chips: Vec::new(),
        raw_line_count: editor.line_count(),
        lines,
        rows,
        cursor_row,
        cursor_column,
    }
}

fn styled_composer_line(
    row: &ComposerVisualRow,
    highlights: &[Highlight],
    selection: Option<&std::ops::Range<usize>>,
    width: usize,
    palette: Palette,
) -> Line<'static> {
    let row_start = row.column_start;
    let row_end = row_start.saturating_add(row.text.width());
    let mut spans = Vec::new();
    let mut byte_start = 0;
    for highlight in highlights {
        let start = highlight.columns.start.max(row_start).min(row_end);
        let end = highlight.columns.end.max(start).min(row_end);
        if start == end {
            continue;
        }
        let start_byte = byte_at_local_display_column(&row.text, start.saturating_sub(row_start));
        let end_byte = byte_at_local_display_column(&row.text, end.saturating_sub(row_start));
        if byte_start < start_byte {
            spans.push(Span::raw(row.text[byte_start..start_byte].to_owned()));
        }
        let style = match highlight.kind {
            PromptHighlightKind::Command => palette.semantic_command(),
            PromptHighlightKind::ResolvedPath => palette.semantic_path(true),
            PromptHighlightKind::UnresolvedPath => palette.semantic_path(false),
            PromptHighlightKind::MarkdownHeading => palette.semantic_heading(1),
            PromptHighlightKind::MarkdownListMarker => palette.semantic_list_marker(),
            PromptHighlightKind::MarkdownInlineCodeDelimiter => palette.semantic_code_delimiter(),
            PromptHighlightKind::MarkdownInlineCode => palette.semantic_inline_code(),
            PromptHighlightKind::MarkdownFenceDelimiter => palette.semantic_fence_delimiter(),
            PromptHighlightKind::MarkdownFenceInfo => palette.semantic_fence_info(),
            PromptHighlightKind::MarkdownFenceBody => palette.semantic_fence_body(),
        };
        spans.push(Span::styled(
            row.text[start_byte..end_byte].to_owned(),
            style,
        ));
        byte_start = end_byte;
    }
    if byte_start < row.text.len() {
        spans.push(Span::raw(row.text[byte_start..].to_owned()));
    }
    let Some(selection) = selection else {
        return Line::from(spans);
    };
    let mut selected_spans: Vec<Span<'static>> = Vec::new();
    let mut column = row_start;
    for span in spans {
        for grapheme in span.content.graphemes(true) {
            let end = column + grapheme.width();
            let selected = column < selection.end && end > selection.start;
            let style = if selected {
                span.style.patch(palette.text_selection())
            } else {
                span.style
            };
            if let Some(previous) = selected_spans
                .last_mut()
                .filter(|previous| previous.style == style)
            {
                previous.content.to_mut().push_str(grapheme);
            } else {
                selected_spans.push(Span::styled(grapheme.to_owned(), style));
            }
            column = end;
        }
    }
    // A selected newline needs a visible cell even on an otherwise empty line.
    if column >= selection.start && column < selection.end && column - row_start < width {
        selected_spans.push(Span::styled(" ", palette.text_selection()));
    }
    Line::from(selected_spans)
}

fn byte_at_local_display_column(text: &str, target: usize) -> usize {
    let mut column = 0_usize;
    for (offset, grapheme) in text.grapheme_indices(true) {
        let next = column.saturating_add(grapheme.width());
        if target < next {
            return offset;
        }
        column = next;
    }
    text.len()
}

fn append_composer_visual_rows(
    rows: &mut Vec<ComposerVisualRow>,
    logical_row: usize,
    line: &str,
    width: usize,
) {
    fn push_row(
        rows: &mut Vec<ComposerVisualRow>,
        logical_row: usize,
        column_start: usize,
        text: String,
    ) {
        rows.push(ComposerVisualRow {
            logical_row,
            column_start,
            text,
        });
    }

    let width = width.max(1);
    let mut column_start = 0_usize;
    let mut source_column = 0_usize;
    let mut used = 0_usize;
    let mut text = String::new();
    // Keep whitespace on the preceding visual row so every wrapped row retains
    // exact source display columns for cursor movement, selection, and mouse hits.
    // The tuple is the rendered byte and display-column boundary after that space.
    let mut word_break = None::<(usize, usize)>;
    let mut has_word = false;

    {
        let mut append_piece = |rendered: &str, piece_width: usize, whitespace: bool| {
            while used > 0 && used.saturating_add(piece_width) > width {
                if let Some((byte, columns)) = word_break.filter(|(byte, _)| *byte > 0) {
                    let remainder = text.split_off(byte);
                    push_row(rows, logical_row, column_start, std::mem::take(&mut text));
                    text = remainder;
                    column_start = column_start.saturating_add(columns);
                    used = used.saturating_sub(columns);
                    has_word = !text.is_empty();
                    word_break = None;
                } else {
                    push_row(rows, logical_row, column_start, std::mem::take(&mut text));
                    column_start = column_start.saturating_add(used);
                    used = 0;
                    has_word = false;
                    word_break = None;
                }
            }

            text.push_str(rendered);
            used = used.saturating_add(piece_width);
            if whitespace {
                if has_word {
                    word_break = Some((text.len(), used));
                }
            } else {
                has_word = true;
            }
        };
        for grapheme in line.graphemes(true) {
            let grapheme_width = source_grapheme_display_width(grapheme, source_column);
            if grapheme == "\t" {
                for _ in 0..grapheme_width {
                    append_piece(" ", 1, true);
                }
            } else {
                append_piece(
                    grapheme,
                    grapheme_width,
                    grapheme.chars().all(char::is_whitespace),
                );
            }
            source_column = source_column.saturating_add(grapheme_width);
        }
    }
    push_row(rows, logical_row, column_start, text);
}

pub(crate) struct SourceDisplayColumnWindow {
    pub text: String,
    pub effective_start: usize,
}

pub(crate) fn source_display_column_window(
    line: &str,
    start: usize,
    width: usize,
) -> SourceDisplayColumnWindow {
    if width == 0 {
        return SourceDisplayColumnWindow {
            text: String::new(),
            effective_start: start,
        };
    }
    let mut column = 0_usize;
    let mut visible = String::new();
    let mut effective_start = None;
    let end = start.saturating_add(width);
    for grapheme in line.graphemes(true) {
        let grapheme_width = source_grapheme_display_width(grapheme, column);
        let next_column = column.saturating_add(grapheme_width);
        if column >= end {
            break;
        }
        if next_column > start {
            let grapheme_start = push_source_grapheme_window(
                &mut visible,
                grapheme,
                column,
                next_column,
                start,
                end,
            );
            effective_start = effective_start.or(grapheme_start);
        }
        column = next_column;
    }
    SourceDisplayColumnWindow {
        text: visible,
        effective_start: effective_start.unwrap_or(column),
    }
}

fn source_grapheme_display_width(grapheme: &str, column: usize) -> usize {
    if grapheme == "\t" {
        return COMPOSER_TAB_WIDTH - (column % COMPOSER_TAB_WIDTH);
    }
    grapheme.width()
}

fn push_source_grapheme_window(
    output: &mut String,
    grapheme: &str,
    column: usize,
    next_column: usize,
    start: usize,
    end: usize,
) -> Option<usize> {
    if grapheme == "\t" {
        let visible_start = column.max(start);
        let visible_end = next_column.min(end);
        if visible_start < visible_end {
            output.extend(std::iter::repeat_n(' ', visible_end - visible_start));
            return Some(visible_start);
        }
        return None;
    }
    if column < start || column >= end {
        return None;
    }
    output.push_str(grapheme);
    Some(column)
}

fn join_hints(parts: impl IntoIterator<Item = String>, width: usize) -> String {
    let mut out = String::new();
    for part in parts {
        if part.is_empty() {
            continue;
        }
        let candidate = if out.is_empty() {
            part
        } else {
            format!("{out} · {part}")
        };
        if candidate.width() > width {
            break;
        }
        out = candidate;
    }
    out
}

pub(crate) fn primary_label(bindings: &Bindings, action: KeyAction) -> String {
    let label = bindings.label(action);
    label
        .split(" / ")
        .next()
        .filter(|part| !part.is_empty())
        .unwrap_or("Unbound")
        .to_string()
}

fn centered_welcome_line(line: Line<'static>, width: usize) -> Line<'static> {
    let padding = width.saturating_sub(line.width()) / 2;
    let style = line.style;
    let mut spans = vec![Span::raw(" ".repeat(padding))];
    spans.extend(line.spans);
    Line::from(spans).style(style)
}

/// The welcome card's width, frame included, where the column has room for it.
const WELCOME_CARD_WIDTH: usize = 54;
/// The widest the frameless menu's rows grow on a screen too short for the card.
const WELCOME_MENU_WIDTH: usize = 46;
/// The width of the card's menu rows, and so of the selection band: the longest label and
/// shortcut with their padding, so the band sits under the centred name rather than
/// spanning the frame.
const WELCOME_CARD_MENU_WIDTH: usize = 38;

/// A row of the welcome card's menu: what it opens.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WelcomeAction {
    ConnectProvider,
    ResumeSession,
    BrowseCommands,
    MentionFile,
}

impl WelcomeAction {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::ConnectProvider => "Connect a provider",
            Self::ResumeSession => "Resume a session",
            Self::BrowseCommands => "Browse commands",
            Self::MentionFile => "Mention a project file",
        }
    }

    /// What the row types: the command it runs, or the prefix that opens a picker.
    pub(crate) const fn shortcut(self) -> &'static str {
        match self {
            Self::ConnectProvider => "/connect",
            Self::ResumeSession => "/resume",
            Self::BrowseCommands => "/",
            Self::MentionFile => "@",
        }
    }
}

/// The welcome menu for `state`: connecting a provider comes first while none is set.
pub(crate) fn welcome_actions(state: &UiState) -> Vec<WelcomeAction> {
    let mut actions = Vec::new();
    if state.provider.is_none() {
        actions.push(WelcomeAction::ConnectProvider);
    }
    actions.extend([
        WelcomeAction::ResumeSession,
        WelcomeAction::BrowseCommands,
        WelcomeAction::MentionFile,
    ]);
    actions
}

/// The tips one launch picks from for the line under the welcome card. Each names its key by
/// action, so a rebound key shows its own name and an unbound one leaves its tip out.
const WELCOME_TIPS: [(Option<KeyAction>, &str); 5] = [
    (
        Some(KeyAction::AlternateSubmit),
        "{key} steers a run that's already going",
    ),
    (
        Some(KeyAction::History),
        "{key} searches the prompts you sent before",
    ),
    (
        Some(KeyAction::TogglePanel),
        "{key} shows the session panel",
    ),
    (
        Some(KeyAction::ExternalEditor),
        "{key} writes the draft in your editor",
    ),
    (None, "/model switches the model and its effort"),
];

/// How many tips there are to pick from.
pub(crate) const WELCOME_TIP_COUNT: usize = WELCOME_TIPS.len();

/// Tip `index` under `bindings`, or None when the key it names is unbound.
fn welcome_tip(index: usize, bindings: &Bindings) -> Option<String> {
    let (action, text) = WELCOME_TIPS[index % WELCOME_TIPS.len()];
    match action {
        Some(action) => {
            let key = primary_label(bindings, action);
            (key != "Unbound").then(|| text.replace("{key}", &key))
        }
        None => Some(text.to_owned()),
    }
}

/// What the welcome screen shows besides the session's own state.
#[derive(Clone, Copy, Debug, Default)]
pub struct Welcome {
    pub logo: LogoChoice,
    /// The selected menu row while the menu takes keys; None while it steps back.
    pub selected: Option<usize>,
    /// The launch's tip, by its place among the tips.
    pub tip: Option<usize>,
}

/// The welcome screen's lines, and which of them are menu rows.
struct WelcomePanel {
    lines: Vec<Line<'static>>,
    /// Each menu row's line, with its place in the menu.
    menu: Vec<(usize, usize)>,
}

fn center_welcome_panel(mut panel: Vec<Line<'static>>, height: usize) -> Vec<Line<'static>> {
    let top_padding = height.saturating_sub(panel.len()) / 2;
    let mut lines = vec![Line::default(); top_padding];
    lines.append(&mut panel);
    lines
}

/// `line` padded with spaces to `width` columns, centred.
fn centered_in(line: Line<'static>, width: usize) -> Vec<Span<'static>> {
    let room = width.saturating_sub(line.width());
    let mut spans = vec![Span::raw(" ".repeat(room / 2))];
    spans.extend(line.spans);
    spans.push(Span::raw(" ".repeat(room - room / 2)));
    spans
}

/// A menu row with a right-aligned shortcut. The selected row is bold with a band
/// and a `▸`. Labels dim while the composer holds a draft.
fn welcome_menu_row(
    action: WelcomeAction,
    selected: bool,
    live: bool,
    width: usize,
    palette: Palette,
) -> Vec<Span<'static>> {
    let label = Style::default().fg(if live {
        palette.foreground
    } else {
        palette.muted
    });
    let marker = if selected { "▸ " } else { "  " };
    let gap = width
        .saturating_sub(6 + action.label().width() + action.shortcut().width())
        .max(1);
    let spans = [
        ("  ".to_owned(), Style::default()),
        (marker.to_owned(), Style::default().fg(palette.accent)),
        (action.label().to_owned(), label),
        (" ".repeat(gap), Style::default()),
        (
            action.shortcut().to_owned(),
            Style::default().fg(palette.muted),
        ),
        ("  ".to_owned(), Style::default()),
    ];
    spans
        .into_iter()
        .map(|(text, style)| {
            let style = if selected {
                palette.selected_row(palette.speaker_label())
            } else {
                style
            };
            Span::styled(text, style)
        })
        .collect()
}

/// The welcome card, fitted to `height` rows: a rounded frame around the logo, the name
/// and tagline, and the menu, with the launch's tip centred under it and the whole group
/// centred in the column. A short screen gets a smaller logo, then none, then no tip,
/// then no frame; the menu always stays.
/// None when even the frameless menu does not fit.
#[allow(clippy::too_many_arguments)]
fn welcome_card(
    state: &UiState,
    palette: Palette,
    bindings: &Bindings,
    height: usize,
    width: usize,
    welcome: Welcome,
    entrance: startup_logo::Entrance,
    name: Line<'static>,
) -> Option<WelcomePanel> {
    let actions = welcome_actions(state);
    let card_width = width.min(WELCOME_CARD_WIDTH);
    let inner = card_width.saturating_sub(2);
    let tip = welcome
        .tip
        .and_then(|index| welcome_tip(index, bindings))
        .filter(|tip| tip.width() + 6 <= width);
    // Rows besides the logo: a padding row, the name, the tagline, a blank, the menu,
    // and a padding row; then the frame's two rows, and a blank and the tip under it.
    let body = actions.len() + 5;
    let tip_rows = if tip.is_some() { 2 } else { 0 };
    let logo_room = height.saturating_sub(body + 2 + tip_rows + 1);
    let logo = startup_logo::preview_lines(
        welcome.logo,
        u16::try_from(inner).unwrap_or(u16::MAX),
        u16::try_from(logo_room).unwrap_or(u16::MAX),
        palette,
        palette.is_monochrome(),
        entrance,
    );
    let (framed, tip) = if !logo.is_empty() || body + 2 + tip_rows <= height {
        (true, tip)
    } else if body + 2 <= height {
        (true, None)
    } else if actions.len() + 3 <= height {
        (false, None)
    } else {
        return None;
    };
    let live = welcome.selected.is_some();
    let selected = welcome
        .selected
        .map(|index| index.min(actions.len().saturating_sub(1)));
    let muted = Style::default().fg(palette.muted);
    let tagline = Line::from(Span::styled(EMPTY_TRANSCRIPT_TAGLINE, muted));

    // The card's rows, each `inner` columns wide, and which are menu rows.
    let mut rows: Vec<Vec<Span<'static>>> = Vec::new();
    let mut menu = Vec::new();
    let menu_width = if framed {
        inner.saturating_sub(2).min(WELCOME_CARD_MENU_WIDTH)
    } else {
        width.min(WELCOME_MENU_WIDTH)
    };
    if framed {
        rows.push(centered_in(Line::default(), inner));
        for line in logo {
            rows.push(centered_in(line, inner).into_iter().skip(1).collect());
            let last = rows.last_mut().expect("a logo row was pushed");
            let room = inner.saturating_sub(last.iter().map(Span::width).sum());
            last.push(Span::raw(" ".repeat(room)));
        }
        if rows.len() > 1 {
            rows.push(centered_in(Line::default(), inner));
        }
    }
    let row_width = if framed { inner } else { width };
    rows.push(centered_in(name, row_width));
    rows.push(centered_in(tagline, row_width));
    rows.push(centered_in(Line::default(), row_width));
    for (index, action) in actions.iter().enumerate() {
        let row = welcome_menu_row(*action, selected == Some(index), live, menu_width, palette);
        menu.push((rows.len(), index));
        rows.push(centered_in(Line::from(row), row_width));
    }
    if framed {
        rows.push(centered_in(Line::default(), inner));
    }

    let border = Style::default().fg(palette.card_border());
    let left = " ".repeat(width.saturating_sub(card_width) / 2);
    let mut lines = Vec::new();
    if framed {
        let edge = "─".repeat(inner);
        lines.push(Line::from(vec![
            Span::raw(left.clone()),
            Span::styled(format!("╭{edge}╮"), border),
        ]));
        for row in rows {
            let mut spans = vec![Span::raw(left.clone()), Span::styled("│", border)];
            spans.extend(row);
            spans.push(Span::styled("│", border));
            lines.push(Line::from(spans));
        }
        lines.push(Line::from(vec![
            Span::raw(left),
            Span::styled(format!("╰{edge}╯"), border),
        ]));
        // The frame's top row comes first, so each menu row sits one line lower.
        for (line, _) in &mut menu {
            *line += 1;
        }
    } else {
        lines.extend(rows.into_iter().map(Line::from));
    }
    if let Some(tip) = tip {
        lines.push(Line::default());
        let tip = Line::from(vec![
            Span::styled(
                "Tip",
                Style::default()
                    .fg(palette.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("  {}", sanitize_for_terminal(&tip)), muted),
        ]);
        lines.push(centered_welcome_line(tip, width));
    }
    let top = height.saturating_sub(lines.len()) / 2;
    let mut padded = vec![Line::default(); top];
    padded.extend(lines);
    for (line, _) in &mut menu {
        *line += top;
    }
    Some(WelcomePanel {
        lines: padded,
        menu,
    })
}

#[allow(clippy::too_many_arguments)]
fn welcome_panel(
    state: &UiState,
    connection: &ConnectionInfo,
    palette: Palette,
    bindings: &Bindings,
    height: usize,
    width: usize,
    welcome: Welcome,
    entrance: startup_logo::Entrance,
) -> WelcomePanel {
    let plain = |lines| WelcomePanel {
        lines,
        menu: Vec::new(),
    };
    let muted = Style::default().fg(palette.muted);
    if state.context.loading() {
        let mut lines = vec![Line::styled(
            "Refreshing context… You can keep editing your draft.",
            muted,
        )];
        if height >= 3 {
            if let Some(identity) = header_identity(state) {
                lines.push(Line::default());
                lines.push(Line::styled(sanitize_for_terminal(&identity), muted));
            }
        }
        return plain(lines);
    }
    if !editable(state) {
        return plain(Vec::new());
    }

    let version = sanitize_for_terminal(&connection.backend_version);
    let name_color = startup_logo::name_color(welcome.logo, palette, palette.is_monochrome());
    let name = Line::from(vec![
        Span::styled(
            "Wisp ",
            Style::default().fg(name_color).add_modifier(Modifier::BOLD),
        ),
        Span::styled(version, muted),
    ]);
    if width >= EMPTY_TRANSCRIPT_PANEL_WIDTH {
        if let Some(card) = welcome_card(
            state,
            palette,
            bindings,
            height,
            width,
            welcome,
            entrance,
            name.clone(),
        ) {
            return card;
        }
    }

    let hint = if state.provider.is_none() {
        "/connect to add a provider"
    } else {
        EMPTY_TRANSCRIPT_HINT
    };
    let mut panel = vec![centered_welcome_line(name, width)];
    if height >= 3 && EMPTY_TRANSCRIPT_TAGLINE.width() <= width {
        panel.push(centered_welcome_line(
            Line::styled(EMPTY_TRANSCRIPT_TAGLINE, muted),
            width,
        ));
    }
    if height >= 2 {
        // Only the prompt hint has a shorter form; connection guidance stays whole.
        let hint = if state.provider.is_some() && hint.width() > width {
            "Type a prompt or /"
        } else {
            hint
        };
        panel.push(centered_welcome_line(Line::styled(hint, muted), width));
    }
    plain(center_welcome_panel(panel, height))
}

/// The browse hint, shown once in the footer instead of under every card. It needs a
/// transcript to browse; checking for any entry keeps this O(1) per frame.
fn browse_hint(state: &UiState, bindings: &Bindings) -> String {
    let key = primary_label(bindings, KeyAction::Browse);
    if state.transcript.entries().is_empty() || key == "Unbound" {
        String::new()
    } else {
        format!("{key} browse")
    }
}

#[derive(Clone, Copy)]
enum FooterFocus {
    Composer { menu: bool },
    Decision { prefix_visible: bool },
}

fn footer_hints(state: &UiState, bindings: &Bindings, focus: FooterFocus, width: usize) -> String {
    let parts = footer_hint_parts(state, bindings, focus, Vec::new());
    // Keep denial visible before offering any affirmative choice on its own.
    if decision_pending(state)
        && let Some(index) = parts.iter().position(|p| p == "n deny")
        && parts[..=index].join(HINT_SEPARATOR).width() > width
    {
        let pair = format!("{} · n deny", parts[0]);
        if pair.width() <= width {
            return pair;
        }
        return join_hints([parts[index].clone()], width);
    }
    let hints = join_hints(parts, width);
    if hints.is_empty() && run_in_status_line(state) && !state.cancel_requested && width >= 3 {
        return "Esc".into();
    }
    hints
}

/// The footer's key hints in order. Offered `panel` hints go beside the interrupt
/// key during a run, and last otherwise. With `menu`, the welcome card's menu takes the
/// arrow keys, so its hint leads.
fn footer_hint_parts(
    state: &UiState,
    bindings: &Bindings,
    focus: FooterFocus,
    mut panel: Vec<String>,
) -> Vec<String> {
    let mut parts: Vec<String> = if matches!(state.view_status, ViewStatus::WaitingForApproval) {
        let mut hints = Vec::new();
        if let Some(pending) = &state.pending_approval {
            for choice in approval::choices(pending) {
                if *choice == Choice::SavePrefix
                    && !matches!(
                        focus,
                        FooterFocus::Decision {
                            prefix_visible: true
                        }
                    )
                {
                    continue;
                }
                let (key, label) = choice.shortcut();
                hints.push(format!("{key} {label}"));
            }
        }
        hints.push("Ctrl+G help".into());
        hints
    } else if matches!(state.view_status, ViewStatus::WaitingForTrust) {
        vec!["y trust".into(), "n deny".into(), "Ctrl+G help".into()]
    } else if state.cancel_requested {
        vec!["Ctrl+G help".into()]
    } else if matches!(state.view_status, ViewStatus::Running)
        || state.interaction_status == crate::reducer::InteractionStatus::Compacting
    {
        // The composer's top padding names the keys that follow up or steer.
        let mut parts = vec!["Esc interrupt".into()];
        let background = primary_label(bindings, KeyAction::BackgroundCommand);
        if state.background_processes.foreground_running() && background != "Unbound" {
            parts.push(format!("{background} background"));
        }
        parts.extend(std::mem::take(&mut panel));
        parts.push(browse_hint(state, bindings));
        parts
    } else {
        // Keep the resting conversation clear. Help remains available via Ctrl+G.
        if state.view_status == ViewStatus::Idle
            && !state.transcript.entries().is_empty()
            && !state.configuration_active()
            && !crate::context_view::fill(state).is_some_and(|f| f >= CONTEXT_WARNING_FILL)
        {
            return Vec::new();
        }
        // Help lists the remaining keys, sending included.
        let menu =
            matches!(focus, FooterFocus::Composer { menu: true }).then(|| "↑↓ menu".to_owned());
        let action = if crate::context_view::fill(state).is_some_and(|f| f >= CONTEXT_WARNING_FILL)
        {
            "/context".to_owned()
        } else {
            browse_hint(state, bindings)
        };
        menu.into_iter()
            .chain(["Ctrl+G help".into(), action])
            .collect()
    };
    parts.extend(panel);
    parts
}

/// Status text for history navigation when the jump control is not already visible.
fn scroll_marker(
    state: &UiState,
    viewport: &TranscriptViewport,
    jump_painted: bool,
) -> Option<&'static str> {
    if state.history.tail_evicted && viewport.follows_tail() {
        Some("more ↓")
    } else if !jump_painted && viewport.has_unseen_output() {
        Some("new ↓")
    } else if !jump_painted && !viewport.follows_tail() {
        Some("scrolled")
    } else {
        None
    }
}

/// Choose complete contextual hints for the remaining cells.
fn footer_keys(
    state: &UiState,
    bindings: &Bindings,
    focus: FooterFocus,
    docked: bool,
    room: usize,
    palette: Palette,
) -> Vec<Span<'static>> {
    let hints = footer_hints(state, bindings, focus, room);
    if hints.is_empty() {
        return Vec::new();
    }
    let hints = if decision_pending(state) {
        hints
    } else {
        with_panel_hints(state, bindings, focus, docked, room).unwrap_or(hints)
    };
    let mut spans = keycap_hints_separated(&hints, HINT_SEPARATOR, palette).spans;
    for span in &mut spans {
        span.style = Style::default().fg(palette.muted).patch(span.style);
    }
    spans
}

/// Offer at most one navigation key. On a docked, populated Session panel
/// the tree is more useful than the key for hiding the panel.
fn with_panel_hints(
    state: &UiState,
    bindings: &Bindings,
    focus: FooterFocus,
    panel_docked: bool,
    room: usize,
) -> Option<String> {
    if !panel_docked && room < 72 && !state.transcript.entries().is_empty() {
        return None;
    }
    let (action, label) = if panel_docked && state.context.stats.is_some() {
        (KeyAction::SessionTree, "tree")
    } else {
        (KeyAction::TogglePanel, "panel")
    };
    let key = primary_label(bindings, action);
    if key == "Unbound" {
        return None;
    }
    let parts = footer_hint_parts(state, bindings, focus, vec![format!("{key} {label}")]);
    let hints = join_hints(
        parts.into_iter().filter(|s| !s.is_empty()).take(3),
        usize::MAX,
    );
    (hints.width() + 3 <= room).then_some(hints)
}

/// A footer notice and how long it has been on screen, which paces its ticker.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FooterNotice<'a> {
    pub text: &'a str,
    pub shown_for: std::time::Duration,
}

/// Milliseconds the notice ticker takes to move one column.
const NOTICE_TICKER_STEP_MS: u128 = 125;
/// Steps the ticker holds with the notice's start at the left edge, so each lap can be
/// read from the beginning.
const NOTICE_TICKER_PAUSE_STEPS: u128 = 16;
/// Blank columns between the notice's end and its next lap entering from the right.
const NOTICE_TICKER_GAP: usize = 6;
/// How long a footer notice that fits its row stays before it is dismissed.
const NOTICE_LIFETIME: std::time::Duration = std::time::Duration::from_secs(8);

/// Ticker steps in one lap of `text`: the hold at its start, then every column of the
/// notice and the gap after it.
fn notice_lap_steps(text: &str) -> u128 {
    NOTICE_TICKER_PAUSE_STEPS + (text.width() + NOTICE_TICKER_GAP) as u128
}

/// How long a footer notice stays on screen before it is dismissed. A notice too
/// long for its row, which `scrolls`, stays for one lap of its ticker when that is
/// longer, so its end can be read before it goes.
pub(crate) fn notice_lifetime(text: &str, scrolls: bool) -> std::time::Duration {
    if !scrolls {
        return NOTICE_LIFETIME;
    }
    let lap_ms = notice_lap_steps(text).saturating_mul(NOTICE_TICKER_STEP_MS);
    NOTICE_LIFETIME.max(std::time::Duration::from_millis(
        u64::try_from(lap_ms).unwrap_or(u64::MAX),
    ))
}

/// The `room` columns of a notice too long for them, after it has been shown for
/// `shown_for`. The notice holds at its start, scrolls left one column per step until
/// its end has passed, and enters again from the right after a short gap.
fn notice_ticker_window(text: &str, room: usize, shown_for: std::time::Duration) -> String {
    let step = (shown_for.as_millis() / NOTICE_TICKER_STEP_MS) % notice_lap_steps(text);
    let offset = usize::try_from(step.saturating_sub(NOTICE_TICKER_PAUSE_STEPS))
        .expect("the offset is below one lap's width");
    // Two laps cover the window: the offset stays within the first, and `room` is
    // narrower than the notice.
    let gap = " ".repeat(NOTICE_TICKER_GAP);
    let end = offset + room;
    let mut window = String::new();
    let mut column = 0;
    // Step by grapheme so an emoji sequence moves as the one glyph `width` counts.
    for grapheme in [text, &gap, text].concat().graphemes(true) {
        if column >= end {
            break;
        }
        let next = column + grapheme.width();
        if column >= offset && next <= end {
            window.push_str(grapheme);
        } else if next > offset {
            // A wide glyph cut by either edge leaves blanks for its visible half.
            window.push_str(&" ".repeat(next.min(end) - column.max(offset)));
        }
        column = next;
    }
    window
}

/// The context meter turns to the warning colour from this fill, and error from
/// [`CONTEXT_CRITICAL_FILL`].
pub(crate) const CONTEXT_WARNING_FILL: f64 = 0.7;
pub(crate) const CONTEXT_CRITICAL_FILL: f64 = 0.9;

pub(crate) fn context_fill_color(fill: Option<f64>, palette: Palette) -> Color {
    match fill {
        Some(fill) if fill >= CONTEXT_CRITICAL_FILL => palette.error,
        Some(fill) if fill >= CONTEXT_WARNING_FILL => palette.warning,
        _ => palette.muted,
    }
}

/// Style joined `key action` hints with each key as a keycap. Keys never contain
/// spaces, so the first space ends the key; widths match the plain string.
pub(crate) fn keycap_hints(hints: &str, palette: Palette) -> Line<'static> {
    keycap_hints_separated(hints, " · ", palette)
}

/// The footer's divider between key hints, and between its status and the hints, so
/// the keys read apart from the ` · `-joined status. It is as wide as ` · `, so the
/// footer fits the same hints as before.
const HINT_SEPARATOR: &str = " │ ";

/// [`keycap_hints`] with each ` · ` between hints drawn as `separator` instead.
fn keycap_hints_separated(hints: &str, separator: &'static str, palette: Palette) -> Line<'static> {
    let mut spans = Vec::new();
    for (index, hint) in hints.split(" · ").enumerate() {
        if index > 0 {
            spans.push(Span::raw(separator));
        }
        match hint.split_once(' ') {
            Some((key, action)) => {
                spans.push(Span::styled(key.to_owned(), palette.keycap()));
                spans.push(Span::raw(format!(" {action}")));
            }
            None => spans.push(Span::raw(hint.to_owned())),
        }
    }
    Line::from(spans)
}

fn editable(state: &UiState) -> bool {
    state.editor_editable()
}

struct DecisionChoice {
    key: &'static str,
    /// Only a fully displayed approval action can be clicked.
    action: Option<Choice>,
    label: String,
    description: Option<&'static str>,
}

/// What a pending decision shows, before it is fitted to the panel's height.
struct DecisionPanel {
    title: String,
    tag: Option<String>,
    explanation: Vec<String>,
    detail: DecisionDetail,
    choices: Vec<DecisionChoice>,
    footnote: Option<&'static str>,
    /// False when the panel cannot show what confirming would do; it is then
    /// drawn but never armed.
    confirmable: bool,
}

enum DecisionDetail {
    /// Wrapped over as many rows as fit; the last kept row ends in `…` when cut.
    Wrapped(String),
    /// Styled preview lines (diff preview for edit/write or highlighted shell command).
    Rich(Vec<Line<'static>>),
    /// Shown whole or not at all, one row group per line: what a confirmation
    /// confirms. When it does not fit, a hint replaces it and the panel cannot
    /// be confirmed (see [`decision_panel_complete`]).
    Complete(String),
    /// One row that keeps the end of the text, for paths.
    Tail(String),
}

fn decision_panel(state: &UiState, width: usize, palette: Palette) -> Option<DecisionPanel> {
    match state.view_status {
        ViewStatus::WaitingForApproval => Some(approval_panel(state, width, palette)),
        ViewStatus::WaitingForTrust => Some(trust_panel(state)),
        _ => None,
    }
}

/// A pending exit or skipped-response warning, which replaces a decision's choices.
fn decision_alert(notice: Option<&str>) -> Option<&str> {
    notice.filter(|notice| {
        notice.contains("Skipped approval response") || notice.contains("again exits")
    })
}

/// Whether the pending decision is shown in full at the terminal size `area`.
///
/// Only a [`DecisionDetail::Complete`] detail can be incomplete: a confirmation
/// must not be accepted while part of what it confirms is hidden. This repeats
/// [`render_interactive`]'s and [`render_decision_panel`]'s layout.
pub(crate) fn decision_panel_complete(state: &UiState, area: Rect, notice: Option<&str>) -> bool {
    if !decision_context_visible(area) {
        return false;
    }
    // An alert takes the choices' place and can push the details out of view.
    if decision_alert(notice).is_some() {
        return !matches!(
            decision_panel(
                state,
                decision_panel_width(conversation_surface(area)),
                Palette::default(),
            ),
            Some(DecisionPanel {
                detail: DecisionDetail::Complete(_),
                ..
            })
        );
    }
    let surface = conversation_surface(area);
    let panel_area = if surface.height < DECISION_PANEL_SHARED_MIN_HEIGHT {
        surface
    } else {
        Rect {
            height: decision_panel_height(state, surface),
            ..surface
        }
    };
    let width = decision_panel_width(panel_area);
    let Some(panel) = decision_panel(state, width, Palette::default()) else {
        return true;
    };
    decision_details_fit(&panel, panel_area)
}

fn decision_details_fit(panel: &DecisionPanel, panel_area: Rect) -> bool {
    if !panel.confirmable {
        return false;
    }
    let DecisionDetail::Complete(content) = &panel.detail else {
        return true;
    };
    let width = decision_panel_width(panel_area);
    // The title names what is confirmed (the server), so it must not be cut.
    let tag_width = panel.tag.as_ref().map_or(0, |tag| tag.width() + 3);
    if bounded_decision_preview(&panel.title).width() > width.saturating_sub(tag_width + 2) {
        return false;
    }
    let inner_height = usize::from(panel_area.height.saturating_sub(2));
    // Details, the separator, then every choice.
    complete_detail_rows(content, width).len() + 1 + panel.choices.len() <= inner_height
}

fn approval_panel(state: &UiState, width: usize, palette: Palette) -> DecisionPanel {
    let Some(pending) = state.pending_approval.as_ref() else {
        return DecisionPanel {
            title: "Allow tool?".into(),
            tag: None,
            explanation: vec![],
            detail: DecisionDetail::Wrapped("Tool details unavailable · args: unavailable".into()),
            choices: Vec::new(),
            footnote: None,
            confirmable: false,
        };
    };
    if !pending.grants_allowed {
        return confirmation_panel(pending, width);
    }
    let name = bounded_decision_preview(&pending.name);
    let (title, detail) = approval_preview(pending, &name, width, palette);
    let (title, tag) = if pending.outside_sandbox {
        if width >= 31 {
            (title, "Outside sandbox".into())
        } else {
            ("Run bash?".into(), "No sandbox".into())
        }
    } else {
        (title, bounded_decision_preview(&pending.safety))
    };
    DecisionPanel {
        title,
        tag: Some(tag),
        explanation: approval::explanation(pending),
        detail,
        choices: approval_choices(pending, width),
        footnote: None,
        confirmable: true,
    }
}

/// Build an inline syntax-highlighted diff preview for `edit` approvals, a numbered
/// syntax-highlighted content preview for `write` approvals (without claiming a known
/// before-state), or a syntax-highlighted wrapped command preview for `bash`.
fn approval_preview(
    pending: &crate::reducer::PendingApproval,
    display_name: &str,
    width: usize,
    palette: Palette,
) -> (String, DecisionDetail) {
    match &pending.detail_source {
        crate::tool_detail::ToolDetailSource::Edit(source) => {
            let presentation = crate::tool_detail::build_tool_detail(
                &pending.detail_source,
                crate::tool_detail::DetailResult {
                    output: "",
                    before_text: None,
                    edit_locations: &[],
                    created: false,
                    summary: None,
                    truncated: false,
                    projection_cut_mid_line: false,
                    projection_omitted_bytes: 0,
                    projection_omitted_rows: 0,
                },
            );
            if let DetailAvailability::LiveRetained(detail) = presentation {
                let preview = crate::diff_card::preview(
                    &detail,
                    crate::diff_card::Preview::Bounded { click_hints: false },
                );
                let lines = styled_diff_preview_lines(&preview, width, palette);
                if !lines.is_empty() {
                    let short_path = tail_row(
                        &source.path,
                        width.saturating_sub(display_name.width() + 14).max(12),
                    );
                    return (
                        format!("Allow {display_name} on {short_path}?"),
                        DecisionDetail::Rich(lines),
                    );
                }
            }
        }
        crate::tool_detail::ToolDetailSource::Write(source) => {
            let lines =
                styled_write_preview_lines(&source.path, &source.after.text, width, palette);
            let short_path = tail_row(
                &source.path,
                width.saturating_sub(display_name.width() + 14).max(12),
            );
            return (
                format!("Allow {display_name} on {short_path}?"),
                DecisionDetail::Rich(lines),
            );
        }
        _ => {}
    }
    if pending.name == SHELL_TOOL_NAME {
        let text = approval_detail(&pending.name, &pending.arguments);
        let lines = styled_bash_preview_lines(&text, width, palette);
        return (
            format!("Allow {display_name}?"),
            DecisionDetail::Rich(lines),
        );
    }
    (
        format!("Allow {display_name}?"),
        DecisionDetail::Wrapped(approval_detail(&pending.name, &pending.arguments)),
    )
}

/// Preview proposed `write` content with line numbers and syntax highlighting, without
/// claiming a known before-state before the tool executes.
fn styled_write_preview_lines(
    path: &str,
    content: &str,
    width: usize,
    palette: Palette,
) -> Vec<Line<'static>> {
    if content.is_empty() {
        return vec![Line::styled(
            decision_row("(empty file)", width),
            Style::default().fg(palette.muted),
        )];
    }
    let raw_lines: Vec<&str> = content
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    let total = raw_lines.len();
    let language = crate::syntax::language_for_path(path);
    let shown_count = total.min(DECISION_PREVIEW_MAX_ROWS);
    let highlighted = crate::syntax::highlight_lines(&language, &raw_lines[..shown_count]);
    let base = Style::default().fg(palette.foreground);
    let gutter_style = Style::default().fg(palette.muted);
    let num_width = shown_count.to_string().len().max(2);
    let mut lines = Vec::with_capacity(shown_count + usize::from(total > shown_count));
    for (index, raw_line) in raw_lines.iter().take(shown_count).enumerate() {
        let prefix = format!("{:>num_width$} │ ", index + 1);
        let prefix_w = prefix.width();
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut used = 0_usize;
        if width > prefix_w + 4 {
            spans.push(Span::styled(prefix, gutter_style));
            used = prefix_w;
        }
        let safe_line = sanitize_for_terminal(raw_line);
        let safe_offsets = safe_line == *raw_line;
        let tokens = highlighted
            .as_ref()
            .and_then(|per_line| per_line.get(index))
            .map_or(&[][..], Vec::as_slice);
        let mut clipped = false;
        for (rel, grapheme) in safe_line.grapheme_indices(true) {
            let gw = grapheme.width();
            if used + gw > width
                || (width > 1 && used + gw == width && rel + grapheme.len() < safe_line.len())
            {
                clipped = true;
                break;
            }
            let class = if safe_offsets {
                tokens
                    .iter()
                    .find(|token| token.range.contains(&rel))
                    .map_or(SyntaxClass::Plain, |token| token.class)
            } else {
                SyntaxClass::Plain
            };
            let mut style = palette.syntax(base, class);
            if class == SyntaxClass::Comment {
                style = style.add_modifier(Modifier::ITALIC);
            } else if class == SyntaxClass::Keyword {
                style = style.add_modifier(Modifier::BOLD);
            }
            if let Some(last) = spans.last_mut().filter(|span| span.style == style) {
                last.content.to_mut().push_str(grapheme);
            } else {
                spans.push(Span::styled(grapheme.to_owned(), style));
            }
            used += gw;
        }
        if clipped && width > 0 {
            spans.push(Span::styled("…", base));
        }
        lines.push(Line::from(spans));
    }
    if total > shown_count {
        let hidden = total - shown_count;
        lines.push(Line::styled(
            decision_row(
                &format!("▸ {hidden} more line{}", if hidden == 1 { "" } else { "s" }),
                width,
            ),
            gutter_style,
        ));
    }
    lines
}

fn styled_diff_preview_lines(
    preview: &crate::diff_card::DiffCardPreview,
    width: usize,
    palette: Palette,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut line_start = 0_usize;
    for raw_line in preview.text.split('\n') {
        let line_end = line_start + raw_line.len();
        let tone = preview
            .tones
            .iter()
            .find(|(range, _, _)| range.start <= line_start && line_start < range.end)
            .map_or(TranscriptRowTone::Default, |(_, tone, _)| *tone);
        let base = match tone {
            TranscriptRowTone::DiffAddition => palette.diff_line(false),
            TranscriptRowTone::DiffDeletion => palette.diff_line(true),
            TranscriptRowTone::Warning => Style::default().fg(palette.warning),
            TranscriptRowTone::Muted => Style::default().fg(palette.muted),
            _ => Style::default().fg(palette.foreground),
        };
        let safe_line = sanitize_for_terminal(raw_line);
        let safe_offsets = safe_line == raw_line;
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut used = 0_usize;
        let mut clipped = false;
        for (rel, grapheme) in safe_line.grapheme_indices(true) {
            let gw = grapheme.width();
            if used + gw > width.saturating_sub(1) && used + gw > width {
                clipped = true;
                break;
            }
            if width > 1 && used + gw == width && rel + grapheme.len() < safe_line.len() {
                clipped = true;
                break;
            }
            let pos = line_start + rel;
            let style = if !safe_offsets {
                base
            } else if preview.gutters.iter().any(|range| range.contains(&pos)) {
                let sign_fg = if base.bg == Some(palette.deletion_background) {
                    palette.error
                } else if base.bg == Some(palette.addition_background) {
                    palette.success
                } else {
                    palette.muted
                };
                palette.syntax(base.fg(sign_fg), SyntaxClass::Plain)
            } else {
                let class = preview
                    .syntax
                    .iter()
                    .find(|token| token.range.contains(&pos))
                    .map_or(SyntaxClass::Plain, |token| token.class);
                let mut styled = palette.syntax(base, class);
                if class == SyntaxClass::Comment {
                    styled = styled.add_modifier(Modifier::ITALIC);
                } else if class == SyntaxClass::Keyword {
                    styled = styled.add_modifier(Modifier::BOLD);
                }
                if preview.emphasis.iter().any(|range| range.contains(&pos)) {
                    styled = palette.diff_change(styled);
                }
                styled
            };
            if let Some(last) = spans.last_mut().filter(|span| span.style == style) {
                last.content.to_mut().push_str(grapheme);
            } else {
                spans.push(Span::styled(grapheme.to_owned(), style));
            }
            used += gw;
        }
        if clipped && width > 0 {
            spans.push(Span::styled("…", base));
            used += 1;
        }
        if matches!(
            tone,
            TranscriptRowTone::DiffAddition | TranscriptRowTone::DiffDeletion
        ) && width > used
        {
            spans.push(Span::styled(" ".repeat(width - used), base));
        }
        lines.push(Line::from(spans));
        line_start = line_end + 1;
    }
    lines
}

fn styled_bash_preview_lines(text: &str, width: usize, palette: Palette) -> Vec<Line<'static>> {
    let wrapped = wrapped_decision_rows(text, width, DECISION_PREVIEW_MAX_ROWS);
    let raw_lines: Vec<&str> = wrapped
        .iter()
        .enumerate()
        .map(|(index, line)| {
            if index == 0 {
                line.strip_prefix("$ ").unwrap_or(line.as_str())
            } else {
                line.as_str()
            }
        })
        .collect();
    let highlighted = crate::syntax::highlight_lines("bash", &raw_lines);
    let base = Style::default().fg(palette.foreground);
    wrapped
        .into_iter()
        .enumerate()
        .map(|(index, row)| {
            let mut spans: Vec<Span<'static>> = Vec::new();
            let content = if index == 0 && row.starts_with("$ ") {
                spans.push(Span::styled(
                    "$ ",
                    Style::default()
                        .fg(palette.primary)
                        .add_modifier(Modifier::BOLD),
                ));
                &row[2..]
            } else {
                row.as_str()
            };
            let tokens = highlighted
                .as_ref()
                .and_then(|lines| lines.get(index))
                .map_or(&[][..], Vec::as_slice);
            for (pos, grapheme) in content.grapheme_indices(true) {
                let class = tokens
                    .iter()
                    .find(|token| token.range.contains(&pos))
                    .map_or(SyntaxClass::Plain, |token| token.class);
                let mut style = palette.syntax(base, class);
                if class == SyntaxClass::Comment {
                    style = style.add_modifier(Modifier::ITALIC);
                } else if class == SyntaxClass::Keyword {
                    style = style.add_modifier(Modifier::BOLD);
                }
                if let Some(last) = spans.last_mut().filter(|span| span.style == style) {
                    last.content.to_mut().push_str(grapheme);
                } else {
                    spans.push(Span::styled(grapheme.to_owned(), style));
                }
            }
            Line::from(spans)
        })
        .collect()
}

/// A mandatory confirmation is shown whole or not armed at all.
fn confirmation_panel(pending: &crate::reducer::PendingApproval, width: usize) -> DecisionPanel {
    let unshowable = |title: String| DecisionPanel {
        title,
        tag: Some("confirm".into()),
        explanation: vec![],
        detail: DecisionDetail::Complete(
            "This proposal cannot be shown in full, so it cannot be confirmed. Deny it.".into(),
        ),
        choices: approval_choices(pending, width),
        footnote: None,
        confirmable: false,
    };
    let Some(arguments) = pending.arguments.as_object() else {
        return unshowable("Proposal unavailable".into());
    };
    let text = |key: &str| arguments.get(key).and_then(serde_json::Value::as_str);
    // Every listed field must have the shape the backend applies; anything else
    // could mean the panel shows less than what confirming would save.
    let strings = |key: &str| -> Option<Vec<String>> {
        match arguments.get(key) {
            None => Some(Vec::new()),
            Some(value) => value
                .as_array()?
                .iter()
                .map(|item| item.as_str().map(str::to_owned))
                .collect(),
        }
    };
    let Some(server) = text("name").map(bounded_decision_preview) else {
        return unshowable("Proposal unavailable".into());
    };
    // A field the panel does not show could still be saved; refuse it.
    let known: &[&str] = match pending.name.as_str() {
        "propose_mcp_server" => &[
            "name",
            "command",
            "args",
            "url",
            "env_from",
            "headers_from",
            "replace",
        ],
        "propose_mcp_server_change" => &["name", "action"],
        _ => &[],
    };
    if arguments.keys().any(|key| !known.contains(&key.as_str())) {
        return unshowable(match pending.name.as_str() {
            "propose_mcp_server" => format!("Add MCP server {server}?"),
            "propose_mcp_server_change" => format!("Change MCP server {server}?"),
            name => format!("Confirm {}?", bounded_decision_preview(name)),
        });
    }
    let (title, detail) = match pending.name.as_str() {
        "propose_mcp_server" => {
            let (Some(args), Some(forwarded)) = (strings("args"), strings("env_from")) else {
                return unshowable(format!("Add MCP server {server}?"));
            };
            let headers: Vec<(String, String)> = match arguments.get("headers_from") {
                None => Vec::new(),
                Some(serde_json::Value::Object(headers)) => {
                    let mut parsed = Vec::new();
                    for (header, template) in headers {
                        let Some((_scheme, variable)) = template
                            .as_str()
                            .and_then(crate::mcp_manager::parse_header_template)
                        else {
                            return unshowable(format!("Add MCP server {server}?"));
                        };
                        parsed.push((header.clone(), variable.to_owned()));
                    }
                    parsed
                }
                Some(_) => return unshowable(format!("Add MCP server {server}?")),
            };
            let mut rows = Vec::new();
            match (text("command"), text("url")) {
                (Some(command), None) => rows.push(format!(
                    "runs: {}",
                    crate::mcp_manager::shell_display(command, &args)
                )),
                (None, Some(url)) if args.is_empty() => rows.push(format!("connects to: {url}")),
                _ => return unshowable(format!("Add MCP server {server}?")),
            }
            if !forwarded.is_empty() {
                rows.push(format!(
                    "forwards from your environment: {}",
                    forwarded.join(", ")
                ));
            }
            match (text("url"), headers.is_empty()) {
                (_, true) => {}
                (Some(url), false) => {
                    let host = crate::mcp_manager::url_host(url);
                    rows.extend(headers.iter().map(|(header, variable)| {
                        crate::mcp_manager::header_forward_row(header, variable, host)
                    }));
                }
                // Headers on a command server would not be shown as sent anywhere.
                (None, false) => return unshowable(format!("Add MCP server {server}?")),
            }
            match arguments.get("replace") {
                None | Some(serde_json::Value::Bool(false)) => {}
                Some(serde_json::Value::Bool(true)) => rows.push(format!(
                    "replaces the server saved as {server}, dropping its saved values and settings"
                )),
                Some(_) => return unshowable(format!("Add MCP server {server}?")),
            }
            if text("command").is_some() {
                rows.push("Wisp runs this command every time it starts.".into());
            }
            (format!("Add MCP server {server}?"), rows.join("\n"))
        }
        "propose_mcp_server_change" => match text("action") {
            Some("remove") => (
                format!("Remove MCP server {server}?"),
                format!("Deletes the saved server {server}, including saved values, and stops it."),
            ),
            Some("disable") => (
                format!("Disable MCP server {server}?"),
                format!("Stops {server}; its settings are kept."),
            ),
            _ => return unshowable(format!("Change MCP server {server}?")),
        },
        name => return unshowable(format!("Confirm {}?", bounded_decision_preview(name))),
    };
    DecisionPanel {
        title,
        tag: Some("confirm".into()),
        explanation: vec![],
        detail: DecisionDetail::Complete(detail),
        choices: approval_choices(pending, width),
        footnote: Some("Wisp asks every time; no grants apply."),
        confirmable: true,
    }
}

fn approval_choices(
    pending: &crate::reducer::PendingApproval,
    width: usize,
) -> Vec<DecisionChoice> {
    // Reserve the selection marker, digit and gap. A saved rule must name the
    // exact prefix, even on a short screen where descriptions disappear.
    let room = width.saturating_sub(5);
    approval::choices(pending)
        .iter()
        .enumerate()
        .map(|(index, &choice)| {
            let mut action = Some(choice);
            let (label, description) = match choice {
                Choice::Once => ("Allow once".into(), "Run only this tool call."),
                Choice::Confirm => (
                    "Confirm".into(),
                    "Apply this change once; Wisp asks again next time.",
                ),
                Choice::ToolSession => {
                    let label = format!(
                        "Allow {} for this session",
                        bounded_decision_preview(&pending.name)
                    );
                    let label = if label.width() <= room {
                        label
                    } else {
                        "Allow for session".into()
                    };
                    (
                        label,
                        "Allow all calls to this tool until the session ends.",
                    )
                }
                Choice::SavePrefix => {
                    let prefix = pending.command_prefix.as_deref().expect("prefix choice");
                    if prefix.width() + "Always allow `` (saved)".width() <= room {
                        (
                            format!("Always allow `{prefix}` (saved)"),
                            "Project rule: other arguments run outside the sandbox even in Ask.",
                        )
                    } else if prefix.width() + "Save ``".width() <= room {
                        (format!("Save `{prefix}`"), "Project rule, no sandbox.")
                    } else {
                        action = None;
                        (
                            "Widen to save rule".into(),
                            "The full prefix must be visible.",
                        )
                    }
                }
                Choice::Deny if !pending.grants_allowed => {
                    ("Deny".into(), "Cancel without changing saved servers.")
                }
                Choice::Deny => ("Deny".into(), "Block this tool call and tell the model."),
            };
            DecisionChoice {
                key: approval::digit(index),
                action,
                label,
                description: Some(description),
            }
        })
        .collect()
}

/// The built-in shell tool (`src/wisp/tools/shell/tool.py`). Other tools may take a
/// `command` argument without running a shell, e.g. MCP tools with arbitrary schemas.
const SHELL_TOOL_NAME: &str = "bash";

/// Preview the shell command and extra arguments. The working directory has
/// its own row. Other tools show a bounded preview of the argument object.
fn approval_detail(name: &str, arguments: &serde_json::Value) -> String {
    let command = (name == SHELL_TOOL_NAME)
        .then(|| arguments.as_object())
        .flatten()
        .and_then(|object| object.get("command"))
        .and_then(serde_json::Value::as_str);
    let Some(command) = command else {
        return format!("args: {}", bounded_json_preview(arguments));
    };
    let mut rest = arguments.as_object().cloned().unwrap_or_default();
    rest.remove("command");
    if rest.get("cwd").is_some_and(serde_json::Value::is_string) {
        rest.remove("cwd");
    }
    if rest.is_empty() {
        format!("$ {command}")
    } else {
        format!(
            "$ {command} · args: {}",
            bounded_json_preview(&serde_json::Value::Object(rest))
        )
    }
}

fn trust_panel(state: &UiState) -> DecisionPanel {
    let path = state
        .pending_trust_project_path
        .as_deref()
        .map(bounded_decision_tail_preview)
        .unwrap_or_else(|| "unknown project".into());
    DecisionPanel {
        title: "Trust this project?".into(),
        tag: None,
        explanation: vec![],
        detail: DecisionDetail::Tail(path),
        choices: vec![
            DecisionChoice {
                key: "y",
                action: None,
                label: "Trust project".into(),
                description: Some("Allow project instructions, skills, and tools here."),
            },
            DecisionChoice {
                key: "n",
                action: None,
                label: "Deny".into(),
                description: Some("Stay untrusted; block project instructions and tools."),
            },
        ],
        footnote: None,
        confirmable: true,
    }
}

/// Split sanitized text into rows of at most `width` columns, keeping at most
/// `max_rows` and marking a cut with `…`.
fn wrapped_decision_rows(content: &str, width: usize, max_rows: usize) -> Vec<String> {
    let safe = bounded_decision_preview(content);
    if width == 0 || max_rows == 0 {
        return Vec::new();
    }
    let mut rows = vec![String::new()];
    let mut row_width = 0;
    for grapheme in safe.graphemes(true) {
        let grapheme_width = grapheme.width();
        if row_width + grapheme_width > width {
            rows.push(String::new());
            row_width = 0;
        }
        rows.last_mut().expect("one row").push_str(grapheme);
        row_width += grapheme_width;
    }
    if rows.len() > max_rows {
        rows.truncate(max_rows);
        let last = rows.last_mut().expect("kept row");
        *last = decision_row(&format!("{last}…"), width);
    }
    rows
}

/// Every row of a [`DecisionDetail::Complete`] detail, sanitized and unbounded.
fn complete_detail_rows(content: &str, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    for line in sanitize_for_terminal(content).split('\n') {
        let mut row = String::new();
        let mut row_width = 0;
        for grapheme in line.graphemes(true) {
            let grapheme_width = grapheme.width();
            if row_width + grapheme_width > width && row_width > 0 {
                rows.push(std::mem::take(&mut row));
                row_width = 0;
            }
            row.push_str(grapheme);
            row_width += grapheme_width;
        }
        rows.push(row);
    }
    rows
}

const COMPLETE_DETAIL_HINT: &str = "Make the terminal larger to see everything before confirming.";

fn decision_detail_lines(
    detail: &DecisionDetail,
    width: usize,
    max_rows: usize,
    palette: Palette,
) -> Vec<Line<'static>> {
    match detail {
        DecisionDetail::Rich(lines) => {
            if lines.len() <= max_rows || max_rows == 0 {
                return lines.iter().take(max_rows).cloned().collect();
            }
            if max_rows == 1 {
                return vec![Line::raw(decision_row(&format!("{}…", lines[0]), width))];
            }
            let keep = max_rows.saturating_sub(1);
            let hidden = lines.len() - keep;
            let mut shown: Vec<Line<'static>> = lines.iter().take(keep).cloned().collect();
            shown.push(Line::styled(
                decision_row(
                    &format!(
                        "▸ {hidden} more preview line{}",
                        if hidden == 1 { "" } else { "s" }
                    ),
                    width,
                ),
                Style::default().fg(palette.muted),
            ));
            shown
        }
        DecisionDetail::Complete(content) => {
            let rows = complete_detail_rows(content, width);
            let rows = if rows.len() <= max_rows {
                rows
            } else {
                wrapped_decision_rows(COMPLETE_DETAIL_HINT, width, max_rows)
            };
            rows.into_iter().map(Line::from).collect()
        }
        DecisionDetail::Wrapped(content) => wrapped_decision_rows(content, width, max_rows)
            .into_iter()
            .map(Line::from)
            .collect(),
        DecisionDetail::Tail(content) => vec![Line::from(decision_tail_row(content, width))],
    }
}

/// Columns inside the panel's borders and padding.
fn decision_panel_width(area: Rect) -> usize {
    usize::from(area.width.saturating_sub(4)).max(1)
}

/// The panel's preferred height: borders, every detail row, a separator, the
/// choices with their descriptions, and the footnote with its gap.
fn decision_panel_height(state: &UiState, area: Rect) -> u16 {
    let width = decision_panel_width(area);
    let Some(panel) = decision_panel(state, width, Palette::default()) else {
        return 0;
    };
    let details = match &panel.detail {
        DecisionDetail::Complete(content) => complete_detail_rows(content, width).len(),
        DecisionDetail::Rich(lines) => lines.len().min(DECISION_PREVIEW_MAX_ROWS),
        detail => {
            decision_detail_lines(detail, width, DECISION_DETAIL_MAX_ROWS, Palette::default()).len()
        }
    };
    let description_rows = panel
        .choices
        .iter()
        .filter(|choice| choice.description.is_some())
        .count();
    let footnote = if panel.footnote.is_some() { 2 } else { 0 };
    let preferred = 2
        + details
        + panel.explanation.len()
        + 1
        + panel.choices.len()
        + description_rows
        + footnote;
    u16::try_from(preferred)
        .unwrap_or(u16::MAX)
        .min(area.height.saturating_sub(DECISION_PANEL_RESERVED_ROWS))
}

pub(crate) fn choice_line(
    key: &str,
    label: &str,
    selected: bool,
    width: usize,
    palette: Palette,
) -> Line<'static> {
    choice_line_with_suffix(key, label, None, selected, width, palette)
}

pub(crate) fn choice_line_with_suffix(
    key: &str,
    label: &str,
    suffix: Option<&str>,
    selected: bool,
    width: usize,
    palette: Palette,
) -> Line<'static> {
    let suffix_text = suffix.unwrap_or_default();
    let suffix_w = suffix_text.width();
    let label = decision_row(label, width.saturating_sub(key.width() + 4 + suffix_w));
    // The selected row is drawn in the selection style, so its key keeps that
    // style's colours instead of the primary accent.
    let key_style = if selected {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(palette.primary)
            .add_modifier(Modifier::BOLD)
    };
    let mut spans = vec![
        Span::raw(if selected { "› " } else { "  " }),
        Span::styled(key.to_owned(), key_style),
        Span::raw("  "),
        Span::raw(label.clone()),
    ];
    if !suffix_text.is_empty() {
        let suffix_style = if selected {
            palette
                .selected_row(Style::default().fg(palette.muted))
                .remove_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(palette.muted)
        };
        spans.push(Span::styled(suffix_text.to_owned(), suffix_style));
    }
    if selected {
        let used = 2 + key.width() + 2 + label.width() + suffix_w;
        if width > used {
            spans.push(Span::raw(" ".repeat(width - used)));
        }
        Line::from(spans).style(palette.selection())
    } else {
        Line::from(spans)
    }
}

/// Draw the pending approval or trust decision as a panel docked at the bottom
/// of `area`. Rows are kept in priority order as the panel shrinks: the first
/// detail row and the choices always, then the explanation, separator, further detail rows,
/// all choice descriptions, and the footnote. A pending exit or skipped-response
/// warning replaces the choices so it is never hidden.
/// `pulse_frame` makes the border breathe at that activity frame; `None` keeps it solid.
fn render_decision_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &UiState,
    notice: Option<&str>,
    choice: Option<usize>,
    pulse_frame: Option<u8>,
    palette: Palette,
) -> (Vec<mouse::DecisionChoiceRow>, Option<Rect>) {
    let width = decision_panel_width(area);
    let Some(panel) = decision_panel(state, width, palette) else {
        return (Vec::new(), None);
    };
    let tag_width = panel.tag.as_ref().map_or(0, |tag| tag.width() + 3);
    let title = decision_row(&panel.title, width.saturating_sub(tag_width + 2));
    let clickable_approval = state.view_status == ViewStatus::WaitingForApproval;
    let inspect = state
        .pending_approval
        .as_ref()
        .filter(|p| clickable_approval && p.grants_allowed && decision_alert(notice).is_none());
    let hint = if inspect.is_some() && width < 50 {
        " Esc deny "
    } else if inspect.is_some() && width < 76 {
        " ↑↓ Enter confirm · Esc deny "
    } else if clickable_approval && width >= 56 {
        " ↑↓ select · Enter confirms · Click confirms · Esc deny "
    } else if width >= 40 {
        " ↑↓ select · Enter confirm · Esc deny "
    } else if clickable_approval && !panel.explanation.is_empty() {
        " ↑↓ Enter · ^G · Esc deny "
    } else {
        " ↑↓ Enter · Esc deny "
    };
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(
            Style::default().fg(pulse_frame.map_or(palette.warning, |frame| {
                palette.breathing(palette.warning, frame)
            })),
        )
        .padding(Padding::horizontal(1))
        .style(palette.composer())
        // The title keeps the solid colour: a block draws titles in its border style,
        // which breathes, and the question must stay readable.
        .title(
            Line::from(format!(" {title} ")).style(
                Style::default()
                    .fg(palette.warning)
                    .add_modifier(Modifier::BOLD),
            ),
        );
    if let Some(tag) = &panel.tag {
        let warning = state
            .pending_approval
            .as_ref()
            .is_some_and(|p| p.outside_sandbox);
        block = block.title_top(
            Line::from(format!(" {tag} "))
                .style(Style::default().fg(if warning {
                    palette.warning
                } else {
                    palette.muted
                }))
                .right_aligned(),
        );
    }
    if hint.width() + 2 <= usize::from(area.width) {
        block = block.title_bottom(
            Line::from(hint)
                .style(Style::default().fg(palette.muted))
                .right_aligned(),
        );
    }
    let inspect_request = if let Some(pending) = inspect {
        let partial = crate::approval_inspection::warning(pending).is_some();
        let label = match (partial, width >= 32) {
            (true, true) => " i Inspect (partial) ",
            (true, false) => " i Inspect · cut ",
            (false, true) => " i Inspect request ",
            (false, false) => " i Inspect ",
        };
        block = block.title_bottom(Line::styled(label, palette.keycap()).left_aligned());
        Some(Rect::new(
            area.x + 2,
            area.bottom() - 1,
            (label.width() - 2) as u16,
            1,
        ))
    } else {
        None
    };
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);

    let alert = decision_alert(notice);
    let height = usize::from(inner.height);
    let mut choice_rows = Vec::new();
    let (details, separator, bottom, footnote) = match alert {
        Some(alert) => {
            let bottom: Vec<Line<'static>> = wrapped_decision_rows(alert, width, height)
                .into_iter()
                .map(|row| Line::styled(row, Style::default().fg(palette.warning)))
                .collect();
            let mut spare = height.saturating_sub(1 + bottom.len());
            let separator = spare > 0;
            spare = spare.saturating_sub(usize::from(separator));
            let max_detail_rows = match panel.detail {
                DecisionDetail::Complete(_) => 1 + spare,
                DecisionDetail::Rich(_) => (1 + spare).min(DECISION_PREVIEW_MAX_ROWS),
                _ => (1 + spare).min(DECISION_DETAIL_MAX_ROWS),
            };
            let details = decision_detail_lines(&panel.detail, width, max_detail_rows, palette);
            (details, separator, bottom, None)
        }
        None => {
            let mut spare = height.saturating_sub(1 + panel.choices.len());
            let context_rows = spare.min(panel.explanation.len());
            spare -= context_rows;
            let separator = spare > 0;
            spare = spare.saturating_sub(usize::from(separator));
            let max_detail_rows = match panel.detail {
                DecisionDetail::Complete(_) => 1 + spare,
                DecisionDetail::Rich(_) => (1 + spare).min(DECISION_PREVIEW_MAX_ROWS),
                _ => (1 + spare).min(DECISION_DETAIL_MAX_ROWS),
            };
            let mut details = decision_detail_lines(&panel.detail, width, max_detail_rows, palette);
            spare = spare.saturating_sub(details.len().saturating_sub(1));
            for text in panel.explanation.iter().take(context_rows) {
                details.push(Line::styled(
                    decision_row(text, width),
                    Style::default().fg(palette.muted),
                ));
            }
            let description_rows = panel
                .choices
                .iter()
                .filter(|item| item.description.is_some())
                .count();
            let show_descriptions = description_rows > 0 && spare >= description_rows;
            if show_descriptions {
                spare -= description_rows;
            }
            let footnote = panel.footnote.filter(|_| spare >= 2);

            let mut bottom = Vec::with_capacity(
                panel.choices.len()
                    + if show_descriptions {
                        description_rows
                    } else {
                        0
                    },
            );
            let mut row_offset = details.len() + usize::from(separator);
            for (index, item) in panel.choices.iter().enumerate() {
                let selected = choice == Some(index);
                let feedback = (item.action == Some(Choice::Deny)
                    && decision_details_fit(&panel, area))
                .then_some(if width >= 33 {
                    "   f Deny with feedback"
                } else {
                    "   f Feedback"
                });
                if let Some(action) = item.action
                    && row_offset < height
                {
                    let area = Rect::new(inner.x, inner.y + row_offset as u16, inner.width, 1);
                    choice_rows.push(mouse::DecisionChoiceRow {
                        area,
                        action,
                        feedback: feedback.map(|label| {
                            Rect::new(
                                area.x + (item.key.width() + 4 + item.label.width() + 3) as u16,
                                area.y,
                                (label.width() - 3) as u16,
                                1,
                            )
                        }),
                    });
                }
                bottom.push(choice_line_with_suffix(
                    item.key,
                    &item.label,
                    feedback,
                    selected,
                    width,
                    palette,
                ));
                row_offset += 1;
                if show_descriptions {
                    if let Some(desc) = item.description {
                        if let Some(action) = item.action
                            && row_offset < height
                        {
                            choice_rows.push(mouse::DecisionChoiceRow {
                                area: Rect::new(
                                    inner.x,
                                    inner.y + row_offset as u16,
                                    inner.width,
                                    1,
                                ),
                                action,
                                feedback: None,
                            });
                        }
                        let indent_w = item.key.width() + 4;
                        let text = decision_row(desc, width.saturating_sub(indent_w));
                        let mut row = format!("{}{}", " ".repeat(indent_w), text);
                        let style = if selected {
                            let row_w = row.width();
                            if width > row_w {
                                row.push_str(&" ".repeat(width - row_w));
                            }
                            palette
                                .selected_row(Style::default().fg(palette.muted))
                                .remove_modifier(Modifier::BOLD)
                        } else {
                            Style::default().fg(palette.muted)
                        };
                        bottom.push(Line::styled(row, style));
                        row_offset += 1;
                    }
                }
            }
            (details, separator, bottom, footnote)
        }
    };

    let mut lines: Vec<Line<'static>> = details;
    if separator {
        lines.push(Line::default());
    }
    lines.extend(bottom);
    if let Some(footnote) = footnote {
        lines.push(Line::default());
        lines.push(Line::styled(
            decision_row(footnote, width),
            Style::default().fg(palette.muted),
        ));
    }
    frame.render_widget(Paragraph::new(lines), inner);
    (choice_rows, inspect_request)
}

fn decision_row(content: &str, width: usize) -> String {
    let safe = bounded_decision_preview(content);
    if safe.width() <= width {
        return safe;
    }
    if width <= 1 {
        return "…".chars().take(width).collect();
    }
    let mut row = source_display_column_window(&safe, 0, width - 1).text;
    row.push('…');
    row
}

/// Fit sanitized text to `width`, keeping its end (for paths) behind a leading `…`.
pub(crate) fn tail_row(content: &str, width: usize) -> String {
    decision_tail_row(&bounded_decision_tail_preview(content), width)
}

fn decision_tail_row(content: &str, width: usize) -> String {
    if content.width() <= width {
        return content.to_owned();
    }
    if width <= 1 {
        return "…".chars().take(width).collect();
    }
    let start = content.width().saturating_sub(width - 1);
    let tail = source_display_column_window(content, start, width - 1).text;
    format!("…{tail}")
}

fn bounded_decision_tail_preview(content: &str) -> String {
    let mut graphemes = content.graphemes(true).rev();
    let mut retained: Vec<_> = graphemes
        .by_ref()
        .take(DECISION_PREVIEW_GRAPHEMES)
        .collect();
    let truncated = graphemes.next().is_some();
    retained.reverse();
    let mut preview = bounded_decision_preview(&retained.concat());
    if truncated {
        preview.insert(0, '…');
    }
    preview
}

fn bounded_decision_preview(content: &str) -> String {
    let mut preview = String::new();
    let mut graphemes = content.graphemes(true);
    for grapheme in graphemes.by_ref().take(DECISION_PREVIEW_GRAPHEMES) {
        if matches!(grapheme, "\n" | "\r" | "\r\n" | "\t") {
            preview.push(' ');
        } else {
            for character in grapheme.chars() {
                if crate::text_sanitize::is_terminal_control(character) {
                    preview.push('�');
                } else {
                    preview.push(character);
                }
            }
        }
    }
    if graphemes.next().is_some() {
        preview.push('…');
    }
    preview
}

fn bounded_json_preview(value: &serde_json::Value) -> String {
    let mut writer = DecisionPreviewWriter::default();
    if serde_json::to_writer(&mut writer, value).is_err() && !writer.truncated {
        return "<invalid arguments>".into();
    }
    let mut preview = bounded_decision_preview(&String::from_utf8_lossy(&writer.bytes));
    if writer.truncated && !preview.ends_with('…') {
        preview.push('…');
    }
    preview
}

#[derive(Default)]
struct DecisionPreviewWriter {
    bytes: Vec<u8>,
    truncated: bool,
}

impl std::io::Write for DecisionPreviewWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        let remaining = DECISION_PREVIEW_JSON_BYTES.saturating_sub(self.bytes.len());
        if remaining == 0 {
            self.truncated = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "decision preview limit reached",
            ));
        }
        if buffer.len() > remaining {
            self.bytes.extend_from_slice(&buffer[..remaining]);
            self.truncated = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "decision preview limit reached",
            ));
        }
        self.bytes.extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(crate) fn sanitize_for_terminal(content: &str) -> String {
    crate::text_sanitize::sanitize_control_text(content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reducer::{
        ActiveCommand, ActiveCommandType, AgentMode, BackendEvent, CommandIdSource, CommandKind,
        InteractionStatus, PendingApproval, SessionIdentity, reduce,
    };
    use proptest::{
        prelude::*,
        test_runner::{Config, RngAlgorithm, TestRng, TestRunner},
    };
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::style::Color;
    use serde_json::json;
    use wisp_protocol::commands::PermissionMode;
    use wisp_protocol::events::{
        CompactionReason, ContextAccountingMethod, ContextBudget, ContextEstimate,
    };

    #[derive(Default)]
    struct TestIds(u64);

    impl CommandIdSource for TestIds {
        fn next_id(&mut self, kind: CommandKind) -> String {
            self.0 += 1;
            format!("{}-{}", kind.prefix(), self.0)
        }
    }

    fn connection() -> ConnectionInfo {
        ConnectionInfo {
            backend_version: "0.9.0".into(),
        }
    }

    fn tool_result(call_id: &str, output: &str) -> crate::tool_cards::ToolResultInput {
        crate::tool_cards::ToolResultInput {
            nested: Default::default(),
            call_id: call_id.into(),
            name: "read".into(),
            output: output.into(),
            output_tail: None,
            output_source_bytes: output.len() as u64,
            output_source_lines: crate::tool_cards::logical_line_count(output),
            output_projection_cut_mid_line: false,
            is_error: false,
            failure_code: None,
            retryable: false,
            recovery_hint: None,
            exit_code: None,
            output_has_exit_status: false,
            before_text: None,
            created: false,
            summary: None,
            truncated: false,
            process_id: None,
            process_state: None,
            process_error: None,
            stdout: None,
            stdout_source_bytes: 0,
            stderr: None,
            stderr_source_bytes: 0,
            stdout_truncated: false,
            stderr_truncated: false,
            stdout_dropped_bytes: 0,
            stderr_dropped_bytes: 0,
            duration_ms: None,
            started_at_ms: None,
            process_started_at_ms: None,
            process_ended_at_ms: None,
            edit_locations: Vec::new(),
            images: Vec::new(),
            image_parts: Vec::new(),
        }
    }

    fn render_to_string(width: u16, height: u16, state: &UiState, editor: &PromptEditor) -> String {
        render_to_string_with_notice(width, height, state, editor, None)
    }

    fn style_at_text(backend: &TestBackend, text: &str) -> Option<(Color, Color, Modifier)> {
        let expected = text
            .chars()
            .map(|character| character.to_string())
            .collect::<Vec<_>>();
        let buffer = backend.buffer();
        for y in buffer.area.top()..buffer.area.bottom() {
            for x in buffer.area.left()..buffer.area.right() {
                if expected.iter().enumerate().all(|(offset, symbol)| {
                    let offset = u16::try_from(offset).unwrap_or(u16::MAX);
                    x.checked_add(offset)
                        .filter(|candidate| *candidate < buffer.area.right())
                        .is_some_and(|candidate| buffer[(candidate, y)].symbol() == symbol)
                }) {
                    let cell = &buffer[(x, y)];
                    return Some((cell.fg, cell.bg, cell.modifier));
                }
            }
        }
        None
    }

    fn render_to_string_with_notice(
        width: u16,
        height: u16,
        state: &UiState,
        editor: &PromptEditor,
        notice: Option<&str>,
    ) -> String {
        render_to_string_with_bindings(width, height, state, editor, notice, &Bindings::default())
    }

    fn render_to_string_with_bindings(
        width: u16,
        height: u16,
        state: &UiState,
        editor: &PromptEditor,
        notice: Option<&str>,
        bindings: &Bindings,
    ) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut viewport = TranscriptViewport::default();
        let mut row_cache = TranscriptRowCache::default();
        let mut composer_layout_cache = ComposerLayoutCache::default();
        terminal
            .draw(|frame| {
                render_interactive(
                    frame,
                    frame.area(),
                    state,
                    &mut viewport,
                    &mut row_cache,
                    &mut composer_layout_cache,
                    editor,
                    &connection(),
                    notice.map(|text| FooterNotice {
                        text,
                        shown_for: std::time::Duration::ZERO,
                    }),
                    None,
                    true,
                    None,
                    0,
                    Palette::default(),
                    bindings,
                    Welcome {
                        logo: LogoChoice::AdalBraille,
                        ..Welcome::default()
                    },
                    None,
                    Motion::default(),
                    StatusTimers::default(),
                    None,
                    None,
                );
            })
            .unwrap();
        terminal.backend().to_string()
    }

    fn render_to_string_with_activity(
        width: u16,
        height: u16,
        state: &UiState,
        activity_frame: u8,
    ) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut viewport = TranscriptViewport::default();
        let mut row_cache = TranscriptRowCache::default();
        let mut composer_layout_cache = ComposerLayoutCache::default();
        terminal
            .draw(|frame| {
                render_interactive(
                    frame,
                    frame.area(),
                    state,
                    &mut viewport,
                    &mut row_cache,
                    &mut composer_layout_cache,
                    &PromptEditor::default(),
                    &connection(),
                    None,
                    None,
                    true,
                    None,
                    activity_frame,
                    Palette::default(),
                    &Bindings::default(),
                    Welcome {
                        logo: LogoChoice::AdalBraille,
                        ..Welcome::default()
                    },
                    None,
                    Motion {
                        mode: MotionMode::Smooth,
                        ..Motion::default()
                    },
                    StatusTimers::default(),
                    None,
                    None,
                );
            })
            .unwrap();
        terminal.backend().to_string()
    }

    #[test]
    fn fetched_exact_detail_is_selected_for_rendering() {
        let mut state = UiState::new("fake".into(), None, None);
        let target = state
            .transcript
            .observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: "read-1".into(),
                name: "read".into(),
                arguments: json!({"path": "README.md"}),
                detail_source: crate::tool_detail::ToolDetailSource::None,
            });
        let presentation = ToolDetailPresentation {
            kind: crate::tool_detail::DetailPresentationKind::Read,
            title: "README.md".into(),
            summary: "1 line".into(),
            additions: 0,
            deletions: 0,
            rows: Vec::new(),
            truncated: false,
        };
        state.history.active_exact_detail = Some(crate::reducer::ActiveExactDetail {
            target,
            presentation: presentation.clone(),
        });
        let mut view = DetailView::default();
        view.open(target, &presentation);

        assert_eq!(selected_detail(&state, &view), Some(&presentation));
    }

    #[test]
    fn read_only_history_preview_keeps_the_latest_text_visible_on_resize() {
        let mut state = UiState::unconfigured();
        state.input_ready = false;
        state.session_operation = Some(crate::reducer::SessionOperation::StartupHydration {
            initial_excerpt: vec![
                "older text".into(),
                format!(
                    "Assistant: {}\nlatest\u{202e}reply",
                    "long answer ".repeat(400)
                ),
            ],
            command_id: "startup".into(),
            report: None,
            loaded: None,
            completion: None,
        });
        let mut draft = PromptEditor::default();
        draft.insert_paste("draft remains private");
        for (width, height) in [(80, 24), (50, 14), (100, 30)] {
            let screen = render_to_string(width, height, &state, &draft);
            assert!(screen.contains("Latest history"), "{screen}");
            assert!(
                screen.contains("latest") && screen.contains("reply"),
                "{screen}"
            );
            assert!(!screen.contains('\u{202e}') && !screen.contains("older text"));
            assert!(!screen.contains("draft remains private"));
        }
    }

    #[test]
    fn idle_screen_contains_live_composer_and_contract() {
        let state = UiState::new("fake".into(), Some("model-x".into()), None);
        let mut editor = PromptEditor::default();
        editor.insert_paste("hello");
        let rendered = render_to_string(80, 18, &state, &editor);
        assert!(
            rendered.lines().last().unwrap().contains("model-x"),
            "{rendered}"
        );
        assert!(rendered.contains("hello"));
        assert!(rendered.contains("Ctrl+G help"), "{rendered}");
        assert!(!rendered.contains("Enter send"), "{rendered}");
        assert!(!rendered.contains("/ commands"), "{rendered}");
        // Narrow footers drop optional hints; help remains available on Ctrl+G.
        assert!(!rendered.contains("rpc v"));
        assert!(!rendered.contains("events v"));
        assert!(!rendered.contains("backend "));
        assert!(!rendered.contains("PgUp"));
        assert!(!rendered.contains("theme"));
    }

    /// The welcome screen's lines with `logo`, its menu stepped back and no tip.
    fn empty_transcript_lines(
        state: &UiState,
        connection: &ConnectionInfo,
        palette: Palette,
        height: usize,
        width: usize,
        logo: LogoChoice,
        entrance: startup_logo::Entrance,
    ) -> Vec<Line<'static>> {
        let welcome = Welcome {
            logo,
            ..Welcome::default()
        };
        welcome_panel(
            state,
            connection,
            palette,
            &Bindings::default(),
            height,
            width,
            welcome,
            entrance,
        )
        .lines
    }

    #[test]
    fn empty_idle_transcript_shows_a_responsive_wisp_welcome() {
        let state = UiState::new("fake".into(), Some("model-x".into()), None);
        let rendered = render_to_string(80, 18, &state, &PromptEditor::default());
        assert!(rendered.contains("Wisp 0.9.0"));
        assert!(rendered.contains(EMPTY_TRANSCRIPT_TAGLINE));
        // The action list replaces the hint line, and the composer's placeholder is
        // the only prompt to type.
        assert!(!rendered.contains(EMPTY_TRANSCRIPT_HINT));
        assert_eq!(
            rendered.matches("Ask Wisp anything").count(),
            1,
            "{rendered}"
        );
        assert!(rendered.contains("Resume a session"));
        assert!(rendered.contains("Browse commands"));
        assert!(rendered.contains("Mention a project file"));
        assert!(!rendered.contains("Connect a provider"));
        assert!(
            rendered.lines().last().unwrap().contains("model-x"),
            "{rendered}"
        );

        let compact = render_to_string(30, 8, &state, &PromptEditor::default());
        assert!(compact.contains("Wisp 0.9.0"));
        assert!(compact.contains("Type a prompt or /"));
        assert!(compact.contains("ctx"));
        assert!(!compact.contains("Resume a session"));

        let mut unconfigured = state;
        unconfigured.provider = None;
        // A one-line padded composer leaves 15 transcript rows at 19; the
        // action list is guaranteed from 14 (see the welcome height contract).
        let rendered = render_to_string(80, 19, &unconfigured, &PromptEditor::default());
        assert!(rendered.contains("Connect a provider"));
        assert!(rendered.contains("/connect"));
    }

    #[test]
    fn empty_welcome_renders_selected_logo_with_its_color_treatment() {
        let state = UiState::new("fake".into(), Some("model-x".into()), None);
        for logo in LogoChoice::ALL {
            let lines = empty_transcript_lines(
                &state,
                &connection(),
                Palette::default(),
                35,
                80,
                logo,
                startup_logo::Entrance::Finished,
            );
            assert!(lines.len() <= 35, "{}", logo.name());
            assert!(lines.iter().all(|line| line.width() <= 80));
        }

        let monochrome = crate::theme::default_theme().palette(true);
        let lines = empty_transcript_lines(
            &state,
            &connection(),
            monochrome,
            14,
            80,
            LogoChoice::AdalBraille,
            startup_logo::Entrance::Finished,
        );
        let mark = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .find(|span| {
                span.style.fg == Some(monochrome.primary) && !span.content.trim().is_empty()
            })
            .expect("monochrome mark row");
        assert_eq!(mark.style.fg, Some(monochrome.primary));
        assert_eq!(mark.style.bg, None);
    }

    #[test]
    fn welcome_card_frames_menu() {
        let state = UiState::new("fake".into(), Some("model-x".into()), None);
        let palette = Palette::default();
        let panel = |height, selected| {
            let welcome = Welcome {
                logo: LogoChoice::WispBraille,
                selected,
                tip: Some(0),
            };
            let panel = welcome_panel(
                &state,
                &connection(),
                palette,
                &Bindings::default(),
                height,
                80,
                welcome,
                startup_logo::Entrance::Finished,
            );
            let text = panel.lines.iter().map(Line::to_string).collect::<Vec<_>>();
            (panel, text)
        };
        // Tall: the frame, the tip under it, and menu rows that point at their labels, the
        // group centred in the column rather than pinned above the composer.
        let (tall, text) = panel(30, Some(1));
        let above = text
            .iter()
            .take_while(|line| line.trim().is_empty())
            .count();
        assert!(above.abs_diff(30 - text.len()) <= 1, "{text:#?}");
        assert!(text.iter().any(|line| line.contains('╭')), "{text:#?}");
        let tagline = tall
            .lines
            .iter()
            .flat_map(|line| &line.spans)
            .find(|span| span.content == EMPTY_TRANSCRIPT_TAGLINE)
            .unwrap();
        assert_eq!(tagline.style.fg, Some(palette.muted));
        assert!(
            text.last()
                .unwrap()
                .contains("Tip  Alt+Enter steers a run that's already going"),
            "{text:#?}"
        );
        let labels = [
            "Resume a session",
            "Browse commands",
            "Mention a project file",
        ];
        for ((line, index), label) in tall.menu.iter().zip(labels) {
            assert!(text[*line].contains(label), "{index}: {}", text[*line]);
        }
        // The selected row carries the marker and the selection band; the others do not.
        let selected = &tall.lines[tall.menu[1].0];
        assert!(selected.to_string().contains("▸ Browse commands"));
        let label = selected
            .spans
            .iter()
            .find(|span| span.content == "Browse commands")
            .unwrap();
        assert_eq!(label.style.bg, Some(palette.selected));
        assert_eq!(label.style.fg, Some(palette.primary));
        assert!(label.style.add_modifier.contains(Modifier::BOLD));
        assert!(!text[tall.menu[0].0].contains('▸'));
        // Stepped back for a draft: no marker, and muted labels.
        let (back, text) = panel(30, None);
        assert!(text.iter().all(|line| !line.contains('▸')));
        let label = back.lines[back.menu[0].0]
            .spans
            .iter()
            .find(|span| span.content == "Resume a session")
            .unwrap();
        assert_eq!(label.style.fg, Some(palette.muted));
        // Shorter screens drop the logo, then the tip, then the frame; the menu stays.
        for (height, framed, tip) in [(12, true, true), (10, true, false), (7, false, false)] {
            let (short, text) = panel(height, Some(0));
            assert!(text.len() <= height, "{height}");
            assert_eq!(
                text.iter().any(|line| line.contains('╭')),
                framed,
                "{height}"
            );
            assert_eq!(
                text.iter().any(|line| line.contains("Tip")),
                tip,
                "{height}"
            );
            assert_eq!(short.menu.len(), 3, "{height}");
        }
    }

    #[test]
    fn welcome_copy_fits_supported_transcript_sizes() {
        for configured in [true, false] {
            let mut state = UiState::new("fake".into(), Some("model-x".into()), None);
            if !configured {
                state.provider = None;
            }
            for width in [28, 29, 30, 39, 40, 44, 78] {
                for height in 1..=20 {
                    let lines = empty_transcript_lines(
                        &state,
                        &connection(),
                        Palette::default(),
                        height,
                        width,
                        LogoChoice::AdalBraille,
                        startup_logo::Entrance::Finished,
                    );
                    assert!(lines.len() <= height);
                    assert!(lines.iter().all(|line| line.width() <= width));
                }
            }
        }
    }

    #[test]
    fn welcome_actions_survive_responsive_logo_size_transitions() {
        for logo in LogoChoice::ALL {
            let configured = UiState::new("fake".into(), Some("model-x".into()), None);
            for height in 13..=35 {
                let text = empty_transcript_lines(
                    &configured,
                    &connection(),
                    Palette::default(),
                    height,
                    80,
                    logo,
                    startup_logo::Entrance::Finished,
                )
                .into_iter()
                .map(|line| line.to_string())
                .collect::<String>();
                assert!(
                    text.contains("Resume a session"),
                    "{} at {height}",
                    logo.name()
                );
                assert!(
                    !text.contains("Ask Wisp anything") && !text.contains(EMPTY_TRANSCRIPT_HINT),
                    "{} at {height}",
                    logo.name()
                );
            }

            let mut disconnected = configured;
            disconnected.provider = None;
            for height in 14..=35 {
                let text = empty_transcript_lines(
                    &disconnected,
                    &connection(),
                    Palette::default(),
                    height,
                    80,
                    logo,
                    startup_logo::Entrance::Finished,
                )
                .into_iter()
                .map(|line| line.to_string())
                .collect::<String>();
                assert!(
                    text.contains("Connect a provider"),
                    "{} at {height}",
                    logo.name()
                );
            }
        }
    }

    #[test]
    fn footer_keeps_mode_context_and_identity_beside_a_notice() {
        let mut state = UiState::new(
            "fake".into(),
            Some("custom-model".into()),
            Some("effort".into()),
        );
        state.mode = AgentMode::Plan;
        state.mode_confirmed = true;
        let rendered = render_to_string_with_notice(
            100,
            18,
            &state,
            &PromptEditor::default(),
            Some("Model catalog unavailable. Use /model <model> or press r to retry."),
        );
        assert!(
            rendered
                .lines()
                .rev()
                .take(2)
                .any(|line| line.contains("custom-model · effort") && line.contains("plan")),
            "{rendered}"
        );
        assert!(rendered.contains("ctx"), "{rendered}");
        assert!(rendered.contains('~'), "{rendered}");
        assert!(rendered.contains("Model catalog unavailable"), "{rendered}");

        state.context.compaction_notice =
            Some("threshold compaction completed: 10 entries replaced, 4 retained.".into());
        let completed = render_to_string(100, 18, &state, &PromptEditor::default());
        assert!(!completed.contains("compaction completed"), "{completed}");

        state.context.compaction_notice = Some("threshold compaction failed.".into());
        state.context.compaction_notice_is_warning = true;
        let failed = render_to_string(100, 18, &state, &PromptEditor::default());
        assert!(failed.contains("compaction failed"), "{failed}");
    }

    #[test]
    fn notice_ticker_loops() {
        let step = |steps: u64| std::time::Duration::from_millis(steps * 125);
        // Ten columns, a six-column gap, and a sixteen-step hold make a 32-step lap.
        for (steps, window) in [
            (0, "abcd"),
            (15, "abcd"),
            (17, "bcde"),
            (24, "ij  "),
            (29, "   a"),
            (31, " abc"),
            (32, "abcd"),
            (49, "bcde"),
        ] {
            assert_eq!(
                notice_ticker_window("abcdefghij", 4, step(steps)),
                window,
                "after {steps} steps"
            );
        }
        // A wide character cut by the left edge leaves a blank for its visible half.
        assert_eq!(notice_ticker_window("日本語テキスト", 3, step(17)), " 本");
        // An emoji sequence is one glyph: every window keeps the room's width.
        let notice = "saved 👨‍👩‍👧 and ❤️ notes";
        for steps in 0..64 {
            let window = notice_ticker_window(notice, 7, step(steps));
            assert_eq!(window.width(), 7, "after {steps} steps: {window:?}");
        }
    }

    fn footer_with_notice(
        width: u16,
        notice: &str,
        shown_for: std::time::Duration,
    ) -> (String, bool) {
        let state = UiState::new("fake".into(), Some("model-x".into()), None);
        let mut terminal = Terminal::new(TestBackend::new(width, 18)).unwrap();
        let mut conversation = mouse::Conversation::default();
        terminal
            .draw(|frame| {
                conversation = render_interactive(
                    frame,
                    frame.area(),
                    &state,
                    &mut TranscriptViewport::default(),
                    &mut TranscriptRowCache::default(),
                    &mut ComposerLayoutCache::default(),
                    &PromptEditor::default(),
                    &connection(),
                    Some(FooterNotice {
                        text: notice,
                        shown_for,
                    }),
                    None,
                    true,
                    None,
                    0,
                    Palette::default(),
                    &Bindings::default(),
                    Welcome {
                        logo: LogoChoice::AdalBraille,
                        ..Welcome::default()
                    },
                    None,
                    Motion::default(),
                    StatusTimers::default(),
                    None,
                    None,
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let footer = (0..width)
            .map(|x| buffer[(x, conversation.editor.as_ref().unwrap().area.bottom())].symbol())
            .collect();
        (footer, conversation.notice_scrolls)
    }

    #[test]
    fn long_notice_scrolls() {
        let notice = "trust is not saved for /Users/someone: it is your home folder, \
                      a folder above it, or a temporary folder, so Wisp asks each session";
        let (start, scrolls) = footer_with_notice(60, notice, std::time::Duration::ZERO);
        assert!(scrolls);
        assert!(start.contains("trust is not saved"), "{start}");

        let (later, _) = footer_with_notice(60, notice, std::time::Duration::from_secs(6));
        assert!(!later.contains("trust is not saved"), "{later}");
        assert!(later.contains("home folder"), "{later}");

        let (short, scrolls) = footer_with_notice(
            60,
            "Model selection applied.",
            std::time::Duration::from_secs(6),
        );
        assert!(!scrolls);
        assert!(short.contains("Model selection applied."), "{short}");
    }

    #[test]
    fn footer_keeps_compact_context_and_leaves_out_the_session_on_an_80_column_run() {
        let mut state = UiState::new("fake".into(), Some("model-x".into()), None);
        state.mode = AgentMode::Build;
        state.mode_confirmed = true;
        state.view_status = ViewStatus::Running;
        state.interaction_status = InteractionStatus::Running;
        state.current_command = Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        });
        state.context.budget = Some(ContextBudget {
            estimate: ContextEstimate { total_tokens: 4000 },
            observed_tokens: None,
            observed_is_current: false,
            effective_tokens: None,
            accounting_method: ContextAccountingMethod::FullyEstimated,
            context_window: Some(10_000),
            reserve_tokens: 1000,
        });
        state.selected_session = Some(SessionIdentity {
            session_id: "demo".into(),
            session_path: "/sessions/demo.jsonl".into(),
            session_name: Some("demo-session".into()),
        });
        // While running, the status line above the composer carries the context.
        let running = render_to_string(80, 18, &state, &PromptEditor::default());
        let status = running
            .lines()
            .find(|line| line.contains("⠋"))
            .unwrap_or_else(|| panic!("status line: {running}"));
        assert!(status.contains("~4K / 10K"), "{running}");

        state.view_status = ViewStatus::Idle;
        state.interaction_status = InteractionStatus::Idle;
        state.current_command = None;
        let idle = render_to_string(100, 18, &state, &PromptEditor::default());
        assert!(!idle.contains("demo-session"), "{idle}");
        assert!(!idle.contains("demo.jsonl"), "{idle}");
        assert!(idle.contains("ctx"), "{idle}");
    }

    #[test]
    fn newly_submitted_prompt_is_visible_before_the_reply_begins() {
        let mut state = UiState::new("fake".into(), None, None);
        state.transcript.append_prompt("older prompt".into());
        state.transcript.complete_message(
            1,
            (0..80)
                .map(|index| format!("older-assistant-line-{index}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        state
            .transcript
            .append_prompt("CURRENT-PROMPT-MARKER".into());
        state.view_status = ViewStatus::Running;
        state.interaction_status = crate::reducer::InteractionStatus::Running;
        state.current_command = Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        });

        let rendered = render_to_string(80, 18, &state, &PromptEditor::default());

        assert!(rendered.contains("CURRENT-PROMPT-MARKER"), "{rendered}");
        assert!(!rendered.contains("older-assistant-line-79"), "{rendered}");
    }

    #[test]
    fn follow_tail_pins_a_compact_prompt_above_a_long_assistant_echo() {
        let mut state = UiState::new("fake".into(), None, None);
        let raw = format!("{}\n🙂END", "界".repeat(2001));
        state.transcript.append_prompt_with_display(
            raw.clone(),
            Some("[Pasted content #1: 2006 chars, 2 lines, 6011 bytes]".into()),
        );
        state
            .transcript
            .complete_message(1, format!("fake response to: {raw}"));
        let rendered = render_to_string(80, 24, &state, &PromptEditor::default());
        assert!(rendered.contains("Pasted content #1"), "{rendered}");
        assert!(rendered.contains("2006"), "{rendered}");
        assert!(rendered.contains("6011"), "{rendered}");
        assert!(rendered.contains("🙂END"), "{rendered}");
    }

    #[test]
    fn clipped_pinned_prompt_says_so() {
        let mut state = UiState::new("fake".into(), None, None);
        state
            .transcript
            .append_prompt("first line\nsecond line\n\nthird paragraph\nlast line".into());
        state.transcript.complete_message(
            1,
            (0..80)
                .map(|index| format!("assistant-line-{index}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );

        let rendered = render_to_string(80, 24, &state, &PromptEditor::default());

        let second = rendered.find("second line").expect("pinned rows");
        let note = rendered.find(PINNED_PROMPT_CLIPPED).expect("clipped note");
        // The note follows the last pinned text row directly, not the paragraph gap.
        assert_eq!(
            rendered[second..note].matches('\n').count(),
            1,
            "{rendered}"
        );
        assert!(!rendered.contains("third paragraph"), "{rendered}");

        // A prompt that fits pins whole, with no note.
        let mut state = UiState::new("fake".into(), None, None);
        state.transcript.append_prompt("one\ntwo\nthree".into());
        state.transcript.complete_message(1, "ok".into());
        let rendered = render_to_string(80, 24, &state, &PromptEditor::default());
        assert!(rendered.contains("three"), "{rendered}");
        assert!(!rendered.contains(PINNED_PROMPT_CLIPPED), "{rendered}");
    }

    #[test]
    fn follow_tail_keeps_the_current_prompt_and_long_assistant_tail_visible() {
        for (width, height) in [(80, 18), (36, 12)] {
            let mut state = UiState::new("fake".into(), None, None);
            state.transcript.append_prompt("LATEST-USER".into());
            state
                .transcript
                .append_thinking_delta(1, "checking context");
            state.transcript.complete_message(
                1,
                (0..80)
                    .map(|index| format!("assistant-line-{index}"))
                    .chain(std::iter::once("FINAL-ASSISTANT-LINE".into()))
                    .collect::<Vec<_>>()
                    .join("\n"),
            );

            let rendered = render_to_string(width, height, &state, &PromptEditor::default());
            assert!(rendered.contains("LATEST-USER"), "{rendered}");
            assert_eq!(rendered.matches("✦ Wisp").count(), 1, "{rendered}");
            assert!(!rendered.contains("checking context"), "{rendered}");
            assert!(rendered.contains("FINAL-ASSISTANT-LINE"), "{rendered}");
        }
    }

    #[test]
    fn tiny_tail_preserves_answer() {
        for (height, reply, expected, from_end) in [
            (4, "Done.", "Done.", 2),
            (6, "```rust\nrun();\n```", "run();", 3),
        ] {
            let mut state = UiState::new("fake".into(), None, None);
            state.transcript.append_prompt("go".into());
            state.transcript.complete_message(1, reply.into());
            assert!(
                state
                    .transcript
                    .attach_run_summary(crate::transcript::RunTotals::finished(2000, 0))
            );
            let mut viewport = TranscriptViewport::default();
            let mut cache = TranscriptRowCache::default();
            viewport.set_geometry(&state.transcript, &mut cache, 40, height);
            let rows = visible_transcript_rows(&state, &mut viewport, &mut cache);
            assert_eq!(rows.last().unwrap().kind, TranscriptRowKind::RunSummary);
            assert_eq!(rows[rows.len() - from_end].plain_text(), expected);
        }
    }

    #[test]
    fn follow_tail_only_shows_the_latest_turn_when_it_fits() {
        let mut state = UiState::new("fake".into(), None, None);
        state.transcript.append_prompt("older-prompt".into());
        state.transcript.complete_message(
            1,
            (0..40)
                .map(|index| format!("OLDER-ASSISTANT-LINE-{index}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        state
            .transcript
            .append_prompt("latest-prompt-marker".into());
        state.transcript.complete_message(2, "short-ok".into());
        let rendered = render_to_string(80, 18, &state, &PromptEditor::default());
        let latest = rendered
            .find("latest-prompt-marker")
            .expect("latest user turn");
        let short = rendered.find("short-ok").expect("latest assistant");
        assert!(latest < short, "{rendered}");
        assert!(!rendered.contains("OLDER-ASSISTANT-LINE-"), "{rendered}");
        assert!(!rendered.contains("older-prompt"), "{rendered}");
    }

    #[test]
    fn footer_uses_resolved_binding_labels() {
        let state = UiState::new("fake".into(), Some("model-x".into()), None);
        let bindings = Bindings::from_json(
            r#"{"prompt.submit":["ctrl+enter"],"history.open":["f4"],"theme.toggle":[]}"#,
        )
        .unwrap();
        let rendered = render_to_string_with_bindings(
            220,
            18,
            &state,
            &PromptEditor::default(),
            None,
            &bindings,
        );
        assert!(!rendered.contains("F4 history"));
        assert!(rendered.contains("Ctrl+G help"));
        assert!(!rendered.contains("Unbound theme"));
        assert!(!rendered.contains("Ctrl+T theme"));
    }

    #[test]
    fn footer_matches_approval_and_running_workflows() {
        let mut state = UiState::unconfigured();
        state.view_status = ViewStatus::WaitingForApproval;
        state.pending_approval = Some(PendingApproval {
            call_id: "approval".into(),
            name: "write".into(),
            arguments: json!({}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            safety: "mutating".into(),
            grants_allowed: true,
            session_only_yolo: false,
            command_prefix: None,
            prompt_reason: None,
            outside_sandbox: false,
            inspection: None,
        });
        let approval = render_to_string(100, 18, &state, &PromptEditor::default());
        assert!(approval.contains("y once"));
        assert!(approval.contains("t tool for session"));
        assert!(approval.contains("n deny"));
        assert!(!approval.contains("Enter send"));

        with_permissions(&mut state, PermissionMode::AutoCommands, None, false);
        for width in 43..=80 {
            let screen = render_to_string(width, 18, &state, &PromptEditor::default());
            let footer = screen.lines().last().unwrap();
            assert!(footer.contains("n deny"), "{width}: {footer}");
        }
        let screen = render_to_string_with_notice(
            100,
            18,
            &state,
            &PromptEditor::default(),
            Some("Choose again."),
        );
        let footer = screen.lines().last().unwrap();
        for item in ["Choose again.", "y once", "n deny"] {
            assert!(footer.contains(item), "{footer}");
        }

        state.view_status = ViewStatus::Running;
        state.interaction_status = InteractionStatus::Running;
        state.current_command = Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        });
        let running = render_to_string(80, 18, &state, &PromptEditor::default());
        assert!(
            running.contains("Enter follow-up · Alt+Enter steer"),
            "{running}"
        );
        assert!(running.contains("Esc interrupt"), "{running}");
        assert!(running.contains("⠋ Working…"), "{running}");
        assert!(!running.contains("● working"), "{running}");

        state.current_command = None;
        state.interaction_status = InteractionStatus::Compacting;
        let compacting = render_to_string(80, 18, &state, &PromptEditor::default());
        assert!(compacting.contains("Esc interrupt"), "{compacting}");
        assert!(compacting.contains("Compacting context"), "{compacting}");
        assert!(!compacting.contains("Enter send"), "{compacting}");
    }

    fn status_row(state: &UiState, width: u16, elapsed: Option<u64>) -> (String, TestBackend) {
        status_row_with_panel(state, width, elapsed, false)
    }

    fn status_row_with_panel(
        state: &UiState,
        width: u16,
        elapsed: Option<u64>,
        panel_docked: bool,
    ) -> (String, TestBackend) {
        let mut terminal = Terminal::new(TestBackend::new(width, 1)).unwrap();
        terminal
            .draw(|frame| {
                render_status_line(
                    frame,
                    frame.area(),
                    state,
                    0,
                    MotionMode::Still,
                    StatusTimers {
                        run: elapsed.map(std::time::Duration::from_secs),
                        activity: None,
                    },
                    panel_docked,
                    None,
                    Palette::default(),
                );
            })
            .unwrap();
        let backend = terminal.backend().clone();
        let text = (0..width)
            .map(|x| backend.buffer()[(x, 0)].symbol().to_owned())
            .collect::<String>();
        (text, backend)
    }

    fn running_state() -> UiState {
        let mut state = UiState::new("fake".into(), None, None);
        state.view_status = ViewStatus::Running;
        state.interaction_status = InteractionStatus::Running;
        state.current_command = Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        });
        state.transcript.append_prompt("first".into());
        state.transcript.complete_message(1, "done".into());
        let prompt = state.transcript.append_prompt("check ci".into());
        state.run_progress = Some(crate::reducer::RunProgress {
            prompt,
            turn: 6,
            completed_output_tokens: 0,
            streaming_bytes: 0,
        });
        state
    }

    #[test]
    fn status_line_shows_auto_compaction() {
        let mut state = running_state();
        for reason in [CompactionReason::Threshold, CompactionReason::Overflow] {
            state.context.compaction = Some(reason);
            let (compacting, _) = status_row(&state, 100, Some(5));
            assert!(
                compacting.starts_with("⠋ Compacting context…"),
                "{compacting}"
            );
            assert!(
                compacting.trim_end().ends_with("5.0s · ctx ~?  [stop]"),
                "{compacting}"
            );
        }
        state.context.compaction = None;
        let (working, _) = status_row(&state, 100, Some(5));
        assert!(working.starts_with("⠋ Working…"), "{working}");
        assert!(
            working.trim_end().ends_with("5.0s · ctx ~?  [stop]"),
            "{working}"
        );
    }

    #[test]
    fn status_line_names_the_run() {
        let mut state = running_state();
        // Between steps the phase stands in for a running call.
        let (idle_step, _) = status_row(&state, 100, Some(151));
        assert!(idle_step.starts_with("⠋ Working…"), "{idle_step}");
        assert!(
            idle_step.trim_end().ends_with("2m 31s · ctx ~?  [stop]"),
            "{idle_step}"
        );

        state
            .transcript
            .observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: "b1".into(),
                name: "bash".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: json!({"command": "gh pr checks 766 --watch"}),
            });
        let (text, backend) = status_row(&state, 100, Some(151));
        assert!(
            text.starts_with("⠋ Bash gh pr checks 766 --watch "),
            "{text}"
        );
        assert!(
            text.trim_end().ends_with("2m 31s · ctx ~?  [stop]"),
            "{text}"
        );
        let palette = Palette::default();
        assert_eq!(style_at_text(&backend, "⠋").unwrap().0, palette.secondary);
        let (chip_fg, _, chip_modifiers) = style_at_text(&backend, "Bash").unwrap();
        assert_eq!(Some(chip_fg), palette.chip("Bash").fg);
        assert!(chip_modifiers.contains(Modifier::BOLD));

        // A short row clips the command while keeping context and [stop] on the right.
        let (narrow, _) = status_row(&state, 40, Some(151));
        assert!(narrow.contains('…'), "{narrow}");
        assert!(
            narrow.trim_end().ends_with("2m 31s · ctx ~?  [stop]"),
            "{narrow}"
        );

        // Cancelling outranks the call still running and hides [stop].
        state.cancel_requested = true;
        let (cancelling, _) = status_row(&state, 100, None);
        assert!(cancelling.starts_with("⠋ Cancelling…"), "{cancelling}");
        assert!(!cancelling.contains("[stop]"), "{cancelling}");
        state.cancel_requested = false;

        // A follow-up the run takes in joins it.
        state.transcript.observe_tool_result({
            let mut result = tool_result("b1", "ok");
            result.name = "bash".into();
            result
        });
        state.transcript.append_prompt("follow-up".into());
        let (joined, _) = status_row(&state, 100, None);
        assert!(joined.starts_with("⠋ Working…"), "{joined}");
        assert!(joined.trim_end().ends_with("ctx ~?  [stop]"), "{joined}");
    }

    #[test]
    fn running_card_shows_live_timer() {
        let mut state = running_state();
        state
            .transcript
            .observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: "b1".into(),
                name: "bash".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: json!({"command": "sleep 5"}),
            });
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal
            .draw(|frame| {
                render_interactive(
                    frame,
                    frame.area(),
                    &state,
                    &mut TranscriptViewport::default(),
                    &mut TranscriptRowCache::default(),
                    &mut ComposerLayoutCache::default(),
                    &PromptEditor::default(),
                    &connection(),
                    None,
                    None,
                    true,
                    None,
                    0,
                    Palette::default(),
                    &Bindings::default(),
                    Welcome {
                        logo: LogoChoice::AdalBraille,
                        ..Welcome::default()
                    },
                    None,
                    Motion::default(),
                    StatusTimers::default(),
                    None,
                    None,
                );
            })
            .unwrap();
        let backend = terminal.backend();
        let buffer = backend.buffer();
        let row = (0..buffer.area.height)
            .find(|&y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .contains("sleep 5")
            })
            .expect("card row");
        let text = (0..buffer.area.width)
            .map(|x| buffer[(x, row)].symbol())
            .collect::<String>();
        // The live timer is muted and right-aligned like completed durations.
        let end = (0..buffer.area.width)
            .rev()
            .find(|&x| buffer[(x, row)].symbol() == "s")
            .expect("timer");
        let (_, trailing) = text.split_once("Running sleep 5  ").unwrap();
        assert!(
            trailing
                .trim()
                .starts_with(|c: char| c.is_ascii_digit() || c == '<'),
            "{text}"
        );
        assert!(end >= buffer.area.width - 4, "{text}");
        assert_eq!(buffer[(end, row)].fg, Palette::default().muted, "{text}");
    }

    #[test]
    fn composer_grows_to_half_screen() {
        let state = UiState::new("fake".into(), None, None);
        let mut editor = PromptEditor::default();
        editor.insert_paste(&"line\n".repeat(20));
        let mut cache = ComposerLayoutCache::default();
        let mut height = |rows: u16| {
            let area = Rect::new(0, 0, 60, rows);
            let layout = cache.layout(&editor, composer_editor_width(area.width));
            composer_height(area, &state, Some(layout), false)
        };
        // A 21-row draft takes half the screen, until its 21 rows and two borders fit.
        assert_eq!(height(14), 7);
        assert_eq!(height(20), 10);
        assert_eq!(height(30), 15);
        assert_eq!(height(60), 23);
        // A one-line draft is its borders and one row.
        let mut short = ComposerLayoutCache::default();
        let area = Rect::new(0, 0, 60, 30);
        let layout = short.layout(&PromptEditor::default(), composer_editor_width(area.width));
        assert_eq!(composer_height(area, &state, Some(layout), false), 3);
    }

    #[test]
    fn status_line_fits_short_screens() {
        let state = running_state();
        let mut editor = PromptEditor::default();
        editor.insert_paste(&"line\n".repeat(20));
        let mut cache = ComposerLayoutCache::default();
        for height in 8..20 {
            let area = Rect::new(0, 0, 60, height);
            let layout = cache.layout(&editor, composer_editor_width(area.width));
            // The transcript keeps two rows beside the status line and the footer.
            assert!(
                composer_height(area, &state, Some(layout), false) + status_line_height(&state) + 3
                    <= height,
                "height {height}"
            );
        }
    }

    #[test]
    fn status_line_shows_queue_and_pressure() {
        let mut state = running_state();
        let mut ids = TestIds::default();
        reduce(
            &mut state,
            crate::reducer::UiAction::BackendEvent(BackendEvent::QueueUpdated {
                steering: vec!["steer".into()],
                follow_up: vec!["later".into()],
                follow_up_image_counts: Vec::new(),
                steering_image_counts: Vec::new(),
            }),
            &mut ids,
        )
        .unwrap();
        state.context.budget = Some(ContextBudget {
            estimate: ContextEstimate {
                total_tokens: 7_100,
            },
            observed_tokens: None,
            observed_is_current: false,
            effective_tokens: None,
            accounting_method: ContextAccountingMethod::FullyEstimated,
            context_window: Some(10_000),
            reserve_tokens: 1000,
        });
        let (text, backend) = status_row(&state, 100, None);
        assert!(
            text.trim_end().ends_with("2 queued · ~7.1K / 10K  [stop]"),
            "{text}"
        );
        let palette = Palette::default();
        assert_eq!(
            style_at_text(&backend, "2 queued").unwrap().0,
            palette.secondary
        );
        assert_eq!(
            style_at_text(&backend, "~7.1K / 10K").unwrap().0,
            palette.warning
        );
    }

    #[test]
    fn docked_panel_owns_context() {
        let mut state = running_state();
        let budget = |total_tokens| ContextBudget {
            estimate: ContextEstimate { total_tokens },
            observed_tokens: None,
            observed_is_current: false,
            effective_tokens: None,
            accounting_method: ContextAccountingMethod::FullyEstimated,
            context_window: Some(10_000),
            reserve_tokens: 1000,
        };
        state.context.budget = Some(budget(3_000));
        let (alone, _) = status_row_with_panel(&state, 100, None, false);
        let (docked, _) = status_row_with_panel(&state, 100, None, true);
        assert!(alone.contains("~3K / 10K"), "{alone}");
        assert!(!docked.contains("/ 10K"), "{docked}");

        // A mostly full window is a warning the status line keeps.
        state.context.budget = Some(budget(7_100));
        let (docked, _) = status_row_with_panel(&state, 100, None, true);
        assert!(
            docked.trim_end().ends_with("~7.1K / 10K  [stop]"),
            "{docked}"
        );
    }

    #[test]
    fn activity_indicator_changes_only_for_active_work() {
        let mut state = UiState::unconfigured();
        state.view_status = ViewStatus::Running;
        state.interaction_status = InteractionStatus::Running;
        let first = render_to_string_with_activity(80, 18, &state, 0);
        let second = render_to_string_with_activity(80, 18, &state, 1);
        assert!(first.contains("⠋ Working…"), "{first}");
        assert!(second.contains("⠙ Working…"), "{second}");

        state.interaction_status = InteractionStatus::Compacting;
        let compacting = render_to_string_with_activity(80, 18, &state, 2);
        assert!(compacting.contains("⠹ Compacting context…"), "{compacting}");

        state.view_status = ViewStatus::Idle;
        state.interaction_status = InteractionStatus::Idle;
        let idle_first = render_to_string_with_activity(80, 18, &state, 0);
        let idle_second = render_to_string_with_activity(80, 18, &state, 1);
        assert!(!idle_first.contains("idle"), "{idle_first}");
        assert_eq!(idle_first, idle_second);
    }

    #[test]
    fn narrow_footer_keeps_activity_visible_beside_notices() {
        let mut state = UiState::unconfigured();
        state.view_status = ViewStatus::Running;
        for width in [30, 60] {
            for (interaction, label) in [
                (InteractionStatus::Running, "⠋ Working…"),
                (InteractionStatus::Compacting, "⠋ Compacting context…"),
            ] {
                state.interaction_status = interaction;
                let rendered = render_to_string_with_notice(
                    width,
                    18,
                    &state,
                    &PromptEditor::default(),
                    Some("Prompt history is empty"),
                );
                assert!(rendered.contains(label), "{rendered}");
                assert!(rendered.contains("Prompt hist"), "{rendered}");
            }
        }
    }

    #[test]
    fn busy_empty_screen_does_not_invite_early_prompt_input() {
        let mut state = UiState::unconfigured();
        state.view_status = ViewStatus::Running;
        let rendered = render_to_string(80, 18, &state, &PromptEditor::default());
        assert!(!rendered.contains(EMPTY_TRANSCRIPT_HINT));
        assert!(!rendered.contains("/connect"));
    }

    #[test]
    fn running_screen_shows_user_and_streaming_assistant_text() {
        let mut state = UiState::unconfigured();
        state.view_status = ViewStatus::Running;
        state.transcript.append_exchange("hello".into());
        state.transcript.append_message_delta(1, "partial answer");
        state.current_command = Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        });
        let rendered = render_to_string(80, 18, &state, &PromptEditor::default());
        assert!(rendered.contains("hello"));
        assert!(rendered.contains("partial answer"));
        assert!(rendered.contains("Esc/Ctrl-C cancels"));

        state.cancel_requested = true;
        let cancelling = render_to_string(80, 18, &state, &PromptEditor::default());
        assert!(cancelling.contains("Cancelling current prompt"));
        assert!(cancelling.contains("Ctrl+G help"));
        assert!(!cancelling.contains("Esc/Ctrl-C cancels"));
        assert!(!cancelling.contains("Enter send"));
    }

    #[test]
    fn running_composer_names_its_keys() {
        let mut state = running_state();
        let mut ids = TestIds::default();
        reduce(
            &mut state,
            crate::reducer::UiAction::BackendEvent(BackendEvent::QueueUpdated {
                steering: vec!["first\u{1b}[2J\u{202e}spoof".into()],
                follow_up: vec!["later one".into()],
                follow_up_image_counts: Vec::new(),
                steering_image_counts: Vec::new(),
            }),
            &mut ids,
        )
        .unwrap();

        let empty = render_to_string(100, 20, &state, &PromptEditor::default());
        assert!(empty.contains("Steer Wisp…"), "{empty}");
        // The composer's top padding names the keys that follow up or steer.
        let top = empty
            .lines()
            .find(|line| line.contains("Enter follow-up"))
            .unwrap_or_else(|| panic!("{empty}"));
        assert!(
            top.trim_matches('"')
                .trim_end()
                .ends_with("Enter follow-up · Alt+Enter steer"),
            "{empty}"
        );
        // Activity lives above the composer. The footer keeps the interrupt key.
        let lines: Vec<_> = empty.lines().collect();
        let row1 = lines[lines.len() - 2];
        let row2 = lines[lines.len() - 1];
        assert!(row1.trim_matches(['"', ' ']).is_empty(), "{empty}");
        assert!(row2.contains("Esc interrupt"), "{empty}");
        assert!(!row2.contains("working"), "{empty}");
        // A notice leaves the interrupt and steering hints visible.
        let noticed = render_to_string_with_notice(
            100,
            20,
            &state,
            &PromptEditor::default(),
            Some("Model selection applied."),
        );
        assert!(noticed.contains("Model selection applied."), "{noticed}");
        assert!(noticed.contains("Esc interrupt"), "{noticed}");
        assert!(
            noticed.contains("Enter follow-up · Alt+Enter steer"),
            "{noticed}"
        );
        // The status line counts the queue; the composer no longer lists it.
        assert!(empty.contains("2 queued"), "{empty}");
        assert!(!empty.contains("spoof"), "{empty}");
        assert!(!empty.contains("later one"), "{empty}");

        let mut editor = PromptEditor::default();
        editor.insert_paste("new steering");
        let drafted = render_to_string(100, 20, &state, &editor);
        assert!(drafted.contains("new steering"), "{drafted}");

        // Too narrow for the queue beside the phase: what is running stays.
        let tiny = render_to_string(30, 8, &state, &editor);
        assert!(!tiny.contains("terminal too"), "{tiny}");
        assert!(tiny.contains("⠋ Working…"), "{tiny}");
        assert!(!tiny.contains("turn 6"), "{tiny}");
    }

    #[test]
    fn approval_and_trust_are_truthful_blocking_states() {
        let mut home = UiState::unconfigured();
        home.view_status = ViewStatus::WaitingForApproval;
        home.pending_approval = Some(PendingApproval {
            call_id: "call-1".into(),
            name: "bash".into(),
            arguments: json!({"command": "ls", "cwd": "site"}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            safety: "command".into(),
            grants_allowed: true,
            session_only_yolo: true,
            command_prefix: None,
            prompt_reason: None,
            outside_sandbox: true,
            inspection: None,
        });
        let approval = render_to_string(80, 18, &home, &PromptEditor::default());
        assert!(
            approval.contains("cwd") && approval.contains("site"),
            "{approval}"
        );
        assert!(!approval.contains("YOLO"), "{approval}");
        assert!(approval.contains("2  Deny"), "{approval}");

        let mut state = UiState::unconfigured();
        state.view_status = ViewStatus::WaitingForApproval;
        state.pending_approval = Some(PendingApproval {
            call_id: "call-1".into(),
            name: "bash".into(),
            arguments: json!({"command": "rm -rf /tmp/example"}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            safety: "ask".into(),
            grants_allowed: true,
            session_only_yolo: false,
            command_prefix: None,
            prompt_reason: None,
            outside_sandbox: false,
            inspection: None,
        });
        let approval = render_to_string(80, 18, &state, &PromptEditor::default());
        assert!(approval.contains("approval"));
        assert!(approval.contains("Allow bash?"));
        assert!(approval.contains(" ask "));
        assert!(approval.contains("$ rm -rf /tmp/example"));
        assert!(approval.contains("1  Allow once"));
        assert!(!approval.contains("for this session"));
        assert!(!approval.contains("YOLO"));
        assert!(approval.contains("2  Deny"));
        assert!(approval.contains("Enter confirm"));
        assert!(approval.contains("y once"));
        // The panel docks in place of the composer instead of covering the transcript.
        let panel_top = approval
            .lines()
            .position(|line| line.contains("Allow bash?"))
            .unwrap();
        assert!(panel_top > 2, "{approval}");

        state.pending_approval = Some(PendingApproval {
            call_id: "call-1b".into(),
            name: "bash".into(),
            arguments: json!({"command": "ls", "cwd": "/tmp/elsewhere"}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            safety: "command".into(),
            grants_allowed: true,
            session_only_yolo: false,
            command_prefix: None,
            prompt_reason: None,
            outside_sandbox: true,
            inspection: None,
        });
        let with_other_arguments = render_to_string(80, 18, &state, &PromptEditor::default());
        assert!(with_other_arguments.contains("$ ls"));
        assert!(
            with_other_arguments.contains("/tmp/elsewhere"),
            "arguments besides the command stay visible: {with_other_arguments}"
        );

        // Only the built-in shell tool gets the `$` form; an MCP tool's `command`
        // argument keeps its name, since that tool may not run a shell.
        state.pending_approval = Some(PendingApproval {
            call_id: "call-1c".into(),
            name: "mcp__deploy__run".into(),
            arguments: json!({"command": "promote", "target": "prod"}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            safety: "command".into(),
            grants_allowed: true,
            session_only_yolo: false,
            command_prefix: None,
            prompt_reason: None,
            outside_sandbox: false,
            inspection: None,
        });
        let mcp = render_to_string(80, 18, &state, &PromptEditor::default());
        assert!(!mcp.contains("$ promote"), "{mcp}");
        assert!(
            mcp.contains(r#"args: {"command":"promote","target":"prod"}"#),
            "{mcp}"
        );

        state.pending_approval = Some(PendingApproval {
            call_id: "call-2".into(),
            name: "shell\u{1b}[2J\u{202e}spoof\nnext".into(),
            arguments: json!({}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            safety: "ask\u{2066}safe".into(),
            grants_allowed: true,
            session_only_yolo: false,
            command_prefix: None,
            prompt_reason: None,
            outside_sandbox: false,
            inspection: None,
        });
        let adversarial = render_to_string(80, 18, &state, &PromptEditor::default());
        assert!(!adversarial.contains('\u{1b}'));
        assert!(!adversarial.contains('\u{202e}'));
        assert!(!adversarial.contains('\u{2066}'));
        assert!(adversarial.contains("shell�[2J�spoof next"));
        assert!(adversarial.contains("ask�safe"));

        state.pending_approval = Some(PendingApproval {
            call_id: "call-3".into(),
            name: "shell".into(),
            arguments: json!({"command": "x".repeat(DECISION_PREVIEW_GRAPHEMES + 20)}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            safety: "ask".into(),
            grants_allowed: true,
            session_only_yolo: false,
            command_prefix: None,
            prompt_reason: None,
            outside_sandbox: false,
            inspection: None,
        });
        let bounded = wrapped_decision_rows(
            &approval_detail("bash", &state.pending_approval.as_ref().unwrap().arguments),
            usize::MAX,
            usize::MAX,
        )
        .join("\n");
        assert!(bounded.contains('…'));
        assert!(bounded.len() < DECISION_PREVIEW_GRAPHEMES + 180);

        state.pending_approval = Some(PendingApproval {
            call_id: "call-4".into(),
            name: "very-long-tool-name-".repeat(20),
            arguments: json!({"command": "rm -rf /tmp/example"}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            safety: "command".into(),
            grants_allowed: true,
            session_only_yolo: false,
            command_prefix: None,
            prompt_reason: None,
            outside_sandbox: false,
            inspection: None,
        });
        let narrow = render_to_string(30, 14, &state, &PromptEditor::default());
        assert!(narrow.contains("3  Deny"));
        assert!(narrow.contains("2  Allow for session"));
        assert!(narrow.contains("rm -rf"));
        let minimum_approval = render_to_string(30, 8, &state, &PromptEditor::default());
        for choice in ["1  Allow once", "2  Allow for session", "3  Deny"] {
            assert!(minimum_approval.contains(choice), "{minimum_approval}");
        }
        // One detail row fits; a non-shell tool keeps its argument names.
        assert!(
            minimum_approval.contains("args: {\"command\""),
            "{minimum_approval}"
        );
        for height in 8..=10 {
            let compact_notice = render_to_string_with_notice(
                30,
                height,
                &state,
                &PromptEditor::default(),
                Some(
                    "Esc/Ctrl-C again exits. Skipped approval response: frame exceeds the negotiated limit.",
                ),
            );
            assert!(compact_notice.contains("Esc/Ctrl-C"));
            assert!(compact_notice.contains("again exits"));
            assert!(!compact_notice.contains("Allow once"));
            assert!(compact_notice.contains("Allow very"));
            assert!(compact_notice.contains("args:"));
        }

        let mut writer = DecisionPreviewWriter::default();
        let error =
            std::io::Write::write(&mut writer, &vec![b'x'; DECISION_PREVIEW_JSON_BYTES + 1])
                .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::WriteZero);
        assert_eq!(writer.bytes.len(), DECISION_PREVIEW_JSON_BYTES);
        assert!(writer.truncated);

        state.view_status = ViewStatus::WaitingForTrust;
        state.pending_trust_request_id = Some("trust-1".into());
        state.pending_trust_project_path =
            Some("/workspace/project\u{1b}[2J\u{202e}spoof\nnext".into());
        let trust = render_to_string(80, 18, &state, &PromptEditor::default());
        assert!(trust.contains("trust"));
        assert!(trust.contains("Trust this project?"));
        assert!(trust.contains("y  Trust project"));
        assert!(trust.contains("n  Deny"));
        assert!(trust.contains("/workspace/project�[2J�spoof next"));
        assert!(!trust.contains('\u{1b}'));
        assert!(!trust.contains('\u{202e}'));

        state.pending_trust_project_path = Some(format!(
            "/very/long/shared/prefix/{}/distinct-project",
            "nested/".repeat(30)
        ));
        let narrow_trust = render_to_string(30, 14, &state, &PromptEditor::default());
        assert!(narrow_trust.contains("y  Trust project"));
        assert!(narrow_trust.contains("distinct-project"));
        assert!(!narrow_trust.contains("/very/long/shared/prefix"));
        let minimum_trust = render_to_string(30, 8, &state, &PromptEditor::default());
        assert!(minimum_trust.contains("y  Trust project"));
        assert!(minimum_trust.contains("n  Deny"));
        assert!(minimum_trust.contains("distinct-project"));
        assert!(!minimum_trust.contains("/very/long/shared/prefix"));
        for height in 8..=10 {
            let compact_notice = render_to_string_with_notice(
                30,
                height,
                &state,
                &PromptEditor::default(),
                Some(
                    "Esc/Ctrl-C again exits. Skipped trust response: frame exceeds the negotiated limit.",
                ),
            );
            assert!(compact_notice.contains("Esc/Ctrl-C"));
            assert!(compact_notice.contains("again exits"));
            assert!(compact_notice.contains("Trust this project?"));
            assert!(compact_notice.contains("distinct-project"));
        }
    }

    #[test]
    fn terminal_controls_are_rendered_inertly() {
        let mut state = UiState::unconfigured();
        state
            .transcript
            .append_exchange("safe\u{1b}[2Jtail\u{202e}spoof".into());
        state
            .transcript
            .complete_message(1, "answer\u{2066}tail".into());
        let rendered = render_to_string(80, 18, &state, &PromptEditor::default());
        assert!(!rendered.contains('\u{1b}'));
        assert!(!rendered.contains('\u{202e}'));
        assert!(!rendered.contains('\u{2066}'));
        assert!(rendered.contains("safe�[2Jtail�spoof"));
        assert!(rendered.contains("answer�tail"));
    }

    #[test]
    fn terminal_sanitizer_preserves_crlf_line_breaks() {
        assert_eq!(
            sanitize_for_terminal("alpha\r\nbeta\rgamma"),
            "alpha\nbeta\ngamma"
        );
    }

    #[test]
    fn terminal_sanitizer_neutralizes_generated_controls_and_bidi_overrides() {
        let config = Config {
            cases: 256,
            failure_persistence: None,
            ..Config::default()
        };
        let rng = TestRng::from_seed(RngAlgorithm::ChaCha, &[0x48; 32]);
        let mut runner = TestRunner::new_with_rng(config, rng);
        let strategy = proptest::collection::vec(any::<char>(), 0..512)
            .prop_map(|characters| characters.into_iter().collect::<String>());

        runner
            .run(&strategy, |source| {
                let sanitized = sanitize_for_terminal(&source);
                let terminal_safe = sanitized.chars().all(|character| {
                    character == '\n'
                        || (!character.is_control() && !crate::is_bidi_control(character))
                });
                prop_assert!(terminal_safe);
                prop_assert!(std::str::from_utf8(sanitized.as_bytes()).is_ok());
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn terminal_sanitizer_neutralizes_named_escape_families() {
        let source = concat!(
            "safe",
            "\u{1b}[2J",
            "\u{1b}]0;owned\u{7}",
            "\u{1b}]8;;https://example.invalid\u{7}link\u{1b}]8;;\u{7}",
            "\u{1b}]52;c;QUJD\u{7}",
            "\u{1b}[?1049h",
            "\u{009b}31m",
            "\u{202e}",
            "tail",
        );
        let sanitized = sanitize_for_terminal(source);

        for control in ['\u{1b}', '\u{7}', '\u{009b}', '\u{202e}'] {
            assert!(!sanitized.contains(control));
        }
        assert!(sanitized.contains("safe"));
        assert!(sanitized.contains("tail"));
    }

    #[test]
    fn tiny_terminal_uses_safe_fallback() {
        let state = UiState::unconfigured();
        let rendered = render_to_string(20, 5, &state, &PromptEditor::default());
        assert!(rendered.contains("terminal too"));
    }

    #[test]
    fn minimum_supported_terminal_renders_without_layout_underflow() {
        let state = UiState::unconfigured();
        let rendered = render_to_string(30, 8, &state, &PromptEditor::default());
        assert!(rendered.contains("ctx"));
        assert!(!rendered.contains("terminal too"));
    }

    #[test]
    fn permission_gate_keeps_tool_context_and_all_choices_at_short_sizes() {
        let mut state = UiState::unconfigured();
        state.view_status = ViewStatus::WaitingForApproval;
        state.pending_approval = Some(PendingApproval {
            call_id: "call-1".into(),
            name: "bash".into(),
            arguments: json!({"command": "rm -rf /tmp/example"}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            safety: "ask".into(),
            grants_allowed: true,
            session_only_yolo: false,
            command_prefix: None,
            prompt_reason: None,
            outside_sandbox: true,
            inspection: None,
        });
        state
            .transcript
            .append_prompt("context-for-approval".into());

        for height in [8, 10, 11, 12] {
            let rendered = render_to_string(80, height, &state, &PromptEditor::default());
            assert!(rendered.contains("Allow bash?"), "{rendered}");
            assert!(rendered.contains("$ rm -rf /tmp/example"), "{rendered}");
            for choice in ["1  Allow once", "2  Deny"] {
                assert!(rendered.contains(choice), "{rendered}");
            }
        }
        // From 11 rows the panel docks below the transcript instead of replacing it.
        let docked = render_to_string(80, 14, &state, &PromptEditor::default());
        assert!(docked.contains("context-for-approval"), "{docked}");
    }

    #[test]
    fn monochrome_decision_panel_marks_the_highlight_without_colour() {
        let mut state = UiState::unconfigured();
        state.view_status = ViewStatus::WaitingForApproval;
        state.pending_approval = Some(PendingApproval {
            call_id: "call-1".into(),
            name: "shell".into(),
            arguments: json!({"command": "ls"}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            safety: "command".into(),
            grants_allowed: true,
            session_only_yolo: false,
            command_prefix: None,
            prompt_reason: None,
            outside_sandbox: false,
            inspection: None,
        });
        let palette = crate::theme::resolve("glass").unwrap().palette(true);
        let mut terminal = Terminal::new(TestBackend::new(60, 10)).unwrap();
        terminal
            .draw(|frame| {
                render_decision_panel(frame, frame.area(), &state, None, Some(1), None, palette);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let row = (0..10)
            .find(|y| {
                (0..60)
                    .map(|x| buffer[(x, *y)].symbol())
                    .collect::<String>()
                    .contains("› 2")
            })
            .expect("highlighted row");
        let marker = (0..60).find(|x| buffer[(*x, row)].symbol() == "›").unwrap();
        assert!(
            buffer[(marker, row)].modifier.contains(Modifier::REVERSED),
            "the monochrome highlight must not rely on colour"
        );
    }

    #[test]
    fn glass_permission_gate_uses_an_opaque_surface() {
        let mut state = UiState::unconfigured();
        state.view_status = ViewStatus::WaitingForApproval;
        state.pending_approval = Some(PendingApproval {
            call_id: "call-1".into(),
            name: "shell".into(),
            arguments: json!({"command": "rm -rf /tmp/example"}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            safety: "ask".into(),
            grants_allowed: true,
            session_only_yolo: false,
            command_prefix: None,
            prompt_reason: None,
            outside_sandbox: false,
            inspection: None,
        });
        let palette = crate::theme::resolve("glass").unwrap().palette(false);
        assert_eq!(palette.base().bg, None);

        let mut terminal = Terminal::new(TestBackend::new(80, 11)).unwrap();
        terminal
            .draw(|frame| {
                render_decision_panel(frame, frame.area(), &state, None, None, None, palette);
            })
            .unwrap();

        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(1, 1)].bg, palette.surface);
        assert_eq!(buffer[(78, 9)].bg, palette.surface);
    }

    #[test]
    fn composer_scrolls_to_prompt_tail_past_u16_columns() {
        let state = UiState::new("fake".into(), None, None);
        let mut editor = PromptEditor::default();
        let prompt = format!("{}TAIL", "x".repeat(70_000));
        editor.replace_range(0..0, &prompt);
        assert_eq!(
            source_display_column_window(&prompt, 70_000, 4).text,
            "TAIL"
        );
        let rendered = render_to_string(40, 14, &state, &editor);
        assert!(rendered.contains("TAIL"));
    }

    #[test]
    fn selecting_a_newline_after_a_full_row_shows_its_cell_before_the_caret_line() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut editor = PromptEditor::default();
        editor.insert_paste("abcd\nx");
        for (code, modifiers) in [
            (KeyCode::Home, KeyModifiers::ALT),
            (KeyCode::End, KeyModifiers::NONE),
            (KeyCode::Right, KeyModifiers::SHIFT),
        ] {
            editor.handle_key(KeyEvent::new(code, modifiers));
        }
        assert_eq!(editor.selection_range(), Some(4..5));
        let layout = composer_layout(&editor, 4);
        assert_eq!(layout.rows.len(), 3);
        assert_eq!(layout.cursor_row, 2);
        let line = styled_composer_line(
            &layout.rows[1],
            &[],
            layout.lines[0].selection.as_ref(),
            4,
            Palette::default(),
        );
        assert_eq!(line.spans[0].content, " ");
        assert_eq!(line.spans[0].style, Palette::default().text_selection());
    }

    #[test]
    fn composer_selection_covers_tabs_wide_graphemes_wraps_and_newlines() {
        let mut editor = PromptEditor::default();
        editor.insert_paste("a\t界e\u{301}\n\nlast");
        editor.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('a'),
            crossterm::event::KeyModifiers::ALT,
        ));
        let layout = composer_layout(&editor, 4);
        assert_eq!(layout.lines[0].selection, Some(0..8));
        assert_eq!(layout.lines[1].selection, Some(0..1));
        for monochrome in [false, true] {
            let palette = crate::theme::default_theme().palette(monochrome);
            for row in &layout.rows {
                let line = styled_composer_line(
                    row,
                    &[],
                    layout.lines[row.logical_row].selection.as_ref(),
                    4,
                    palette,
                );
                for span in line.spans {
                    assert_eq!(span.style, palette.text_selection());
                }
            }
        }
        assert_eq!(editor.text(), "a\t界e\u{301}\n\nlast");
    }

    #[test]
    fn composer_selection_overrides_color_but_keeps_semantic_modifiers() {
        let row = ComposerVisualRow {
            logical_row: 0,
            column_start: 0,
            text: "/theme".into(),
        };
        let palette = Palette::default();
        let line = styled_composer_line(
            &row,
            &[Highlight {
                columns: 0..6,
                kind: PromptHighlightKind::Command,
            }],
            Some(&(1..4)),
            80,
            palette,
        );
        assert_eq!(
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>(),
            "/theme"
        );
        assert_eq!(line.spans[1].content, "the");
        assert_eq!(line.spans[1].style.bg, palette.text_selection().bg);
        assert!(line.spans[1].style.add_modifier.contains(Modifier::BOLD));
        assert_ne!(line.spans[0].style.bg, palette.text_selection().bg);
        assert_ne!(line.spans[2].style.bg, palette.text_selection().bg);
    }

    #[test]
    fn composer_styles_commands_and_project_references_without_changing_geometry() {
        use std::sync::Arc;
        use wisp_protocol::events::{ProjectFileEntry, ProjectFileKind, ProjectFileSnapshot};

        let mut state = UiState::new("fake".into(), None, None);
        state.project_files.snapshot = Some(Arc::new(ProjectFileSnapshot {
            generation: 1,
            entries: vec![ProjectFileEntry {
                path: "src/main.rs".into(),
                kind: ProjectFileKind::File,
            }],
            truncated: false,
        }));
        let mut editor = PromptEditor::default();
        editor.restore_prompt("/theme @src/main.rs @missing");
        let cursor = (editor.cursor_row(), editor.cursor_column());
        let backend = TestBackend::new(80, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut viewport = TranscriptViewport::default();
        let mut row_cache = TranscriptRowCache::default();
        let mut composer_cache = ComposerLayoutCache::default();
        terminal
            .draw(|frame| {
                render_interactive(
                    frame,
                    frame.area(),
                    &state,
                    &mut viewport,
                    &mut row_cache,
                    &mut composer_cache,
                    &editor,
                    &connection(),
                    None,
                    None,
                    true,
                    None,
                    0,
                    Palette::default(),
                    &Bindings::default(),
                    Welcome {
                        logo: LogoChoice::AdalBraille,
                        ..Welcome::default()
                    },
                    None,
                    Motion::default(),
                    StatusTimers::default(),
                    None,
                    None,
                );
            })
            .unwrap();

        let command = style_at_text(terminal.backend(), "/theme").unwrap();
        let resolved = style_at_text(terminal.backend(), "@src/main.rs").unwrap();
        let unresolved = style_at_text(terminal.backend(), "@missing").unwrap();
        assert_eq!(command.0, Palette::default().primary);
        assert!(command.2.contains(Modifier::BOLD));
        assert_eq!(resolved.0, Palette::default().success);
        assert!(resolved.2.contains(Modifier::UNDERLINED));
        assert_eq!(unresolved.0, Palette::default().warning);
        assert!(unresolved.2.contains(Modifier::UNDERLINED));
        assert_eq!((editor.cursor_row(), editor.cursor_column()), cursor);
        assert_eq!(editor.text(), "/theme @src/main.rs @missing");
    }

    #[test]
    fn workspace_label_shortens() {
        let home = Some("/Users/ana");
        assert_eq!(workspace_label("/Users/ana", home), "~");
        assert_eq!(workspace_label("/Users/ana/Wisp", home), "~/Wisp");
        assert_eq!(
            workspace_label("/Users/anabel/Wisp", home),
            "/Users/anabel/Wisp"
        );
        assert_eq!(workspace_label("/srv/wisp", None), "/srv/wisp");
        assert_eq!(
            workspace_label("/Users/ana/work/organization/team/deeply-nested-repo", home),
            "…/deeply-nested-repo"
        );
    }

    #[test]
    fn workspace_parts_are_cleaned() {
        let mut state = UiState::new("fake".into(), None, None);
        state.workspace_cwd = Some("/srv/evil\u{1b}[2Jdir".into());
        state.git_branch = Some(format!("main\u{202e}{}", "x".repeat(60)));
        let parts = footer_workspace_parts(&state);
        assert!(
            parts.iter().all(|part| !part.contains('\u{1b}')),
            "{parts:?}"
        );
        assert!(
            parts.iter().all(|part| !part.contains('\u{202e}')),
            "{parts:?}"
        );
        assert!(parts[1].width() <= BRANCH_MAX_COLUMNS, "{parts:?}");
        assert!(parts[1].ends_with('…'), "{parts:?}");
    }

    #[test]
    fn idle_composer_is_three_rows() {
        let rows = |width: u16| {
            let mut state =
                UiState::new("fake".into(), Some("model-xyz".into()), Some("high".into()));
            state.mode_confirmed = true;
            let mut terminal = Terminal::new(TestBackend::new(width, 30)).unwrap();
            terminal
                .draw(|frame| {
                    render(
                        frame,
                        &state,
                        &mut TranscriptViewport::default(),
                        &mut TranscriptRowCache::default(),
                        &PromptEditor::default(),
                        &connection(),
                        None,
                    );
                })
                .unwrap();
            let buffer = terminal.backend().buffer().clone();
            (0..30)
                .map(|y| {
                    (0..buffer.area.width)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
        };
        let wide = rows(100);
        assert!(wide[26].trim().is_empty(), "{}", wide[26]);
        assert!(wide[27].contains("› Ask Wisp anything"), "{}", wide[27]);
        assert!(wide[28].trim().is_empty(), "{}", wide[28]);
        assert!(wide[29].contains("model-xyz · high"), "{}", wide[29]);
        let narrow = rows(30);
        assert!(narrow[28].trim().is_empty(), "{}", narrow[28]);
        assert!(
            narrow[29].contains("model-xyz") && narrow[29].contains("ctx"),
            "{}",
            narrow[29]
        );
    }

    #[test]
    fn footer_owns_model_identity() {
        let draw = |height: u16| {
            let mut state =
                UiState::new("fake".into(), Some("model-x".into()), Some("high".into()));
            state.mode_confirmed = true;
            state.workspace_cwd = Some("/srv/wisp".into());
            state.git_branch = Some("feat/x".into());
            let mut terminal = Terminal::new(TestBackend::new(100, height)).unwrap();
            terminal
                .draw(|frame| {
                    render(
                        frame,
                        &state,
                        &mut TranscriptViewport::default(),
                        &mut TranscriptRowCache::default(),
                        &PromptEditor::default(),
                        &connection(),
                        None,
                    );
                })
                .unwrap();
            let buffer = terminal.backend().buffer().clone();
            let row = |y: u16| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            };
            (row(height - 2), row(height - 1))
        };

        let (border, footer) = draw(20);
        assert!(border.trim().is_empty(), "{border}");
        for text in ["model-x · high", "feat/x", "ctx"] {
            assert!(footer.contains(text), "{footer}");
        }
        assert!(
            !footer.contains("idle") && !footer.contains("build"),
            "{footer}"
        );
        assert_eq!(footer, draw(12).1);
    }

    #[test]
    fn narrow_footer_drops_branch_then_hints() {
        let footer = |width: u16| {
            let mut state = UiState::new("fake".into(), Some("model-x".into()), None);
            state.workspace_cwd = Some("/srv/wisp".into());
            state.git_branch = Some("feat/footer".into());
            let mut terminal = Terminal::new(TestBackend::new(width, 20)).unwrap();
            terminal
                .draw(|frame| {
                    render(
                        frame,
                        &state,
                        &mut TranscriptViewport::default(),
                        &mut TranscriptRowCache::default(),
                        &PromptEditor::default(),
                        &connection(),
                        None,
                    );
                })
                .unwrap();
            let buffer = terminal.backend().buffer().clone();
            let row = |y: u16| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            };
            row(19)
        };

        let wide_top = footer(100);
        assert!(
            wide_top.contains("wisp") && wide_top.contains("feat/footer"),
            "{wide_top}"
        );
        assert!(
            wide_top.contains("ctx") && wide_top.contains("help"),
            "{wide_top}"
        );
        for width in [60, 40] {
            let compact = footer(width);
            assert!(
                compact.contains("model-x") && compact.contains("ctx"),
                "{compact}"
            );
            assert!(!compact.contains("feat/footer"), "{compact}");
        }
    }

    #[test]
    fn footer_keys_have_no_background() {
        let state = UiState::new("fake".into(), None, None);
        let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
        terminal
            .draw(|frame| {
                render(
                    frame,
                    &state,
                    &mut TranscriptViewport::default(),
                    &mut TranscriptRowCache::default(),
                    &PromptEditor::default(),
                    &connection(),
                    None,
                );
            })
            .unwrap();
        let palette = Palette::default();
        let key = style_at_text(terminal.backend(), "Ctrl+G").unwrap();
        let action = style_at_text(terminal.backend(), " help").unwrap();
        // The key stands out by weight and colour; its background is the footer's own,
        // which a terminal can extend into its padding without drawing a block.
        assert_eq!(key.0, palette.foreground);
        assert!(key.2.contains(Modifier::BOLD));
        assert_eq!(key.1, action.1);
        assert_ne!(key.1, palette.panel);
        assert_eq!(action.0, palette.muted);
    }

    #[test]
    fn composer_marker_tracks_status() {
        let draw = |state: &UiState| {
            let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
            let mut viewport = TranscriptViewport::default();
            let mut row_cache = TranscriptRowCache::default();
            let mut composer_cache = ComposerLayoutCache::default();
            terminal
                .draw(|frame| {
                    render_interactive(
                        frame,
                        frame.area(),
                        state,
                        &mut viewport,
                        &mut row_cache,
                        &mut composer_cache,
                        &PromptEditor::default(),
                        &connection(),
                        None,
                        None,
                        true,
                        None,
                        0,
                        Palette::default(),
                        &Bindings::default(),
                        Welcome {
                            logo: LogoChoice::AdalBraille,
                            ..Welcome::default()
                        },
                        None,
                        Motion::default(),
                        StatusTimers::default(),
                        None,
                        None,
                    );
                })
                .unwrap();
            terminal.backend().clone()
        };
        let color = |backend: &TestBackend, text: &str| style_at_text(backend, text).unwrap().0;
        let palette = Palette::default();
        let mut state = UiState::new("fake".into(), Some("model-x".into()), Some("high".into()));
        // A conversation, so the welcome card's own frame is not on screen.
        state.transcript.append_prompt("hello".into());
        state.context.budget = Some(ContextBudget {
            estimate: ContextEstimate { total_tokens: 8000 },
            observed_tokens: None,
            observed_is_current: false,
            effective_tokens: None,
            accounting_method: ContextAccountingMethod::FullyEstimated,
            context_window: Some(10_000),
            reserve_tokens: 1000,
        });
        let idle = draw(&state);
        assert_eq!(color(&idle, "›"), palette.draft_marker(palette.accent));
        assert_eq!(style_at_text(&idle, "›").unwrap().1, palette.surface);
        assert!(!idle.to_string().contains("╭─"));
        assert!(
            style_at_text(&idle, "high")
                .unwrap()
                .2
                .contains(Modifier::BOLD)
        );
        // Context pressure has a text marker as well as warning ink.
        assert_eq!(color(&idle, "! ctx"), palette.warning);
        // Plan mode tints the marker, and its word keeps the full warning colour.
        state.mode = AgentMode::Plan;
        state.mode_confirmed = true;
        let plan = draw(&state);
        assert_eq!(color(&plan, "›"), palette.draft_marker(palette.warning));
        assert!(
            style_at_text(&plan, "plan")
                .unwrap()
                .2
                .contains(Modifier::BOLD)
        );
        state.mode = AgentMode::Build;
        let build = draw(&state);
        assert_eq!(color(&build, "›"), palette.draft_marker(palette.accent));
        assert!(style_at_text(&build, "plan").is_none());
        state.view_status = ViewStatus::Running;
        state.interaction_status = InteractionStatus::Running;
        state.current_command = Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        });
        assert!(state.editor_editable());
        let running = draw(&state);
        assert_eq!(
            color(&running, "›"),
            palette.draft_marker(palette.secondary)
        );

        state.view_status = ViewStatus::Idle;
        state.interaction_status = InteractionStatus::Idle;
        state.current_command = None;
        state.context.budget.as_mut().unwrap().estimate.total_tokens = 2000;
        let relaxed = draw(&state);
        assert_eq!(color(&relaxed, "ctx ~20%"), palette.footer_text());
        assert!(style_at_text(&relaxed, "! ctx").is_none());
    }

    #[test]
    fn composer_styles_markdown_structure_without_changing_source() {
        let state = UiState::new("fake".into(), None, None);
        let source = "# Heading\n- list with `code`\n```rust\nfn main() {}\n```";
        let mut editor = PromptEditor::default();
        editor.restore_prompt(source);
        let backend = TestBackend::new(80, 14);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut viewport = TranscriptViewport::default();
        let mut row_cache = TranscriptRowCache::default();
        let mut composer_cache = ComposerLayoutCache::default();
        terminal
            .draw(|frame| {
                render_interactive(
                    frame,
                    frame.area(),
                    &state,
                    &mut viewport,
                    &mut row_cache,
                    &mut composer_cache,
                    &editor,
                    &connection(),
                    None,
                    None,
                    true,
                    None,
                    0,
                    Palette::default(),
                    &Bindings::default(),
                    Welcome {
                        logo: LogoChoice::AdalBraille,
                        ..Welcome::default()
                    },
                    None,
                    Motion::default(),
                    StatusTimers::default(),
                    None,
                    None,
                );
            })
            .unwrap();

        let heading = style_at_text(terminal.backend(), "# Heading").unwrap();
        let marker = style_at_text(terminal.backend(), "-").unwrap();
        let inline = style_at_text(terminal.backend(), "code").unwrap();
        let fence = style_at_text(terminal.backend(), "```").unwrap();
        let info = style_at_text(terminal.backend(), "rust").unwrap();
        let body = style_at_text(terminal.backend(), "fn main() {}").unwrap();
        let palette = Palette::default();
        assert_eq!(heading.0, palette.heading_1);
        assert!(heading.2.contains(Modifier::BOLD));
        assert_eq!(marker.0, palette.muted);
        assert!(!marker.2.contains(Modifier::BOLD));
        assert_eq!(inline.0, palette.code);
        assert!(inline.2.contains(Modifier::BOLD));
        assert_eq!(fence.0, palette.secondary);
        assert!(fence.2.contains(Modifier::BOLD));
        assert_eq!(info.0, palette.accent);
        assert!(info.2.contains(Modifier::ITALIC));
        assert_eq!(body.0, palette.secondary);
        assert_eq!(editor.text(), source);
    }

    #[test]
    fn monochrome_and_wrapped_composer_highlights_keep_non_color_semantics() {
        let row = ComposerVisualRow {
            logical_row: 0,
            column_start: 5,
            text: "missing".into(),
        };
        let line = styled_composer_line(
            &row,
            &[Highlight {
                columns: 0..12,
                kind: PromptHighlightKind::UnresolvedPath,
            }],
            None,
            80,
            crate::theme::default_theme().palette(true),
        );
        assert_eq!(line.spans[0].content, "missing");
        assert!(
            line.spans[0]
                .style
                .add_modifier
                .contains(Modifier::UNDERLINED | Modifier::DIM)
        );
    }

    #[test]
    fn folded_multiline_drafts_do_not_highlight_commands_as_executable() {
        let mut state = UiState::new("fake".into(), None, None);
        state.command_catalog = Some(std::sync::Arc::from([
            wisp_protocol::events::CommandDescriptor {
                name: "help".into(),
                description: String::new(),
                slash_command: "/help".into(),
                slash_aliases: Vec::new(),
                order: 0,
            },
        ]));
        let mut editor = PromptEditor::default();
        editor.insert_paste(&format!("/help {}\ncontinued", "x".repeat(2_001)));
        let layout = composer_layout(&editor, 80);
        let context = prompt_highlighting::Context::new(state.command_catalog.as_deref(), None)
            .with_skills(state.skills.snapshot.as_deref());
        let highlights = prompt_highlighting::line_highlights(
            &layout.lines[0].text,
            layout.lines[0].truncated,
            0,
            layout.raw_line_count,
            &context,
        );

        assert!(highlights.is_empty());
        assert_eq!(layout.raw_line_count, 2);
    }

    #[test]
    fn composer_renders_large_paste_marker_from_display_projection() {
        let state = UiState::new("fake".into(), None, None);
        let mut editor = PromptEditor::default();
        let raw = format!("{}\nTAIL", "界".repeat(2_001));
        editor.insert_paste(&raw);

        let rendered = render_to_string(80, 14, &state, &editor);
        assert!(rendered.contains("Pasted content #1"));
        assert!(!rendered.contains("TAIL"));
        assert_eq!(editor.text(), raw);
    }

    #[test]
    fn composer_layout_wraps_tabs_wide_text_and_a_full_cursor_row() {
        for (prompt, width, expected) in [
            ("ab界c", 4, vec!["ab界", "c"]),
            ("abc\tz", 4, vec!["abc ", "z"]),
            ("abc界xyz", 4, vec!["abc", "界xy", "z"]),
            ("alpha beta tail", 10, vec!["alpha ", "beta tail"]),
            ("abcd", 4, vec!["abcd", ""]),
        ] {
            let mut editor = PromptEditor::default();
            editor.restore_prompt(prompt);
            let projection = editor.projection();
            let layout = composer_layout(&editor, width);
            assert_eq!(
                layout
                    .rows
                    .iter()
                    .map(|row| row.text.as_str())
                    .collect::<Vec<_>>(),
                expected
            );
            assert_eq!(
                composer_visual_row_count(&projection, width),
                layout.rows.len()
            );
            assert_eq!(layout.cursor_row, layout.rows.len() - 1);
            assert!(layout.cursor_column < width);
            assert_eq!(editor.text(), prompt);
        }
    }

    #[test]
    fn composer_layout_cache_reuses_large_unfolded_drafts_until_inputs_change() {
        let mut editor = PromptEditor::default();
        editor.replace_range(0..0, &"x".repeat(70_000));
        let mut cache = ComposerLayoutCache::default();

        assert!(cache.layout(&editor, 40).rows.len() > 1_000);
        assert_eq!(cache.rebuilds(), 1);
        assert!(cache.layout(&editor, 40).rows.len() > 1_000);
        assert_eq!(cache.rebuilds(), 1);

        editor.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Left,
            crossterm::event::KeyModifiers::NONE,
        ));
        cache.layout(&editor, 40);
        assert_eq!(cache.rebuilds(), 2);
        cache.layout(&editor, 39);
        assert_eq!(cache.rebuilds(), 3);
    }

    #[test]
    fn composer_window_aligns_start_to_wide_grapheme_boundary() {
        let line = format!("{}TAIL", "🙂".repeat(35_000));
        let width = 38;
        let requested_start = line.width().saturating_sub(width - 1);
        let window = source_display_column_window(&line, requested_start, width);
        assert!(window.effective_start >= requested_start);
        assert!(line.width().saturating_sub(window.effective_start) < width);
        assert!(window.text.ends_with("TAIL"));
    }

    #[test]
    fn composer_window_expands_only_visible_tabs() {
        let line = format!("{}A\tB", "x".repeat(70_000));
        let window = source_display_column_window(&line, 70_000, 8);
        assert_eq!(window.text, "A   B");
    }

    #[test]
    fn composer_window_slices_inside_visible_tabs() {
        let window = source_display_column_window("A\tB", 2, 3);
        assert_eq!(window.effective_start, 2);
        assert_eq!(window.text, "  B");
    }

    #[test]
    fn transcript_title_reports_unseen_output_while_anchored() {
        let mut state = UiState::unconfigured();
        state.transcript.append_exchange("prompt".into());
        state.transcript.start_message(1);
        state
            .transcript
            .append_message_delta(1, &("history\n".repeat(50)));
        let backend = TestBackend::new(80, 18);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut viewport = TranscriptViewport::default();
        let mut row_cache = TranscriptRowCache::default();
        terminal
            .draw(|frame| {
                render(
                    frame,
                    &state,
                    &mut viewport,
                    &mut row_cache,
                    &PromptEditor::default(),
                    &connection(),
                    None,
                );
            })
            .unwrap();
        viewport.reduce(
            crate::transcript_view::TranscriptViewAction::PageUp,
            &state.transcript,
            &mut row_cache,
        );
        state.transcript.append_message_delta(1, "new output");
        viewport.reduce(
            crate::transcript_view::TranscriptViewAction::OutputChanged,
            &state.transcript,
            &mut row_cache,
        );

        terminal
            .draw(|frame| {
                render(
                    frame,
                    &state,
                    &mut viewport,
                    &mut row_cache,
                    &PromptEditor::default(),
                    &connection(),
                    None,
                );
            })
            .unwrap();

        let screen = terminal.backend().to_string();
        assert!(screen.contains("↓ new output · Ctrl+End"), "{screen}");
        assert!(!screen.contains("new ↓"), "{screen}");
    }

    #[test]
    fn transcript_title_reports_an_evicted_newer_tail() {
        let mut state = UiState::unconfigured();
        state.transcript.append_prompt("retained".into());
        state.history.tail_evicted = true;
        let backend = TestBackend::new(80, 18);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut viewport = TranscriptViewport::default();
        let mut row_cache = TranscriptRowCache::default();

        terminal
            .draw(|frame| {
                render(
                    frame,
                    &state,
                    &mut viewport,
                    &mut row_cache,
                    &PromptEditor::default(),
                    &connection(),
                    None,
                );
            })
            .unwrap();

        assert!(terminal.backend().to_string().contains("more ↓"));
    }

    fn observe_mcp_call(
        state: &mut UiState,
        call_id: &str,
        tool: &str,
        id: &str,
    ) -> crate::transcript::TranscriptEntryId {
        state
            .transcript
            .observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: call_id.into(),
                name: format!("mcp__linear__{tool}"),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: json!({"id": id}),
            })
    }

    fn finish_call(state: &mut UiState, call_id: &str, name: &str) {
        let mut result = tool_result(call_id, "ok");
        result.name = name.into();
        state.transcript.observe_tool_result(result);
    }

    fn draw_cards(state: &UiState, cache: &mut TranscriptRowCache) -> String {
        // Fit the expanded command fixture as well as its collapsed summaries.
        let mut terminal = Terminal::new(TestBackend::new(100, 32)).unwrap();
        terminal
            .draw(|frame| {
                render(
                    frame,
                    state,
                    &mut TranscriptViewport::default(),
                    cache,
                    &PromptEditor::default(),
                    &connection(),
                    None,
                );
            })
            .unwrap();
        terminal.backend().to_string()
    }

    #[test]
    fn consecutive_tools_group_without_merging_different_tools() {
        let mut state = UiState::unconfigured();
        state.transcript.append_prompt("plan".into());
        observe_mcp_call(&mut state, "l1", "list_issues", "HY-0");
        finish_call(&mut state, "l1", "mcp__linear__list_issues");
        for (call_id, tool, id) in [
            ("g1", "get_issue", "HY-1"),
            ("g2", "get_issue", "HY-2"),
            ("g3", "get_issue", "HY-3"),
            ("s1", "save_issue", "HY-4"),
            ("s2", "save_issue", "HY-5"),
        ] {
            observe_mcp_call(&mut state, call_id, tool, id);
            finish_call(&mut state, call_id, &format!("mcp__linear__{tool}"));
        }
        for (call_id, command) in [("b1", "cargo fmt"), ("b2", "cargo test")] {
            state
                .transcript
                .observe_tool_call(crate::tool_cards::ToolCallInput {
                    call_id: call_id.into(),
                    name: "bash".into(),
                    detail_source: crate::tool_detail::ToolDetailSource::None,
                    arguments: json!({"command": command}),
                });
            finish_call(&mut state, call_id, "bash");
        }
        let first = state.transcript.entries()[7].id;
        let mut cache = TranscriptRowCache::medium();
        let screen = draw_cards(&state, &mut cache);
        assert!(
            // The preview uses each command's own row text.
            screen.contains("Ran 2 commands · cargo fmt, cargo test"),
            "{screen}"
        );
        assert_eq!(screen.matches("cargo fmt").count(), 1, "{screen}");
        cache.fold_mut().expand_group(first);
        let screen = draw_cards(&state, &mut cache);
        assert!(screen.contains("• Listed Linear issues"), "{screen}");
        assert!(screen.contains("• Read Linear issue · 3 times"), "{screen}");
        assert!(
            screen.contains("• Called linear/save_issue · 2 times"),
            "{screen}"
        );
        // Expanding the group reveals every command's individual row.
        assert!(
            screen.contains("cargo fmt") && screen.contains("cargo test"),
            "{screen}"
        );
    }

    #[test]
    fn list_issues_with_and_without_query_stay_separate_groups() {
        let mut state = UiState::unconfigured();
        state.transcript.append_prompt("plan".into());
        for (call_id, args) in [
            ("q1", json!({"query": "astro"})),
            ("q2", json!({"query": "tui"})),
            ("l1", json!({})),
            ("l2", json!({})),
        ] {
            state
                .transcript
                .observe_tool_call(crate::tool_cards::ToolCallInput {
                    call_id: call_id.into(),
                    name: "mcp__linear__list_issues".into(),
                    detail_source: crate::tool_detail::ToolDetailSource::None,
                    arguments: args,
                });
            finish_call(&mut state, call_id, "mcp__linear__list_issues");
        }
        let screen = draw_cards(&state, &mut TranscriptRowCache::medium());
        assert!(
            screen.contains("• Searched Linear issues · 2 times"),
            "{screen}"
        );
        assert!(
            screen.contains("• Listed Linear issues · 2 times"),
            "{screen}"
        );
    }

    #[test]
    fn mcp_group_draws_verb() {
        let mut state = UiState::unconfigured();
        state.transcript.append_prompt("plan".into());
        for (call_id, id) in [("g1", "HY-1"), ("g2", "HY-2")] {
            observe_mcp_call(&mut state, call_id, "get_issue", id);
            finish_call(&mut state, call_id, "mcp__linear__get_issue");
        }
        let mut terminal = Terminal::new(TestBackend::new(100, 12)).unwrap();
        terminal
            .draw(|frame| {
                render(
                    frame,
                    &state,
                    &mut TranscriptViewport::default(),
                    &mut TranscriptRowCache::medium(),
                    &PromptEditor::default(),
                    &connection(),
                    None,
                );
            })
            .unwrap();
        let palette = Palette::default();
        let (verb_fg, _, verb) = style_at_text(terminal.backend(), "Read ").unwrap();
        assert_eq!(
            Some(verb_fg),
            palette
                .action_verb(ActionFamily::Exploration, ActionMark::Done)
                .fg
        );
        assert!(!verb.contains(Modifier::BOLD));
        let (marker_fg, _, _) = style_at_text(terminal.backend(), "•").unwrap();
        assert_eq!(marker_fg, palette.muted);
    }

    #[test]
    fn mcp_fallback_group_draws_called_verb() {
        let mut state = UiState::unconfigured();
        state.transcript.append_prompt("plan".into());
        for (call_id, id) in [("s1", "HY-1"), ("s2", "HY-2")] {
            observe_mcp_call(&mut state, call_id, "save_issue", id);
            finish_call(&mut state, call_id, "mcp__linear__save_issue");
        }
        let mut terminal = Terminal::new(TestBackend::new(100, 12)).unwrap();
        terminal
            .draw(|frame| {
                render(
                    frame,
                    &state,
                    &mut TranscriptViewport::default(),
                    &mut TranscriptRowCache::medium(),
                    &PromptEditor::default(),
                    &connection(),
                    None,
                );
            })
            .unwrap();
        let palette = Palette::default();
        let (verb_fg, _, verb) = style_at_text(terminal.backend(), "Called ").unwrap();
        assert_eq!(verb_fg, palette.secondary);
        assert!(verb.contains(Modifier::BOLD));
    }

    #[test]
    fn stacked_tool_verbs_render_per_tool_hues_and_error_override() {
        let mut state = UiState::unconfigured();
        state.transcript.append_prompt("check".into());
        for (call_id, name, arguments) in [
            ("r1", "read", json!({"path": "a.rs"})),
            (
                "e1",
                "edit",
                json!({"path": "b.rs", "old": "x", "new": "y"}),
            ),
        ] {
            state
                .transcript
                .observe_tool_call(crate::tool_cards::ToolCallInput {
                    call_id: call_id.into(),
                    name: name.into(),
                    detail_source: crate::tool_detail::ToolDetailSource::None,
                    arguments,
                });
            finish_call(&mut state, call_id, name);
        }
        state
            .transcript
            .observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: "b1".into(),
                name: "bash".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: json!({"command": "cargo test"}),
            });
        let mut failed = tool_result("b1", "Command exited with code 1");
        failed.name = "bash".into();
        failed.is_error = true;
        failed.exit_code = Some(1);
        failed.output_has_exit_status = true;
        state.transcript.observe_tool_result(failed);

        let mut terminal = Terminal::new(TestBackend::new(100, 16)).unwrap();
        terminal
            .draw(|frame| {
                render(
                    frame,
                    &state,
                    &mut TranscriptViewport::default(),
                    &mut TranscriptRowCache::medium(),
                    &PromptEditor::default(),
                    &connection(),
                    None,
                );
            })
            .unwrap();

        let palette = Palette::default();
        let (read_fg, read_bg, read_mod) = style_at_text(terminal.backend(), "Read ").unwrap();
        let (edit_fg, edit_bg, edit_mod) = style_at_text(terminal.backend(), "Edited ").unwrap();
        let (bash_fg, bash_bg, bash_mod) = style_at_text(terminal.backend(), "Ran ").unwrap();
        assert_eq!(
            Some(read_fg),
            palette
                .action_verb(ActionFamily::Exploration, ActionMark::Done)
                .fg
        );
        assert_eq!(edit_fg, palette.heading_2);
        assert_ne!(read_fg, edit_fg);
        assert_eq!(bash_fg, palette.error);
        assert_eq!(read_bg, palette.background);
        assert_eq!(edit_bg, palette.background);
        assert_eq!(bash_bg, palette.background);
        assert!(!read_mod.contains(Modifier::BOLD));
        assert!(edit_mod.contains(Modifier::BOLD));
        assert!(bash_mod.contains(Modifier::BOLD));

        // Selected CardAction keeps a readable per-tool hue on the selected band.
        let selected_row = TranscriptRow {
            anchor: RowAnchor {
                entry_id: TranscriptEntryId::from_raw(1),
                position: crate::transcript_view::RowPosition::Header,
            },
            role: TranscriptRole::Tool,
            kind: TranscriptRowKind::CardAction,
            tone: TranscriptRowTone::Action(ActionFamily::Exploration, ActionMark::Done),
            spans: vec![
                crate::markdown::TranscriptSpan {
                    link: None,
                    text: "• ".into(),
                    affinity: crate::markdown::SourceAffinity::default(),
                    style: TranscriptSpanStyle {
                        inline: InlineStyle::ToolStatus,
                        ..TranscriptSpanStyle::default()
                    },
                },
                crate::markdown::TranscriptSpan {
                    link: None,
                    text: "Read".into(),
                    affinity: crate::markdown::SourceAffinity::default(),
                    style: TranscriptSpanStyle {
                        inline: InlineStyle::ToolName,
                        ..TranscriptSpanStyle::default()
                    },
                },
                crate::markdown::TranscriptSpan {
                    link: None,
                    text: "  a.rs".into(),
                    affinity: crate::markdown::SourceAffinity::default(),
                    style: TranscriptSpanStyle {
                        inline: InlineStyle::ToolPath,
                        ..TranscriptSpanStyle::default()
                    },
                },
            ],
            gutter: RowGutter::None,
            group_gutter: RowGutter::None,
            fold_hint: crate::transcript_view::FoldHint::None,
            fold_arrow: None,
            trailing: None,
            live_timer: false,
            image: None,
        };
        let mut selected_term = Terminal::new(TestBackend::new(40, 2)).unwrap();
        selected_term
            .draw(|frame| {
                render_transcript_row(
                    frame,
                    Rect::new(0, 0, 40, 1),
                    selected_row.clone(),
                    true,
                    false,
                    palette,
                    None,
                    None,
                    None,
                    None,
                    &mut Vec::new(),
                    &mut Vec::new(),
                );
                let mut evidence_row = selected_row.clone();
                evidence_row.kind = TranscriptRowKind::Evidence;
                evidence_row.tone =
                    TranscriptRowTone::Action(ActionFamily::External, ActionMark::Done);
                evidence_row.spans[1].text = "Searched".into();
                render_transcript_row(
                    frame,
                    Rect::new(0, 1, 40, 1),
                    evidence_row,
                    false,
                    false,
                    palette,
                    None,
                    None,
                    None,
                    None,
                    &mut Vec::new(),
                    &mut Vec::new(),
                );
            })
            .unwrap();
        let (sel_fg, sel_bg, sel_mod) = style_at_text(selected_term.backend(), "Read ").unwrap();
        assert_eq!(sel_bg, palette.selected);
        assert!(!sel_mod.contains(Modifier::BOLD));
        assert!(crate::theme::contrast_ratio(sel_fg, palette.selected) >= 4.5);

        let (ev_fg, ev_bg, ev_mod) = style_at_text(selected_term.backend(), "Searched ").unwrap();
        assert_eq!(ev_fg, palette.secondary);
        assert_eq!(ev_bg, palette.background);
        assert!(ev_mod.contains(Modifier::BOLD));
    }

    #[test]
    fn live_call_leads_header() {
        let mut state = UiState::unconfigured();
        state.transcript.append_prompt("plan".into());
        observe_mcp_call(&mut state, "g1", "get_issue", "HY-1");
        finish_call(&mut state, "g1", "mcp__linear__get_issue");
        observe_mcp_call(&mut state, "g2", "get_issue", "HY-2");
        let mut cache = TranscriptRowCache::medium();
        let screen = draw_cards(&state, &mut cache);
        assert!(
            screen.contains("Reading Linear issue HY-2 · 2 calls · 1 succeeded · 1 pending"),
            "{screen}"
        );
        // The cached header follows a later member's result.
        finish_call(&mut state, "g2", "mcp__linear__get_issue");
        let screen = draw_cards(&state, &mut cache);
        assert!(screen.contains("• Read Linear issue · 2 times"), "{screen}");
        assert!(!screen.contains("pending"), "{screen}");
    }

    #[test]
    fn approval_keeps_pending_words() {
        let mut state = UiState::unconfigured();
        state.transcript.append_prompt("plan".into());
        observe_mcp_call(&mut state, "s1", "save_issue", "HY-1");
        finish_call(&mut state, "s1", "mcp__linear__save_issue");
        state
            .transcript
            .observe_approval_requested(crate::tool_cards::ToolCallInput {
                call_id: "s2".into(),
                name: "mcp__linear__save_issue".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: json!({"id": "HY-2"}),
            });
        let screen = draw_cards(&state, &mut TranscriptRowCache::medium());
        assert!(
            screen.contains(
                "? Call linear/save_issue · HY-2 · 2 calls · 1 succeeded · 1 awaiting approval"
            ),
            "{screen}"
        );
    }

    #[test]
    fn narrow_group_keeps_count() {
        let mut state = UiState::unconfigured();
        state.transcript.append_prompt("plan".into());
        for call_id in ["c1", "c2", "c3"] {
            observe_mcp_call(&mut state, call_id, "create_pull_request_review", "1");
            finish_call(
                &mut state,
                call_id,
                "mcp__linear__create_pull_request_review",
            );
        }
        let mut terminal = Terminal::new(TestBackend::new(36, 12)).unwrap();
        terminal
            .draw(|frame| {
                render(
                    frame,
                    &state,
                    &mut TranscriptViewport::default(),
                    &mut TranscriptRowCache::medium(),
                    &PromptEditor::default(),
                    &connection(),
                    None,
                );
            })
            .unwrap();
        let screen = terminal.backend().to_string();
        assert!(screen.contains("• Called linear/… · 3 times"), "{screen}");
    }

    #[test]
    fn group_preview_counts_hidden_members() {
        let mut state = UiState::unconfigured();
        state.transcript.append_prompt("check".into());
        for (call_id, command) in [
            ("b1", "git status"),
            ("b2", "git diff --stat"),
            ("b3", "git log -1"),
            ("b4", "git branch --show-current"),
            ("b5", "git remote -v"),
        ] {
            state
                .transcript
                .observe_tool_call(crate::tool_cards::ToolCallInput {
                    call_id: call_id.into(),
                    name: "bash".into(),
                    detail_source: crate::tool_detail::ToolDetailSource::None,
                    arguments: json!({"command": command}),
                });
            finish_call(&mut state, call_id, "bash");
        }
        let screen = |width| {
            let mut terminal = Terminal::new(TestBackend::new(width, 12)).unwrap();
            terminal
                .draw(|frame| {
                    render(
                        frame,
                        &state,
                        &mut TranscriptViewport::default(),
                        &mut TranscriptRowCache::medium(),
                        &PromptEditor::default(),
                        &connection(),
                        None,
                    );
                })
                .unwrap();
            terminal.backend().to_string()
        };
        let wide = screen(80);
        assert!(
            wide.contains("Ran 5 commands · git status, git diff --stat +3"),
            "{wide}"
        );
        let narrow = screen(31);
        assert!(narrow.contains("Ran 5 commands"), "{narrow}");
        assert!(!narrow.contains("git status"), "{narrow}");
    }

    #[test]
    fn group_preview_is_relative() {
        let mut state = UiState::unconfigured();
        state.transcript.append_prompt("look".into());
        state.transcript.set_tool_cwd("/repo");
        for (call_id, path) in [("r1", "/repo/src/a.rs"), ("r2", "/repo/src/b.rs")] {
            state
                .transcript
                .observe_tool_call(crate::tool_cards::ToolCallInput {
                    call_id: call_id.into(),
                    name: "read".into(),
                    detail_source: crate::tool_detail::ToolDetailSource::None,
                    arguments: json!({"path": path}),
                });
            finish_call(&mut state, call_id, "read");
        }
        let screen = draw_cards(&state, &mut TranscriptRowCache::medium());
        assert!(
            screen.contains("Explored 2 files · src/a.rs, src/b.rs"),
            "{screen}"
        );
    }

    #[test]
    fn preview_counts_unknown_members() {
        let mut state = UiState::unconfigured();
        state.transcript.append_prompt("look".into());
        state
            .transcript
            .observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: "r1".into(),
                name: "read".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: json!({"path": "src/a.rs"}),
            });
        finish_call(&mut state, "r1", "read");
        // A result with no call event leaves its arguments unknown.
        finish_call(&mut state, "r2", "read");
        let mut cache = TranscriptRowCache::medium();
        let screen = draw_cards(&state, &mut cache);
        assert!(
            screen.contains("Explored 2 files · src/a.rs +1"),
            "{screen}"
        );
    }

    #[test]
    fn complete_replacement_keeps_nearest_context() {
        let (screen, backend) = render_edit_card(
            json!({
                "path": "config.rs",
                "edits": [{
                    "oldText": "outer\nbefore\ntimeout = 30\nretries = 2\nafter\nend\n",
                    "newText": "outer\nbefore\ntimeout = 60\nretries = 3\nafter\nend\n"
                }]
            }),
            80,
        );
        let palette = Palette::default();
        assert_eq!(style_at_text(&backend, "before").unwrap().0, palette.muted);
        assert_eq!(style_at_text(&backend, "+2").unwrap().0, palette.success);
        assert_eq!(style_at_text(&backend, "-2").unwrap().0, palette.error);
        assert!(
            screen
                .lines()
                .any(|line| line.contains("config.rs · fragment lines")
                    && line.ends_with("+2 -2   \"")),
            "{screen}"
        );
        for line in [
            "before",
            "− timeout = 30",
            "− retries = 2",
            "+ timeout = 60",
            "+ retries = 3",
            "after",
        ] {
            assert!(screen.contains(line), "{screen}");
        }
        assert!(
            !screen.contains("outer") && !screen.contains("more changed"),
            "{screen}"
        );
    }

    #[test]
    fn crlf_replacement_fits_six_rows() {
        let (screen, _) = render_edit_card(
            json!({"path": "options.txt", "edits": [{
                "oldText": "one\r\ntwo\r\nthree\r\n",
                "newText": "four\r\nfive\r\nsix\r\n"
            }]}),
            80,
        );
        assert!(
            screen.contains("− three") && screen.contains("+ six"),
            "{screen}"
        );
        assert!(!screen.contains("more changed"), "{screen}");
    }

    #[test]
    fn narrow_diff_prioritizes_counts() {
        let (screen, _) = render_edit_card(
            json!({
                "path": "config.rs",
                "edits": [{
                    "oldText": format!("{}\n", "a".repeat(100)).repeat(10),
                    "newText": format!("{}\n", "b".repeat(100)).repeat(10)
                }]
            }),
            30,
        );
        assert!(screen.contains("+10 -10"), "{screen}");
        assert!(screen.contains("20 more"), "{screen}");
    }

    #[test]
    fn large_replacements_show_both_sides() {
        use std::fmt::Write as _;
        let old_text = format!(
            "keep\n{}",
            (0..9).fold(String::new(), |mut lines, line| {
                let _ = writeln!(lines, "old {line}");
                lines
            })
        );
        let new_text = format!(
            "keep\n{}",
            (0..9).fold(String::new(), |mut lines, line| {
                let _ = writeln!(lines, "new {line}");
                lines
            })
        );
        let (screen, backend) = render_file_card(
            "edit",
            json!({
                "path": "notes.txt",
                "edits": [{"oldText": old_text, "newText": new_text}]
            }),
            None,
            false,
            80,
        );
        let palette = Palette::default().inline_diff();
        assert!(!screen.contains("keep"), "{screen}");
        assert!(
            screen.contains("− old 2") && screen.contains("+ new 2"),
            "{screen}"
        );
        assert_eq!(
            style_at_text(&backend, "12 more changed lines").map(|style| (style.0, style.1)),
            Some((palette.secondary, palette.background)),
            "{screen}"
        );
        assert_eq!(
            style_at_text(&backend, "− old 0").map(|style| style.1),
            Some(palette.deletion_background),
            "{screen}"
        );
    }

    #[test]
    fn cut_diff_preview_keeps_line_styles() {
        use std::fmt::Write as _;
        let content = (0..30).fold(String::new(), |mut lines, line| {
            let _ = writeln!(lines, "line {line}");
            lines
        });
        for width in [80, 200] {
            for additions in [true, false] {
                let (name, arguments, background) = if additions {
                    (
                        "write",
                        json!({"path": "notes.txt", "content": content}),
                        Palette::default().inline_diff().addition_background,
                    )
                } else {
                    (
                        "edit",
                        json!({
                            "path": "notes.txt",
                            "edits": [{"oldText": content, "newText": ""}]
                        }),
                        Palette::default().inline_diff().deletion_background,
                    )
                };
                let (screen, backend) = render_file_card(name, arguments, None, additions, width);
                assert!(screen.contains("24 more changed lines"), "{screen}");
                let expected = style_at_text(&backend, "line 0").unwrap();
                assert_eq!(expected.1, background, "{screen}");
                // The final visible lines keep the same text and background colors
                // as the rest of the preview, on both normal and wide terminals.
                for line in ["line 1", "line 2", "line 3", "line 4", "line 5"] {
                    assert_eq!(style_at_text(&backend, line), Some(expected), "{screen}");
                }
            }
        }
    }

    #[test]
    fn shell_output_is_framed() {
        let draw = |lines: usize| {
            let mut state = UiState::unconfigured();
            state.transcript.append_prompt("run".into());
            let card = state
                .transcript
                .observe_tool_call(crate::tool_cards::ToolCallInput {
                    call_id: "b1".into(),
                    name: "bash".into(),
                    detail_source: crate::tool_detail::ToolDetailSource::None,
                    arguments: json!({"command": "cargo test"}),
                });
            let body = (0..lines)
                .map(|line| format!("line {line}"))
                .collect::<Vec<_>>()
                .join("\n");
            let mut result = tool_result("b1", &format!("Command exited with code 3: {body}"));
            result.name = "bash".into();
            result.exit_code = Some(3);
            result.output_has_exit_status = true;
            if lines > 500 {
                // Like the live event: the output and its tail are both cut to 500
                // lines, while the source counts still describe all of it.
                let keep = |range: std::ops::Range<usize>| {
                    range
                        .map(|line| format!("line {line}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                result.output = format!("Command exited with code 3: {}", keep(0..500));
                result.output_tail = Some(keep(lines - 500..lines));
            }
            state.transcript.observe_tool_result(result);
            let mut cache = TranscriptRowCache::default();
            cache.fold_mut().expand(card);
            let mut terminal = Terminal::new(TestBackend::new(100, 32)).unwrap();
            terminal
                .draw(|frame| {
                    render(
                        frame,
                        &state,
                        &mut TranscriptViewport::default(),
                        &mut cache,
                        &PromptEditor::default(),
                        &connection(),
                        None,
                    );
                })
                .unwrap();
            terminal.backend().clone()
        };
        let palette = Palette::default();

        // Short output loses the completion envelope and closes with the exit status.
        let short = draw(3);
        let text = short.to_string();
        assert!(!text.contains("Command exited with code 3"), "{text}");
        assert!(text.contains(" · exit 3"), "{text}");
        // The action line already names the command, so the output opens the details.
        assert!(text.contains("   └ line 0"), "{text}");
        assert_eq!(style_at_text(&short, "line 0").unwrap().1, palette.surface);
        // Both the action and footer now name the exit. Check the footer's text cell,
        // not its unfilled gutter or the first (action-line) occurrence.
        let buf = short.buffer();
        let (x, y) = (0..buf.area.height)
            .find_map(|y| {
                let line = (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>();
                let byte = line.find("     exit 3")? + "     ".len();
                Some((u16::try_from(line[..byte].chars().count()).unwrap(), y))
            })
            .unwrap();
        assert_eq!(buf[(x, y)].bg, palette.surface);

        // A long tail counts the lines above it instead of the bytes.
        let long = draw(40);
        let text = long.to_string();
        assert!(text.contains("32 earlier lines"), "{text}");
        assert!(!text.contains("bytes omitted"), "{text}");
        assert!(text.contains("line 39"), "{text}");
        assert!(text.contains("exit 3"), "{text}");
        // The start of the retained tail stays readable beside the omission note.
        for line in ["line 32", "line 33", "line 34", "line 35"] {
            let (foreground, background, modifiers) = style_at_text(&long, line).unwrap();
            assert_eq!(foreground, palette.foreground, "{line}");
            assert_eq!(background, palette.surface, "{line}");
            assert!(!modifiers.contains(Modifier::DIM), "{line}");
        }
        assert_eq!(
            style_at_text(&long, "32 earlier lines").unwrap().0,
            palette.muted
        );

        // Lines the projected tail already dropped still count.
        let projected = draw(600).to_string();
        assert!(projected.contains("492 earlier lines"), "{projected}");
    }

    #[test]
    fn verbs_share_a_column() {
        let mut state = UiState::unconfigured();
        state.transcript.append_prompt("run".into());
        for (call_id, command) in [("b1", "cargo fmt"), ("b2", "cargo check")] {
            state
                .transcript
                .observe_tool_call(crate::tool_cards::ToolCallInput {
                    call_id: call_id.into(),
                    name: "bash".into(),
                    detail_source: crate::tool_detail::ToolDetailSource::None,
                    arguments: json!({"command": command}),
                });
            finish_call(&mut state, call_id, "bash");
        }
        state
            .transcript
            .observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: "r1".into(),
                name: "read".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: json!({"path": "README.md"}),
            });
        finish_call(&mut state, "r1", "read");
        let screen = draw_cards(&state, &mut TranscriptRowCache::medium());
        let column = |needle: &str| {
            let line = screen
                .lines()
                .find(|line| line.contains(needle))
                .unwrap_or_else(|| panic!("missing {needle:?}: {screen}"));
            line[..line.find(needle).unwrap()].chars().count()
        };
        // A group and a single card start their verbs in the same column.
        assert_eq!(
            column("Ran 2 commands"),
            column("Read README.md"),
            "{screen}"
        );
    }

    #[test]
    fn finished_rows_show_duration() {
        let mut state = UiState::unconfigured();
        state.transcript.append_prompt("run".into());
        state
            .transcript
            .observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: "b1".into(),
                name: "bash".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: json!({"command": "cargo test"}),
            });
        let mut result = tool_result("b1", "ok");
        result.name = "bash".into();
        result.duration_ms = Some(252_000);
        state.transcript.observe_tool_result(result);
        let screen = draw_cards(&state, &mut TranscriptRowCache::default());
        // The duration occupies the rightmost columns of the action row.
        let row = screen
            .lines()
            .find(|line| line.contains("cargo test"))
            .expect("action row");
        assert!(!row.contains("· 4m 12s"), "{screen}");
        assert!(
            row.contains("Ran cargo test  ")
                && row.trim_end_matches([' ', '"']).ends_with("4m 12s"),
            "{screen}"
        );
    }

    #[test]
    fn rail_tracks_the_prompt_through_approval_steering_and_cancellation() {
        use crate::transcript::{RunOutcome, RunResult};
        for outcome in [
            RunOutcome::Completed,
            RunOutcome::Failed,
            RunOutcome::Cancelled,
        ] {
            let mut state = running_state();
            let prompt = state.run_progress.unwrap().prompt;
            let index = state.transcript.entry_index(prompt);
            state.view_status = ViewStatus::WaitingForApproval;
            assert_eq!(active_prompt_index(&state), index);
            state.view_status = ViewStatus::Running;
            state
                .transcript
                .append_injected_prompt("steer".into(), None, vec![]);
            state.cancel_requested = outcome == RunOutcome::Cancelled;
            assert_eq!(active_prompt_index(&state), index);
            assert!(state.transcript.attach_run_result(
                prompt,
                RunResult {
                    duration_ms: Some(100),
                    outcome,
                }
            ));
            // The command can still be syncing history after the terminal event.
            assert_eq!(active_prompt_index(&state), None);
        }
        let mut state = running_state();
        state.current_command.as_mut().unwrap().command_type = ActiveCommandType::Init;
        assert!(active_prompt_index(&state).is_some());
        state.current_command.as_mut().unwrap().command_type = ActiveCommandType::RunShell;
        assert_eq!(active_prompt_index(&state), None);
    }

    #[test]
    fn completion_retires_the_rail_and_keeps_the_summary() {
        let draw = |state: &UiState| {
            let mut terminal = Terminal::new(TestBackend::new(80, 16)).unwrap();
            terminal
                .draw(|frame| {
                    render(
                        frame,
                        state,
                        &mut TranscriptViewport::default(),
                        &mut TranscriptRowCache::medium(),
                        &PromptEditor::default(),
                        &connection(),
                        None,
                    );
                })
                .unwrap();
            terminal.backend().clone()
        };
        let rail_at = |backend: &TestBackend, text: &str| {
            let buffer = backend.buffer();
            let y = (0..buffer.area.height)
                .find(|&y| {
                    (0..buffer.area.width)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                        .contains(text)
                })
                .unwrap_or_else(|| panic!("missing {text:?}"));
            let x = (0..buffer.area.width)
                .find(|&x| !buffer[(x, y)].symbol().trim().is_empty())
                .unwrap();
            let cell = &buffer[(x, y)];
            (cell.symbol().to_owned(), cell.fg)
        };
        let palette = Palette::default();
        let mut state = running_state();
        state.transcript.complete_message(2, "Done.".into());
        // While the turn runs, its rail takes the running colour through the reply.
        let running = draw(&state);
        assert_eq!(
            rail_at(&running, "Done."),
            ("│".to_owned(), palette.running_rail())
        );

        state.view_status = ViewStatus::Idle;
        state.interaction_status = InteractionStatus::Idle;
        state.current_command = None;
        assert!(
            state
                .transcript
                .attach_run_summary(crate::transcript::RunTotals {
                    mode: Some("build".into()),
                    model: Some("gpt_x".into()),
                    output_tokens: Some(31),
                    model_ms: Some(1000),
                    ..crate::transcript::RunTotals::finished(252_000, 0)
                })
        );
        let finished = draw(&state);
        let screen = finished.to_string();
        // With the gutter clear the first non-blank cell belongs to the text.
        assert_eq!(rail_at(&finished, "Done.").0, "D");
        assert_eq!(rail_at(&finished, "Build · 4m 12s").0, "B");
        // The mode keeps its colour and the separator stays muted.
        assert_eq!(
            style_at_text(&finished, "Build").map(|style| style.0),
            Some(palette.accent),
            "{screen}"
        );
        assert_eq!(
            style_at_text(&finished, " · 4m 12s").map(|style| style.0),
            Some(palette.muted),
            "{screen}"
        );
        // The earlier turn's gap before the next prompt has no rail.
        let earlier = state.transcript.entries()[1].id;
        let gap = TranscriptRow {
            anchor: RowAnchor {
                entry_id: earlier,
                position: RowPosition::Spacer,
            },
            role: TranscriptRole::Assistant,
            kind: TranscriptRowKind::Spacer,
            tone: TranscriptRowTone::Default,
            spans: Vec::new(),
            gutter: RowGutter::None,
            group_gutter: RowGutter::None,
            fold_hint: crate::transcript_view::FoldHint::None,
            fold_arrow: None,
            trailing: None,
            live_timer: false,
            image: None,
        };
        assert_eq!(turn_rail(&state, &gap, Some(2), palette), None, "{screen}");
        let reply = TranscriptRow {
            kind: TranscriptRowKind::Content,
            anchor: RowAnchor {
                entry_id: earlier,
                position: RowPosition::Content(0),
            },
            ..gap
        };
        assert_eq!(turn_rail(&state, &reply, Some(2), palette), None);
    }

    #[test]
    fn summary_closes_a_cancelled_turn() {
        let mut state = UiState::unconfigured();
        state.transcript.append_prompt("test".into());
        state
            .transcript
            .complete_message(1, "Running the tests.".into());
        state
            .transcript
            .observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: "b1".into(),
                name: "bash".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: json!({"command": "cargo test"}),
            });
        // The turn ends on the card, which carries the totals.
        assert!(
            state
                .transcript
                .attach_run_summary(crate::transcript::RunTotals {
                    outcome: "cancelled".into(),
                    ..crate::transcript::RunTotals::finished(4_000, 1)
                })
        );
        let screen = draw_cards(&state, &mut TranscriptRowCache::medium());
        let lines = screen.lines().collect::<Vec<_>>();
        let card = lines
            .iter()
            .position(|line| line.contains("Running cargo test"))
            .unwrap_or_else(|| panic!("{screen}"));
        let summary = lines
            .iter()
            .position(|line| line.contains("⊘ Cancelled · 0/1 check passed · 4.0s · 1 tool"))
            .unwrap_or_else(|| panic!("{screen}"));
        assert!(summary > card, "{screen}");
    }

    #[test]
    fn denied_group_names_state() {
        let mut state = UiState::unconfigured();
        state.transcript.append_prompt("plan".into());
        observe_mcp_call(&mut state, "s1", "save_issue", "HY-1");
        finish_call(&mut state, "s1", "mcp__linear__save_issue");
        state
            .transcript
            .observe_approval_requested(crate::tool_cards::ToolCallInput {
                call_id: "s2".into(),
                name: "mcp__linear__save_issue".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: json!({"id": "HY-2"}),
            });
        state
            .transcript
            .observe_approval_resolved("s2", false, None);
        let screen = draw_cards(&state, &mut TranscriptRowCache::medium());
        assert!(
            screen.contains("⊘ Calls to linear/save_issue · 2 calls · 1 succeeded · 1 denied"),
            "{screen}"
        );
    }

    #[test]
    fn expanded_mcp_group_lists_calls() {
        let mut state = UiState::unconfigured();
        state.transcript.append_prompt("plan".into());
        let mut first = None;
        for (call_id, id) in [("g1", "HY-1"), ("g2", "HY-2"), ("g3", "HY-3")] {
            let entry = observe_mcp_call(&mut state, call_id, "get_issue", id);
            first.get_or_insert(entry);
            finish_call(&mut state, call_id, "mcp__linear__get_issue");
        }
        let mut cache = TranscriptRowCache::medium();
        assert!(draw_cards(&state, &mut cache).contains("3 times"));
        cache.fold_mut().expand_group(first.unwrap());
        let screen = draw_cards(&state, &mut cache);
        assert!(screen.contains("3 times"), "{screen}");
        for id in ["HY-1", "HY-2", "HY-3"] {
            assert!(
                screen.contains(&format!("• Read Linear issue {id}")),
                "{screen}"
            );
        }
    }

    #[test]
    fn expanding_friendly_mcp_card_preserves_exact_tool_identity_and_arguments() {
        let mut state = UiState::unconfigured();
        state.transcript.append_prompt("plan".into());
        let issue_entry = state
            .transcript
            .observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: "g1".into(),
                name: "mcp__linear__get_issue".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: json!({"id": "HY-489", "includeRelations": true}),
            });
        finish_call(&mut state, "g1", "mcp__linear__get_issue");
        let snapshot_entry = state
            .transcript
            .observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: "s1".into(),
                name: "mcp__playwright__browser_snapshot".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: json!({}),
            });
        finish_call(&mut state, "s1", "mcp__playwright__browser_snapshot");

        let mut cache = TranscriptRowCache::medium();
        cache.fold_mut().expand(issue_entry);
        cache.fold_mut().expand(snapshot_entry);
        let screen = draw_cards(&state, &mut cache);
        assert!(screen.contains("• Read Linear issue HY-489"), "{screen}");
        assert!(
            screen.contains("linear/get_issue · id=HY-489 includeRelations=true"),
            "{screen}"
        );
        assert!(
            screen.contains("• Read Playwright page snapshot"),
            "{screen}"
        );
        assert!(screen.contains("└ playwright/browser_snapshot"), "{screen}");
    }

    #[test]
    fn stacked_cards_have_quiet_spacing() {
        let mut state = UiState::unconfigured();
        state.transcript.append_prompt("check".into());
        for (call_id, command) in [("b1", "cargo fmt"), ("b2", "cargo test")] {
            state
                .transcript
                .observe_tool_call(crate::tool_cards::ToolCallInput {
                    call_id: call_id.into(),
                    name: "bash".into(),
                    detail_source: crate::tool_detail::ToolDetailSource::None,
                    arguments: json!({"command": command}),
                });
            let mut result = tool_result(call_id, "ok");
            result.name = "bash".into();
            state.transcript.observe_tool_result(result);
        }
        // A background poll follows the group.
        state
            .transcript
            .observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: "p1".into(),
                name: "bash".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: json!({"operation": "poll", "process_id": "process-1"}),
            });
        let mut poll = tool_result("p1", "");
        poll.name = "bash".into();
        poll.process_id = Some("process-1".into());
        poll.process_state = Some("running".into());
        state.transcript.observe_tool_result(poll);
        let mut cache = TranscriptRowCache::medium();
        cache
            .fold_mut()
            .expand_group(state.transcript.entries()[1].id);
        let mut terminal = Terminal::new(TestBackend::new(40, 20)).unwrap();
        terminal
            .draw(|frame| {
                render(
                    frame,
                    &state,
                    &mut TranscriptViewport::default(),
                    &mut cache,
                    &PromptEditor::default(),
                    &connection(),
                    None,
                );
            })
            .unwrap();
        let screen = terminal.backend().to_string();
        let lines = screen.lines().collect::<Vec<_>>();
        let first = lines
            .iter()
            .position(|line| line.contains("cargo fmt"))
            .unwrap();
        // The signature separates the prompt from the persistent group header, and the
        // first member hangs directly under the header.
        assert!(lines[first - 1].contains("Ran 2 commands"), "{screen}");
        assert!(lines[first].contains("└ • Ran cargo fmt"), "{screen}");
        assert!(
            lines[first - 2].trim_matches(['"', ' ']) == "✦ Wisp",
            "{screen}"
        );
        // Collapsed members stack with no row between them.
        assert!(lines[first + 1].contains("  • Ran cargo test"), "{screen}");
        let palette = Palette::default();
        let user_bg = palette.user_text().bg;
        let gap_row = u16::try_from(first - 2).unwrap();
        assert_ne!(
            Some(terminal.backend().buffer()[(5, gap_row)].bg),
            user_bg,
            "{screen}"
        );
        let chip = palette.action_verb(ActionFamily::Execution, ActionMark::Running);
        let buffer = terminal.backend().buffer();
        let (x, y) = (0..buffer.area.height)
            .find_map(|y| {
                let row = (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>();
                row.find("Background")
                    .map(|byte| (u16::try_from(row[..byte].chars().count()).unwrap(), y))
            })
            .expect("process card");
        // The label is styled alone: no fill, so its cells match the row around it.
        assert_eq!(Some(buffer[(x, y)].fg), chip.fg, "{screen}");
        assert!(buffer[(x, y)].modifier.contains(Modifier::BOLD), "{screen}");
        assert_eq!(buffer[(x, y)].bg, buffer[(x - 2, y)].bg, "{screen}");
        assert_eq!(buffer[(x, y)].bg, buffer[(x + 8, y)].bg, "{screen}");
    }

    fn draw_tool_status(state: &UiState, width: u16) -> Terminal<TestBackend> {
        draw_tool_cards(state, width, &mut TranscriptRowCache::default())
    }

    fn draw_tool_cards(
        state: &UiState,
        width: u16,
        cache: &mut TranscriptRowCache,
    ) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(width, 18)).unwrap();
        terminal
            .draw(|frame| {
                render(
                    frame,
                    state,
                    &mut TranscriptViewport::default(),
                    cache,
                    &PromptEditor::default(),
                    &connection(),
                    None,
                );
            })
            .unwrap();
        terminal
    }

    #[test]
    fn tool_card_status_tones_reach_terminal_cells() {
        let mut state = UiState::unconfigured();
        state.transcript.append_prompt("read".into());
        state
            .transcript
            .observe_approval_requested(crate::tool_cards::ToolCallInput {
                call_id: "call-1".into(),
                name: "read".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: json!({"path": "README.md"}),
            });
        let pending = draw_tool_status(&state, 80);
        assert!(
            pending
                .backend()
                .to_string()
                .contains("Read README.md   awaiting approval")
        );
        let palette = Palette::default();
        let (pending_fg, _, pending_modifiers) =
            style_at_text(pending.backend(), "Read README.md").unwrap();
        assert_eq!(pending_fg, palette.warning);
        assert_eq!(
            style_at_text(pending.backend(), "? Read").unwrap().0,
            palette.warning
        );
        assert!(pending_modifiers.contains(Modifier::BOLD));
        let (fg, bg, modifiers) = style_at_text(pending.backend(), " awaiting approval ").unwrap();
        assert_eq!((fg, bg), (palette.warning, palette.surface));
        assert!(modifiers.contains(Modifier::BOLD));

        state
            .transcript
            .observe_approval_resolved("call-1", true, None);
        state
            .transcript
            .observe_tool_result(tool_result("call-1", "contents"));
        let complete = draw_tool_status(&state, 80);
        assert!(!complete.backend().to_string().contains("awaiting approval"));
        assert!(complete.backend().to_string().contains("Read README.md"));
        assert!(!complete.backend().to_string().contains("contents"));
        let (success_fg, success_bg, success_modifiers) =
            style_at_text(complete.backend(), "Read README.md").unwrap();
        assert_eq!(
            Some(success_fg),
            palette
                .action_verb(ActionFamily::Exploration, ActionMark::Done)
                .fg
        );
        // The verb has no fill, so it sits on the row's own background.
        assert_eq!(
            success_bg,
            style_at_text(complete.backend(), "README.md").unwrap().1
        );
        // Only the card selected in browse shows how to expand it, and the verb gap
        // draws no arrow.
        assert!(!complete.backend().to_string().contains("to expand"));
        assert!(!complete.backend().to_string().contains('▸'));
        assert_eq!(
            style_at_text(complete.backend(), "• Read").unwrap().0,
            palette.muted
        );
        assert_eq!(
            style_at_text(complete.backend(), "README.md").unwrap().0,
            palette.muted
        );
        assert!(
            !style_at_text(complete.backend(), "README.md")
                .unwrap()
                .2
                .contains(Modifier::UNDERLINED)
        );
        assert!(!success_modifiers.contains(Modifier::BOLD));

        let mut shell = UiState::unconfigured();
        shell.transcript.append_prompt("build".into());
        shell
            .transcript
            .observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: "shell-1".into(),
                name: "bash".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: json!({"command": "cargo test --workspace"}),
            });
        let mut shell_result = tool_result("shell-1", "ok");
        shell_result.name = "bash".into();
        shell.transcript.observe_tool_result(shell_result);
        let shell = draw_tool_status(&shell, 80);
        // The command is syntax-highlighted in place, without weight.
        let buffer = shell.backend().buffer();
        let (x, y) = (0..buffer.area.height)
            .find_map(|y| {
                let row = (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>();
                row.find("cargo test --workspace")
                    .map(|byte| (u16::try_from(row[..byte].chars().count()).unwrap(), y))
            })
            .expect("shell action row");
        let cells = (x..x + 22).map(|x| &buffer[(x, y)]).collect::<Vec<_>>();
        let colours = cells
            .iter()
            .map(|cell| cell.fg)
            .collect::<std::collections::HashSet<_>>();
        assert!(colours.len() >= 2, "{colours:?}");
        assert!(
            cells
                .iter()
                .all(|cell| !cell.modifier.contains(Modifier::BOLD))
        );
    }

    fn render_edit_card(arguments: serde_json::Value, width: u16) -> (String, TestBackend) {
        render_file_card("edit", arguments, None, false, width)
    }

    fn render_file_card(
        name: &str,
        arguments: serde_json::Value,
        before_text: Option<&str>,
        created: bool,
        width: u16,
    ) -> (String, TestBackend) {
        let mut state = UiState::unconfigured();
        state
            .transcript
            .observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: "file-card".into(),
                name: name.into(),
                detail_source: crate::tool_detail::project_tool_detail_source(
                    name,
                    arguments.as_object().unwrap(),
                ),
                arguments: crate::tool_cards::bounded_tool_arguments(name, &arguments),
            });
        let mut completed = tool_result("file-card", "Done");
        completed.name = name.into();
        completed.before_text = before_text.map(str::to_owned);
        completed.created = created;
        state.transcript.observe_tool_result(completed);
        // 25 rows: a 24-row screen's transcript plus the composer's blank row.
        let mut terminal = Terminal::new(TestBackend::new(width, 25)).unwrap();
        terminal
            .draw(|frame| {
                render_interactive(
                    frame,
                    frame.area(),
                    &state,
                    &mut TranscriptViewport::default(),
                    &mut TranscriptRowCache::medium(),
                    &mut ComposerLayoutCache::default(),
                    &PromptEditor::default(),
                    &connection(),
                    None,
                    None,
                    true,
                    None,
                    0,
                    Palette::default(),
                    &Bindings::default(),
                    Welcome {
                        logo: LogoChoice::AdalBraille,
                        ..Welcome::default()
                    },
                    None,
                    Motion::default(),
                    StatusTimers::default(),
                    None,
                    None,
                );
            })
            .unwrap();
        let backend = terminal.backend().clone();
        (backend.to_string(), backend)
    }

    #[test]
    fn inline_diffs_stay_unified_at_every_width() {
        let arguments = json!({
            "path": "site/package.json",
            "edits": [{
                "oldText": "preview before\n",
                "newText": "preview after\nbrowser tests\n"
            }]
        });
        for width in [40, 80, 159, 160, 200] {
            let (screen, backend) = render_file_card("edit", arguments.clone(), None, false, width);
            let deleted = screen
                .lines()
                .find(|line| line.contains("− preview before"))
                .unwrap_or_else(|| panic!("{screen}"));
            let added = screen
                .lines()
                .find(|line| line.contains("+ preview after"))
                .unwrap_or_else(|| panic!("{screen}"));
            assert!(!deleted.contains("preview after"), "{screen}");
            assert!(!added.contains("preview before"), "{screen}");
            assert!(screen.contains("  2 + browser tests"), "{screen}");
            assert!(!screen.contains("@@"), "{screen}");
            let palette = Palette::default().inline_diff();
            assert_eq!(
                style_at_text(&backend, "− preview").unwrap().1,
                palette.deletion_background
            );
            assert_eq!(
                style_at_text(&backend, "+ preview").unwrap().1,
                palette.addition_background
            );
        }
    }

    #[test]
    fn edit_card_marks_rewrapped_words_and_omits_later_edits() {
        let (rendered, backend) = render_edit_card(
            json!({
                "path": "src/wisp/providers/google.py",
                "edits": [
                    {
                        "oldText": "retain portable text and calls, not the provider-native ``Part`` payload, so they\ncannot safely rebuild an active tool exchange as fresh context.",
                        "newText": "retain portable text and calls, not the provider-native ``Part`` payload,\nso they cannot safely rebuild an active tool exchange as fresh context."
                    },
                    {"oldText": "wait 30 seconds", "newText": "wait 60 seconds"}
                ]
            }),
            110,
        );
        assert!(
            rendered
                .lines()
                .any(|line| line.contains("Edited src/wisp/providers/google.py")
                    && line.contains("+3 -3")),
            "{rendered}"
        );
        assert!(rendered.contains("− retain portable"), "{rendered}");
        assert!(rendered.contains("+ retain portable"), "{rendered}");
        assert!(rendered.contains("2 more changed lines"), "{rendered}");
        assert!(!rendered.contains("wait 30"), "{rendered}");
        assert!(!rendered.contains("@@") && !rendered.contains("No newline"));
        let (_, _, moved) = style_at_text(&backend, "so they").unwrap();
        assert!(moved.contains(Modifier::UNDERLINED), "{moved:?}");
        let (_, _, unchanged) = style_at_text(&backend, "retain portable").unwrap();
        assert!(!unchanged.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn wrapped_deletion_aligns_continuation() {
        let (rendered, _) = render_edit_card(
            json!({
                "path": "notes.txt",
                "edits": [{"oldText": "alpha beta gamma delta epsilon zeta eta theta iota", "newText": "x"}]
            }),
            40,
        );
        let lines: Vec<&str> = rendered.lines().collect();
        let sign = lines
            .iter()
            .position(|line| line.contains("− alpha"))
            .unwrap_or_else(|| panic!("{rendered}"));
        let column = |line: &str, text: &str| line.find(text).map(|at| line[..at].chars().count());
        assert_eq!(
            column(lines[sign + 1], "↳ "),
            column(lines[sign], "− alpha"),
            "{rendered}"
        );
        assert!(!rendered.contains('↪'), "{rendered}");
    }

    #[test]
    fn transcript_changed_numbers_keep_their_syntax_on_both_diff_bands() {
        for theme in crate::theme::themes() {
            let palette = theme.palette(false);
            for deletion in [false, true] {
                let line = palette.diff_line(deletion);
                let style = markdown_span_style(
                    line,
                    TranscriptSpanStyle {
                        inline: InlineStyle::DiffChange,
                        syntax: SyntaxClass::Number,
                        ..TranscriptSpanStyle::default()
                    },
                    palette,
                );
                assert_eq!(style.fg, Some(palette.warning), "{}", theme.slug);
                assert_eq!(style.bg, line.bg, "{}", theme.slug);
                assert!(
                    style
                        .add_modifier
                        .contains(Modifier::BOLD | Modifier::UNDERLINED)
                );
            }
        }
    }

    #[test]
    fn monochrome_diff_emphasis_does_not_rely_on_colour() {
        let style = markdown_span_style(
            Style::default(),
            TranscriptSpanStyle {
                inline: InlineStyle::DiffChange,
                ..TranscriptSpanStyle::default()
            },
            crate::theme::resolve("glass").unwrap().palette(true),
        );
        assert!(
            style
                .add_modifier
                .contains(Modifier::UNDERLINED | Modifier::BOLD)
        );
    }

    #[test]
    fn write_card_numbers_lines_and_shows_a_changed_trailing_newline() {
        let (rendered, _) = render_file_card(
            "write",
            json!({"path": "notes.txt", "content": "a\nB"}),
            Some("a\nb\n"),
            false,
            100,
        );
        assert!(rendered.contains("  2 − b"), "{rendered}");
        assert!(rendered.contains("  2 + B"), "{rendered}");
        assert!(
            rendered.contains("⏎ trailing newline removed"),
            "{rendered}"
        );

        let (created, _) = render_file_card(
            "write",
            json!({"path": "new.txt", "content": "first\nsecond\n"}),
            None,
            true,
            100,
        );
        assert!(created.contains("new.txt  new file"), "{created}");
        assert!(created.contains("  1 + first"), "{created}");

        let (unterminated, _) = render_file_card(
            "write",
            json!({"path": "new.txt", "content": "first\nsecond"}),
            None,
            true,
            100,
        );
        assert!(unterminated.contains("  2 + second"), "{unterminated}");
        assert!(!unterminated.contains('⏎'), "{unterminated}");

        // Appending an unterminated line keeps the old final line as context.
        let (appended, _) = render_file_card(
            "write",
            json!({"path": "notes.txt", "content": "a\nb"}),
            Some("a\n"),
            false,
            100,
        );
        assert!(
            appended.contains("⏎ trailing newline removed"),
            "{appended}"
        );
    }

    #[test]
    fn structured_diff_preview_and_detail_reach_terminal_cells_safely() {
        let mut state = UiState::unconfigured();
        let arguments = json!({
            "path": "file.txt",
            "edits": [{"oldText": "old\u{1b}[2J\n", "newText": "new value\n"}]
        });
        let card_id = state
            .transcript
            .observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: "edit-detail".into(),
                name: "edit".into(),
                detail_source: crate::tool_detail::project_tool_detail_source(
                    "edit",
                    arguments.as_object().unwrap(),
                ),
                arguments: crate::tool_cards::bounded_tool_arguments("edit", &arguments),
            });
        let mut completed = tool_result("edit-detail", "Applied 1 edit");
        completed.name = "edit".into();
        state.transcript.observe_tool_result(completed);

        let collapsed = draw_cards(&state, &mut TranscriptRowCache::medium());
        // Counts sit on the action line; the card has no `M path` heading or `@@` rows.
        assert!(
            collapsed
                .lines()
                .any(|line| line.contains("Edited file.txt") && line.contains("+1 -1")),
            "{collapsed}"
        );
        assert!(!collapsed.contains("M file.txt"));
        assert!(!collapsed.contains("@@"));
        assert!(!collapsed.contains("No newline"));
        assert!(collapsed.contains("− old�[2J"));
        assert!(collapsed.contains("+ new value"));
        // Idle cards and the footer both leave the shortcut list to help.
        assert!(!collapsed.contains("Enter details"), "{collapsed}");
        assert!(!collapsed.contains("F6 browse"), "{collapsed}");
        assert!(!collapsed.contains("Ctrl+G help"));
        assert!(!collapsed.contains('\u{1b}'));

        let backend = TestBackend::new(60, 20);
        let mut browse_terminal = Terminal::new(backend).unwrap();
        let mut browse_viewport = TranscriptViewport::default();
        let mut browse_cache = TranscriptRowCache::medium();
        let mut browse_composer_cache = ComposerLayoutCache::default();
        browse_terminal
            .draw(|frame| {
                render_interactive(
                    frame,
                    frame.area(),
                    &state,
                    &mut browse_viewport,
                    &mut browse_cache,
                    &mut browse_composer_cache,
                    &PromptEditor::default(),
                    &connection(),
                    None,
                    Some(BrowseTarget::Entry(card_id)),
                    true,
                    None,
                    0,
                    Palette::default(),
                    &Bindings::default(),
                    Welcome {
                        logo: LogoChoice::AdalBraille,
                        ..Welcome::default()
                    },
                    None,
                    Motion::default(),
                    StatusTimers::default(),
                    None,
                    None,
                );
            })
            .unwrap();
        let visible = browse_viewport.visible_rows(&state.transcript, &mut browse_cache);
        let selected = visible
            .iter()
            .find(|row| row.anchor.entry_id == card_id && row.kind == TranscriptRowKind::CardAction)
            .expect("collapsed card action is visible");
        let visible_text = selected.plain_text();
        let (_, selected_background, _) =
            style_at_text(browse_terminal.backend(), &visible_text).unwrap();
        assert_eq!(selected_background, Palette::default().selected);
        let (added_fg, added_background, _) =
            style_at_text(browse_terminal.backend(), "+ new value").unwrap();
        let (deleted_fg, deleted_background, _) =
            style_at_text(browse_terminal.backend(), "− old�[2J").unwrap();
        assert_eq!(added_fg, Palette::default().success);
        assert_eq!(
            added_background,
            Palette::default().inline_diff().addition_background
        );
        assert_eq!(deleted_fg, Palette::default().error);
        assert_eq!(
            deleted_background,
            Palette::default().inline_diff().deletion_background
        );

        let card = state
            .transcript
            .entry(card_id)
            .unwrap()
            .tool_card()
            .unwrap();
        let DetailAvailability::LiveRetained(presentation) = &card.structured_detail else {
            panic!("structured detail expected");
        };
        let mut detail_view = DetailView::default();
        detail_view.open(card_id, presentation);
        let backend = TestBackend::new(80, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut viewport = TranscriptViewport::default();
        let mut row_cache = TranscriptRowCache::medium();
        let mut composer_layout_cache = ComposerLayoutCache::default();
        terminal
            .draw(|frame| {
                render_interactive(
                    frame,
                    frame.area(),
                    &state,
                    &mut viewport,
                    &mut row_cache,
                    &mut composer_layout_cache,
                    &PromptEditor::default(),
                    &connection(),
                    None,
                    Some(BrowseTarget::Entry(card_id)),
                    false,
                    None,
                    0,
                    Palette::default(),
                    &Bindings::default(),
                    Welcome {
                        logo: LogoChoice::AdalBraille,
                        ..Welcome::default()
                    },
                    None,
                    Motion::default(),
                    StatusTimers::default(),
                    None,
                    None,
                );
                let area = overlay_area(frame.area()).unwrap();
                clear_overlay(frame, area, Palette::default());
                render_detail_overlay(frame, area, &state, &mut detail_view, Palette::default());
            })
            .unwrap();
        let rendered = terminal.backend().to_string();
        assert!(rendered.contains("this tool edit"));
        assert!(rendered.contains("− old�[2J"));
        assert!(rendered.contains("+ new value"));
        let (added_fg, _, _) = style_at_text(terminal.backend(), "+ new value").unwrap();
        let (deleted_fg, _, _) = style_at_text(terminal.backend(), "− old�[2J").unwrap();
        assert_eq!(added_fg, Palette::default().success);
        assert_eq!(deleted_fg, Palette::default().error);
    }

    #[test]
    fn card_decorations_keep_text() {
        let span = |text: &str, inline| crate::markdown::TranscriptSpan {
            link: None,
            text: text.into(),
            affinity: crate::markdown::SourceAffinity::default(),
            style: TranscriptSpanStyle {
                inline,
                ..TranscriptSpanStyle::default()
            },
        };
        let row = |kind, spans, gutter, fold_hint| TranscriptRow {
            anchor: RowAnchor {
                entry_id: TranscriptEntryId::from_raw(1),
                position: RowPosition::Content(0),
            },
            role: TranscriptRole::Tool,
            kind,
            tone: TranscriptRowTone::Action(ActionFamily::Exploration, ActionMark::Done),
            spans,
            gutter,
            group_gutter: RowGutter::None,
            fold_hint,
            fold_arrow: None,
            trailing: None,
            live_timer: false,
            image: None,
        };
        let action = row(
            TranscriptRowKind::CardAction,
            vec![
                span("•  ", InlineStyle::ToolStatus),
                span("Read", InlineStyle::ToolName),
                span("  a.rs", InlineStyle::Normal),
            ],
            RowGutter::None,
            crate::transcript_view::FoldHint::Expand,
        );
        let detail = row(
            TranscriptRowKind::CardDetail,
            vec![span("out", InlineStyle::Normal)],
            RowGutter::Connector,
            crate::transcript_view::FoldHint::None,
        );
        for no_color in [false, true] {
            let palette = crate::theme::default_theme().palette(no_color);
            let mut terminal = Terminal::new(TestBackend::new(40, 3)).unwrap();
            terminal
                .draw(|frame| {
                    for (y, row) in [&action, &detail].into_iter().enumerate() {
                        let area = Rect::new(0, y as u16, 40, 1);
                        render_transcript_row(
                            frame,
                            area,
                            row.clone(),
                            false,
                            false,
                            palette,
                            None,
                            None,
                            None,
                            None,
                            &mut Vec::new(),
                            &mut Vec::new(),
                        );
                    }
                    let area = Rect::new(0, 2, 40, 1);
                    render_transcript_row(
                        frame,
                        area,
                        action.clone(),
                        true,
                        false,
                        palette,
                        None,
                        None,
                        None,
                        None,
                        &mut Vec::new(),
                        &mut Vec::new(),
                    );
                })
                .unwrap();
            let screen = terminal.backend().to_string();
            // The hint appears only on the selected copy of the action row.
            assert_eq!(screen.matches("•  Read  a.rs").count(), 2, "{screen}");
            assert_eq!(screen.matches("(→ to expand)").count(), 1, "{screen}");
            assert!(screen.contains("└ out"), "{screen}");

            let (fg, bg, modifiers) = style_at_text(terminal.backend(), "Read ").unwrap();
            let chip = palette.action_verb(ActionFamily::Exploration, ActionMark::Done);
            assert!(!modifiers.contains(Modifier::BOLD));
            assert!(!modifiers.contains(Modifier::REVERSED));
            assert_eq!(fg, chip.fg.unwrap_or(palette.foreground));
            // The chip has no fill, so the gap after it shares the label's background.
            let (_, gap_bg, _) = style_at_text(terminal.backend(), " a.rs").unwrap();
            assert_eq!(gap_bg, bg);
            assert_eq!(
                style_at_text(terminal.backend(), "└").unwrap().0,
                palette.muted
            );
        }
    }

    #[test]
    fn retry_preserves_failed_check() {
        let mut state = UiState::unconfigured();
        state.transcript.append_prompt("test".into());
        for (id, exit) in [("fail", 1), ("retry", 0)] {
            state
                .transcript
                .observe_tool_call(crate::tool_cards::ToolCallInput {
                    call_id: id.into(),
                    name: "bash".into(),
                    arguments: json!({"command": "cargo test"}),
                    detail_source: crate::tool_detail::ToolDetailSource::None,
                });
            let mut result = tool_result(
                id,
                if exit == 0 {
                    "ok"
                } else {
                    "error: expected 200"
                },
            );
            result.name = "bash".into();
            result.exit_code = Some(exit);
            result.output_has_exit_status = true;
            result.is_error = exit != 0;
            state.transcript.observe_tool_result(result);
        }
        for width in [30, 40, 80] {
            let palette = Palette::default();
            let mut cache = TranscriptRowCache::default();
            let folded = draw_tool_cards(&state, width, &mut cache);
            let summary = folded.backend().to_string();
            assert!(summary.contains("1 retry · cargo test"), "{summary}");
            assert!(!summary.contains("error: expected 200"), "{summary}");
            assert_eq!(
                style_at_text(folded.backend(), "✓").map(|s| s.0),
                Some(palette.success)
            );

            let failed = state.transcript.entries()[1].id;
            cache.fold_mut().expand_group(failed);
            let terminal = draw_tool_cards(&state, width, &mut cache);
            let screen = terminal.backend();
            for (text, fg) in [
                ("✗ Ran", palette.error),
                ("exit 1", palette.error),
                ("error: expected 200", palette.error),
                ("✓ Ran cargo test", palette.success),
            ] {
                assert_eq!(
                    style_at_text(screen, text).map(|s| s.0),
                    Some(fg),
                    "{text}: {screen}"
                );
            }
        }
    }

    #[test]
    fn failed_command_draws_peek() {
        let mut state = UiState::unconfigured();
        state.transcript.append_prompt("lint".into());
        state
            .transcript
            .observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: "b1".into(),
                name: "bash".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: json!({"command": "cargo clippy"}),
            });
        let mut result = tool_result("b1", "Command exited with code 1: checking\nerror: foo");
        result.name = "bash".into();
        result.is_error = true;
        result.exit_code = Some(1);
        result.output_has_exit_status = true;
        state.transcript.observe_tool_result(result);
        let screen = draw_cards(&state, &mut TranscriptRowCache::default());
        let lines = screen.lines().collect::<Vec<_>>();
        let action = lines
            .iter()
            .position(|line| line.contains("✗ Ran cargo clippy"))
            .unwrap_or_else(|| panic!("{screen}"));
        assert!(lines[action + 1].contains("   └ error: foo"), "{screen}");
        assert!(lines[action + 2].contains("     + 1 more line"), "{screen}");
    }

    #[test]
    fn selection_keeps_time_in_place() {
        let palette = Palette::default();
        let anchor = RowAnchor {
            entry_id: TranscriptEntryId::from_raw(1),
            position: crate::transcript_view::RowPosition::Header,
        };
        let row = TranscriptRow {
            anchor,
            role: TranscriptRole::Tool,
            kind: TranscriptRowKind::CardAction,
            tone: TranscriptRowTone::Action(ActionFamily::Execution, ActionMark::Done),
            spans: vec![crate::markdown::TranscriptSpan {
                link: None,
                text: "• Ran cargo test".into(),
                affinity: crate::markdown::SourceAffinity::default(),
                style: TranscriptSpanStyle::default(),
            }],
            gutter: RowGutter::None,
            group_gutter: RowGutter::None,
            fold_hint: crate::transcript_view::FoldHint::Expand,
            fold_arrow: None,
            trailing: Some("4m 12s".into()),
            live_timer: false,
            image: None,
        };
        let mut terminal = Terminal::new(TestBackend::new(60, 2)).unwrap();
        terminal
            .draw(|frame| {
                for (y, selected) in [false, true].into_iter().enumerate() {
                    render_transcript_row(
                        frame,
                        Rect::new(0, y as u16, 60, 1),
                        row.clone(),
                        selected,
                        false,
                        palette,
                        None,
                        None,
                        None,
                        None,
                        &mut Vec::new(),
                        &mut Vec::new(),
                    );
                }
            })
            .unwrap();
        let line = |y: u16| {
            (0..60)
                .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                .collect::<String>()
        };
        let (plain, selected) = (line(0), line(1));
        // A selected row uses the gap before the right-aligned time for its hint.
        assert_eq!(
            plain.split_once("4m 12s").unwrap().0.width(),
            selected.split_once("4m 12s").unwrap().0.width(),
            "{selected}"
        );
        assert!(
            selected.trim_end().ends_with("4m 12s")
                && selected.contains("cargo test (→ to expand)"),
            "{selected}"
        );
    }

    #[test]
    fn selected_row_keeps_styles() {
        for no_color in [false, true] {
            let palette = crate::theme::default_theme().palette(no_color);
            let mut terminal = Terminal::new(TestBackend::new(30, 2)).unwrap();
            let anchor = RowAnchor {
                entry_id: TranscriptEntryId::from_raw(1),
                position: crate::transcript_view::RowPosition::Content(0),
            };
            let row = TranscriptRow {
                anchor,
                role: TranscriptRole::Tool,
                kind: TranscriptRowKind::CardDetail,
                tone: TranscriptRowTone::Default,
                spans: vec![crate::markdown::TranscriptSpan {
                    link: None,
                    text: "selected code".into(),
                    affinity: crate::markdown::SourceAffinity::default(),
                    style: TranscriptSpanStyle {
                        block: BlockStyle::Code,
                        inline: InlineStyle::Code,
                        syntax: SyntaxClass::Keyword,
                        emphasis: true,
                        ..TranscriptSpanStyle::default()
                    },
                }],
                gutter: RowGutter::None,
                group_gutter: RowGutter::None,
                fold_hint: crate::transcript_view::FoldHint::None,
                fold_arrow: None,
                trailing: None,
                live_timer: false,
                image: None,
            };
            // The selected row draws its band under the same text: only the background
            // changes, or in monochrome the row reverses.
            terminal
                .draw(|frame| {
                    for (y, selected) in [false, true].into_iter().enumerate() {
                        let area = Rect::new(0, y as u16, 30, 1);
                        render_transcript_row(
                            frame,
                            area,
                            row.clone(),
                            selected,
                            false,
                            palette,
                            None,
                            None,
                            None,
                            None,
                            &mut Vec::new(),
                            &mut Vec::new(),
                        );
                    }
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            for x in 0..30 {
                let (plain, chosen) = (&buffer[(x, 0)], &buffer[(x, 1)]);
                assert_eq!(chosen.symbol(), plain.symbol(), "column {x}");
                if no_color {
                    // One reversed bar, not a block per span colour.
                    assert_eq!(chosen.fg, palette.foreground, "column {x}");
                    assert_eq!(chosen.modifier, plain.modifier | Modifier::REVERSED);
                } else {
                    assert_eq!(chosen.bg, palette.selected, "column {x}");
                    assert_eq!(chosen.modifier, plain.modifier, "column {x}");
                    // Text keeps its colour where it reads on the band.
                    assert!(crate::theme::contrast_ratio(chosen.fg, palette.selected) >= 4.5);
                    if crate::theme::contrast_ratio(plain.fg, palette.selected) >= 4.5 {
                        assert_eq!(chosen.fg, plain.fg, "column {x}");
                    }
                }
            }
            assert!(
                buffer[(1, 0)]
                    .modifier
                    .contains(Modifier::BOLD | Modifier::ITALIC)
            );
        }
    }

    #[test]
    fn assistant_markdown_is_formatted_while_user_content_stays_literal() {
        let mut state = UiState::unconfigured();
        state
            .transcript
            .append_exchange("# literal **user** `code`".into());
        state.transcript.complete_message(
            1,
            "# Plan\n\nUse **bold** and `code`.\n\n```rust\nlet x = 1;\n```".into(),
        );

        let rendered = render_to_string(80, 24, &state, &PromptEditor::default());

        assert!(rendered.contains("# literal **user** `code`"));
        assert!(rendered.contains("Plan"));
        assert!(rendered.contains("Use bold and code."));
        assert!(rendered.contains("let x = 1;"));
        assert!(!rendered.contains("**bold**"));
        assert!(!rendered.contains("```rust"));
    }

    #[test]
    fn reported_tool_table_keeps_borders_and_tail_on_screen() {
        let mut state = UiState::new("fake".into(), None, None);
        state
            .transcript
            .append_exchange("Are these sufficient built-in tools?".into());
        state.transcript.complete_message(1, concat!(
            "| read | Reads text files, optionally selecting a range of lines. |\n",
            "| write | Creates or overwrites text files, creating parent directories when needed. |\n",
            "| edit | Makes precise, exact-text replacements without rewriting the whole file. |\n",
            "| ls | Lists files and folders in a directory. |\n",
            "| find | Finds files using patterns, such as *.py. |\n",
            "| grep | Searches file contents for references to a function. |\n",
            "| bash | Runs terminal commands: tests, builds, Git, scripts, etc. It can also start long-running commands, retrieve their output, and cancel them. |\n",
            "| skill | Loads specialized instructions and supporting resources, such as Wisp development or GitHub workflows. |\n",
            "Additional tools come through MCP integrations."
        ).into());
        for (width, height) in [(100, 40), (60, 20)] {
            let rendered = render_to_string(width, height, &state, &PromptEditor::default());
            assert!(rendered.contains("└"), "{rendered}");
            assert!(rendered.contains("│ skill │"), "{rendered}");
            assert!(rendered.contains("MCP integrations."), "{rendered}");
        }
    }

    #[test]
    fn streamed_and_historical_assistant_events_render_markdown() {
        let chunks = [
            "## Result\n\nUse **bold** and `code`.\n\n",
            "| Item | Count |\n| --- | ---: |\n",
            "| short | 1 |\n",
            "| longer name | 12 |\n\n",
            "- [x] Done\n- [ ] Pending\n",
        ];
        let source = chunks.concat();
        let mut state = UiState::new("fake".into(), None, None);
        state.transcript.append_exchange("show result".into());
        let mut ids = TestIds::default();
        let mut terminal = Terminal::new(TestBackend::new(80, 32)).unwrap();
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        for chunk in chunks {
            let event = wisp_protocol::events::deserialize(json!({
                "type": "message.delta", "turn": 1, "delta": chunk,
                "timestamp": "2026-09-13T00:00:00Z",
                "role": "assistant", "content_index": 0,
                "content_kind": "text"
            }))
            .unwrap();
            reduce(
                &mut state,
                crate::reducer::UiAction::BackendEvent(BackendEvent::from_live(&event).unwrap()),
                &mut ids,
            )
            .unwrap();
            terminal
                .draw(|frame| {
                    render(
                        frame,
                        &state,
                        &mut viewport,
                        &mut cache,
                        &PromptEditor::default(),
                        &connection(),
                        None,
                    )
                })
                .unwrap();
        }
        let streamed = terminal.backend().to_string();
        assert!(streamed.contains("Use bold and code."));
        assert!(streamed.contains("Item        │ Count"));
        assert!(streamed.contains("longer name │    12"));
        assert!(streamed.contains("☑ Done"));
        assert!(streamed.contains("☐ Pending"));
        let (_, _, heading) = style_at_text(terminal.backend(), "Result").unwrap();
        let (_, _, bold) = style_at_text(terminal.backend(), "bold").unwrap();
        assert!(heading.contains(Modifier::BOLD));
        assert!(bold.contains(Modifier::BOLD));

        let completed = wisp_protocol::events::deserialize(json!({
            "type": "message.completed", "message_entry_id": null, "turn": 1, "content": source,
            "timestamp": "2026-09-13T00:00:00Z",
            "role": "assistant", "tool_calls": [], "usage": null,
            "finish_reason": "stop", "response_id": null, "cost": null,
            "context_observation": null
        }))
        .unwrap();
        reduce(
            &mut state,
            crate::reducer::UiAction::BackendEvent(BackendEvent::from_live(&completed).unwrap()),
            &mut ids,
        )
        .unwrap();
        terminal
            .draw(|frame| {
                render(
                    frame,
                    &state,
                    &mut viewport,
                    &mut cache,
                    &PromptEditor::default(),
                    &connection(),
                    None,
                )
            })
            .unwrap();
        assert_eq!(
            terminal.backend().to_string(),
            render_to_string(80, 32, &state, &PromptEditor::default())
        );

        let history = BackendEvent::from_projection_value(&json!({
            "type": "rpc.messages", "command_id": "history-1",
            "session_id": null, "session_path": null, "active_leaf_id": null,
            "truncated": false, "next_before_entry_id": null, "next_after_entry_id": null,
            "messages": [{
                "entry_id": "answer", "role": "assistant", "content": source,
                "content_truncated": false, "tool_calls": []
            }]
        }))
        .unwrap();
        let BackendEvent::MessagesReported { messages, .. } = history else {
            panic!("history event expected");
        };
        state.transcript = messages.transcript;
        for width in [80, 38] {
            let rendered = render_to_string(width, 32, &state, &PromptEditor::default());
            assert!(rendered.contains("Use bold and code."));
            assert!(rendered.contains("longer name │    12"));
            assert!(rendered.contains("☑ Done"));
            assert!(!rendered.contains("**bold**"));
            assert!(!rendered.contains("| --- |"));
        }
    }

    #[test]
    fn closed_fence_syntax_styles_reach_terminal_cells() {
        let mut state = UiState::unconfigured();
        state.transcript.append_exchange("show code".into());
        state.transcript.complete_message(
            1,
            "```rust\nfn demo() {\n    // note\n    let value = \"text\";\n}\n```".into(),
        );
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut viewport = TranscriptViewport::default();
        let mut row_cache = TranscriptRowCache::default();
        terminal
            .draw(|frame| {
                render(
                    frame,
                    &state,
                    &mut viewport,
                    &mut row_cache,
                    &PromptEditor::default(),
                    &connection(),
                    None,
                );
            })
            .unwrap();

        let (keyword_fg, keyword_bg, keyword_modifiers) =
            style_at_text(terminal.backend(), "fn").unwrap();
        assert_eq!(keyword_fg, Palette::default().accent);
        assert_eq!(keyword_bg, Palette::default().surface);
        assert!(keyword_modifiers.contains(Modifier::BOLD));
        let (comment_fg, comment_bg, comment_modifiers) =
            style_at_text(terminal.backend(), "// note").unwrap();
        assert_eq!(comment_fg, Palette::default().muted);
        assert_eq!(comment_bg, Palette::default().surface);
        assert!(comment_modifiers.contains(Modifier::ITALIC));
        let (string_fg, string_bg, _) = style_at_text(terminal.backend(), "\"text\"").unwrap();
        assert_eq!(string_fg, Palette::default().success);
        assert_eq!(string_bg, Palette::default().surface);
    }

    #[test]
    fn monochrome_diff_rows_keep_readable_pairs_and_noncolor_signs() {
        for theme in crate::theme::themes() {
            for (kind, text) in [
                (DetailRowKind::Addition, "+ added"),
                (DetailRowKind::Deletion, "- deleted"),
            ] {
                let line = detail_line(
                    DetailViewRow {
                        anchor: crate::detail_view::DetailAnchor {
                            row_key: 0,
                            byte_offset: 0,
                        },
                        kind,
                        text: text.into(),
                    },
                    theme.palette(true),
                );
                assert_eq!(line.spans[0].content, text);
                let style = line.style.patch(line.spans[0].style);
                assert!(
                    crate::theme::contrast_ratio(style.fg.unwrap(), style.bg.unwrap()) >= 4.5,
                    "{}",
                    theme.slug
                );
            }
        }
    }

    #[test]
    fn semantic_markdown_styles_map_to_terminal_styles() {
        let palette = Palette::default();
        let heading = markdown_span_style(
            Style::default(),
            TranscriptSpanStyle {
                block: BlockStyle::Heading(1),
                ..TranscriptSpanStyle::default()
            },
            palette,
        );
        assert_eq!(heading.fg, Some(palette.heading_1));
        assert!(heading.add_modifier.contains(Modifier::BOLD));

        let code = markdown_span_style(
            Style::default(),
            TranscriptSpanStyle {
                inline: InlineStyle::Code,
                ..TranscriptSpanStyle::default()
            },
            palette,
        );
        assert_eq!(code.fg, Some(palette.code));
        assert_eq!(code.bg, None);
        assert!(code.add_modifier.contains(Modifier::BOLD));

        let link = markdown_span_style(
            Style::default(),
            TranscriptSpanStyle {
                inline: InlineStyle::Link,
                ..TranscriptSpanStyle::default()
            },
            palette,
        );
        assert!(link.add_modifier.contains(Modifier::UNDERLINED));
        assert_eq!(link.fg, Some(palette.secondary));
        // A theme whose secondary matches its body text keeps links in the accent.
        let mut flat = palette;
        flat.secondary = palette.foreground;
        assert_eq!(flat.link(), flat.primary);

        let tool_command = markdown_span_style(
            Style::default().fg(palette.muted),
            TranscriptSpanStyle {
                inline: InlineStyle::ToolCommand,
                ..TranscriptSpanStyle::default()
            },
            palette,
        );
        assert_eq!(tool_command.fg, Some(palette.secondary));
        assert!(!tool_command.add_modifier.contains(Modifier::BOLD));

        let tool_path = markdown_span_style(
            Style::default().fg(palette.muted),
            TranscriptSpanStyle {
                inline: InlineStyle::ToolPath,
                ..TranscriptSpanStyle::default()
            },
            palette,
        );
        assert_eq!(tool_path.fg, Some(palette.foreground));
        assert!(!tool_path.add_modifier.contains(Modifier::UNDERLINED));

        let tool_argument = markdown_span_style(
            Style::default().fg(palette.muted),
            TranscriptSpanStyle {
                inline: InlineStyle::ToolArgument,
                ..TranscriptSpanStyle::default()
            },
            palette,
        );
        assert_eq!(tool_argument.fg, Some(palette.secondary));

        let uniform_code = markdown_span_style(
            Style::default(),
            TranscriptSpanStyle {
                block: BlockStyle::Code,
                ..TranscriptSpanStyle::default()
            },
            palette,
        );
        assert_eq!(uniform_code.fg, Some(palette.foreground));
        assert_eq!(uniform_code.bg, Some(palette.surface));

        let keyword = markdown_span_style(
            Style::default().bg(palette.surface),
            TranscriptSpanStyle {
                block: BlockStyle::Code,
                syntax: SyntaxClass::Keyword,
                ..TranscriptSpanStyle::default()
            },
            palette,
        );
        assert_eq!(keyword.fg, Some(palette.accent));
        assert_eq!(keyword.bg, Some(palette.surface));
        assert!(keyword.add_modifier.contains(Modifier::BOLD));

        let comment = markdown_span_style(
            Style::default(),
            TranscriptSpanStyle {
                block: BlockStyle::Code,
                syntax: SyntaxClass::Comment,
                ..TranscriptSpanStyle::default()
            },
            palette,
        );
        assert_eq!(comment.fg, Some(palette.muted));
        assert!(comment.add_modifier.contains(Modifier::ITALIC));
    }

    #[test]
    fn transcript_live_view_only_renders_the_current_retained_turn() {
        let mut state = UiState::unconfigured();
        state.transcript.append_exchange("first prompt".into());
        state.transcript.complete_message(1, "first answer".into());
        state.transcript.append_exchange("second prompt".into());
        state.transcript.complete_message(2, "second answer".into());

        let rendered = render_to_string(80, 24, &state, &PromptEditor::default());

        assert!(!rendered.contains("first prompt"));
        assert!(!rendered.contains("first answer"));
        assert!(rendered.contains("second prompt"));
        assert!(rendered.contains("second answer"));
        assert_eq!(state.transcript.entries().len(), 4);
    }

    #[test]
    fn transcript_auto_follows_wrapped_output_tail() {
        let mut state = UiState::unconfigured();
        state.transcript.append_exchange("hello".into());
        state
            .transcript
            .complete_message(1, format!("{}TAIL", "wrapped output ".repeat(80)));
        let rendered = render_to_string(40, 14, &state, &PromptEditor::default());
        assert!(rendered.contains("TAIL"));
    }
    fn render_bash_card(
        command: &str,
        result: Option<(bool, Option<&str>)>,
        width: u16,
        expanded: bool,
    ) -> String {
        let mut state = UiState::unconfigured();
        state.transcript.append_prompt("run it".into());
        let card = state
            .transcript
            .observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: "bash-card".into(),
                name: "bash".into(),
                arguments: json!({"command": command}),
                detail_source: crate::tool_detail::ToolDetailSource::None,
            });
        if let Some((is_error, process_state)) = result {
            let mut completed = tool_result("bash-card", "done");
            completed.name = "bash".into();
            completed.is_error = is_error;
            completed.process_state = process_state.map(str::to_owned);
            state.transcript.observe_tool_result(completed);
        }
        let mut cache = TranscriptRowCache::default();
        if expanded {
            cache.fold_mut().expand(card);
        }
        let mut terminal = Terminal::new(TestBackend::new(width, 18)).unwrap();
        terminal
            .draw(|frame| {
                render_interactive(
                    frame,
                    frame.area(),
                    &state,
                    &mut TranscriptViewport::default(),
                    &mut cache,
                    &mut ComposerLayoutCache::default(),
                    &PromptEditor::default(),
                    &connection(),
                    None,
                    None,
                    true,
                    None,
                    0,
                    Palette::default(),
                    &Bindings::default(),
                    Welcome {
                        logo: LogoChoice::AdalBraille,
                        ..Welcome::default()
                    },
                    None,
                    Motion::default(),
                    StatusTimers::default(),
                    None,
                    None,
                );
            })
            .unwrap();
        terminal.backend().to_string()
    }

    #[test]
    fn long_actions_stay_on_one_row_until_the_card_is_expanded() {
        let command =
            "cargo test --workspace --all-features -- --nocapture tests::a_very_long_test_name";
        let collapsed = render_bash_card(command, Some((false, None)), 40, false);
        let action = collapsed
            .lines()
            .find(|line| line.contains("• Ran"))
            .expect("action row");
        assert!(action.contains("Ran cargo test"), "{collapsed}");
        assert!(action.contains('…'), "{collapsed}");
        assert!(!collapsed.contains("a_very_long_test_name"), "{collapsed}");

        // Expanded, the command wraps whole instead.
        let expanded = render_bash_card(command, Some((false, None)), 40, true);
        assert!(
            expanded
                .lines()
                .filter(|line| line.contains("nocapture"))
                .all(|line| !line.contains('…')),
            "{expanded}"
        );
        assert!(expanded.contains("ong_test_name"), "{expanded}");

        // A diff's change counts stay visible when its path is cut.
        let (diff, _) = render_file_card(
            "edit",
            json!({
                "path": "src/wisp/providers/a/deeply/nested/module/with/a/long/name.py",
                "edits": [{"oldText": "a\n", "newText": "b\n"}]
            }),
            None,
            false,
            40,
        );
        let diff_action = diff
            .lines()
            .find(|line| line.contains("• Edited"))
            .expect("diff action row");
        assert!(diff_action.contains('…'), "{diff}");
        assert!(diff_action.contains("+1 -1"), "{diff}");
    }

    #[test]
    fn each_tool_state_renders_its_marker_at_thirty_columns() {
        for (result, marker) in [
            (None, "●"),
            (Some((false, None)), "•"),
            (Some((true, None)), "✗"),
            (Some((false, Some("cancelled"))), "⊘"),
        ] {
            let rendered = render_bash_card("echo a long enough command to cut", result, 30, false);
            let action = rendered
                .lines()
                .find(|line| line.contains(marker))
                .unwrap_or_else(|| panic!("{marker}: {rendered}"));
            assert!(action.contains('…'), "{rendered}");
            if marker == "⊘" {
                // The status note is kept whole; the command is cut instead.
                assert!(action.contains("… · cancelled"), "{rendered}");
            }
        }
    }

    #[test]
    fn browse_hint_appears_during_work_and_recedes_at_idle() {
        let mut state = UiState::unconfigured();
        let focus = super::FooterFocus::Composer { menu: false };
        assert!(!footer_hints(&state, &Bindings::default(), focus, 120).contains("browse"));
        state.transcript.append_prompt("hello".into());
        for width in [56, 120] {
            assert!(footer_hints(&state, &Bindings::default(), focus, width).is_empty());
        }

        let mut running = UiState::new("fake".into(), None, None);
        running.view_status = ViewStatus::Running;
        running.interaction_status = crate::reducer::InteractionStatus::Running;
        running.current_command = Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        });
        running.transcript.append_prompt("hello".into());
        assert!(running.active_prompt_editable());
        let hints = footer_hints(&running, &Bindings::default(), focus, 200);
        assert_eq!(hints, "Esc interrupt · F6 browse");
    }

    #[test]
    fn footer_hints_stay_whole() {
        let mut state = UiState::new("fake".into(), Some("model-x".into()), None);
        state.workspace_cwd = Some("/srv/wisp".into());
        state.git_branch = Some("feat/footer".into());
        state.transcript.append_prompt("hello".into());
        for width in [80, 150] {
            let screen = render_to_string(width, 20, &state, &PromptEditor::default());
            let lines: Vec<_> = screen.lines().collect();
            let footer = lines[lines.len() - 1].trim_matches('"');
            assert!(footer.trim_start().starts_with("model-x "), "{footer}");
            assert!(footer.trim_end().ends_with("ctx ~?"), "{footer}");
            assert!(!footer.contains("help"), "{footer}");
            let mut active = running_state();
            active.model = state.model.clone();
            let screen = render_to_string(width, 20, &active, &PromptEditor::default());
            let footer = screen.lines().last().unwrap().trim_matches('"');
            // Each hint on the right is a whole key and action, set apart by `│`.
            let hints_start = footer
                .find("Esc interrupt")
                .unwrap_or_else(|| panic!("{footer}"));
            let hints = footer[hints_start..]
                .split(" │ ")
                .map(str::trim)
                .collect::<Vec<_>>();
            assert!(!hints.is_empty(), "{footer}");
            for hint in hints {
                assert!(
                    ["Esc interrupt", "F6 browse", "Ctrl+P panel"].contains(&hint),
                    "{width}: {hint:?} in {footer}"
                );
            }
        }
    }

    #[test]
    fn running_footer_orders_panel_hint() {
        let mut state = UiState::new("fake".into(), None, None);
        state.view_status = ViewStatus::Running;
        state.interaction_status = InteractionStatus::Running;
        state.current_command = Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        });
        state.transcript.append_prompt("hello".into());
        let footer = |width| {
            render_to_string(width, 18, &state, &PromptEditor::default())
                .lines()
                .last()
                .unwrap()
                .to_owned()
        };
        let wide = footer(140);
        assert!(
            wide.contains("Esc interrupt │ Ctrl+P panel │ F6 browse"),
            "{wide}"
        );
        // A narrow row drops the panel hint before the others.
        let narrow = footer(40);
        assert!(
            narrow.contains("Esc interrupt") && narrow.contains("ctx"),
            "{narrow}"
        );
        assert!(!narrow.contains("panel"), "{narrow}");
    }

    #[test]
    fn running_command_offers_background_key() {
        struct Ids;
        impl crate::reducer::CommandIdSource for Ids {
            fn next_id(&mut self, kind: crate::reducer::CommandKind) -> String {
                format!("{}-1", kind.prefix())
            }
        }
        let mut state = UiState::new("fake".into(), None, None);
        state.view_status = ViewStatus::Running;
        state.interaction_status = InteractionStatus::Running;
        state.transcript.append_prompt("run the tests".into());
        let footer = |state: &UiState| {
            render_to_string(160, 18, state, &PromptEditor::default())
                .lines()
                .last()
                .unwrap()
                .to_owned()
        };
        assert!(!footer(&state).contains("background"));

        let call = crate::reducer::BackendEvent::from_projection_value(&serde_json::json!({
            "type": "tool.call", "call_id": "suite", "name": "bash",
            "arguments": {"command": "make test"}
        }))
        .unwrap();
        crate::reducer::reduce(
            &mut state,
            crate::reducer::UiAction::BackendEvent(call),
            &mut Ids,
        )
        .unwrap();

        let shown = footer(&state);
        assert!(
            shown.contains("Esc interrupt │ Ctrl+B background"),
            "{shown}"
        );
    }

    #[test]
    fn chosen_effort_is_bold() {
        let mut state = UiState::new("fake".into(), Some("model-x".into()), None);
        state.effort = Some("high".into());
        let line = Line::from(footer_model(&state));
        let effort = line
            .spans
            .iter()
            .find(|span| span.content == "high")
            .unwrap();
        assert!(effort.style.add_modifier.contains(Modifier::BOLD));
    }

    fn with_permissions(
        state: &mut UiState,
        mode: PermissionMode,
        saved_mode: Option<PermissionMode>,
        session_only_yolo: bool,
    ) {
        state.permissions.snapshot = Some(std::sync::Arc::new(
            wisp_protocol::events::PermissionState {
                mode,
                saved_mode,
                project_path: Some("/srv/wisp".into()),
                session_only_yolo,
                command_allow_rules: Vec::new(),
            },
        ));
    }

    #[test]
    fn footer_names_permission_scope() {
        use PermissionMode::{Ask, Yolo};
        for (mode, saved, session_only, shown) in [
            (Ask, Some(Ask), false, "Ask"),
            (Yolo, Some(Yolo), false, "YOLO"),
            (Yolo, Some(Ask), false, "YOLO (session)"),
            (Yolo, None, true, "YOLO (session)"),
            (PermissionMode::Auto, None, false, "Auto (edits, session)"),
            (
                PermissionMode::AutoCommands,
                Some(PermissionMode::AutoCommands),
                false,
                "Auto (commands)",
            ),
        ] {
            let mut state = UiState::new("fake".into(), Some("model-x".into()), None);
            let unknown = render_to_string(100, 20, &state, &PromptEditor::default());
            assert!(!unknown.lines().last().unwrap().contains("Ask"));
            with_permissions(&mut state, mode, saved, session_only);
            for width in [48, 140] {
                let screen = render_to_string(width, 20, &state, &PromptEditor::default());
                assert!(
                    screen
                        .lines()
                        .rev()
                        .take(2)
                        .any(|line| line.contains(shown)),
                    "{screen}"
                );
            }
        }
    }

    #[test]
    fn compact_plan_precedes_optional_context() {
        for (mut state, mode, label) in [
            (
                UiState::new("fake".into(), None, None),
                PermissionMode::Auto,
                "edits/session plan",
            ),
            (running_state(), PermissionMode::Yolo, "YOLO/session plan"),
        ] {
            state.mode = AgentMode::Plan;
            state.mode_confirmed = true;
            with_permissions(&mut state, mode, None, false);
            state.context.budget = Some(ContextBudget {
                estimate: ContextEstimate {
                    total_tokens: 30_000,
                },
                observed_tokens: None,
                observed_is_current: false,
                effective_tokens: None,
                accounting_method: ContextAccountingMethod::FullyEstimated,
                context_window: Some(100_000),
                reserve_tokens: 0,
            });
            let screen = render_to_string(30, 20, &state, &PromptEditor::default());
            let footer = screen.lines().last().unwrap();
            assert!(footer.contains(label), "{screen}");
            if state.view_status == ViewStatus::Running {
                assert!(footer.contains("Esc"), "{screen}");
            }
        }
    }

    #[test]
    fn compact_plan_preserves_deny() {
        let mut state = UiState::new("fake".into(), None, None);
        state.mode = AgentMode::Plan;
        state.mode_confirmed = true;
        state.view_status = ViewStatus::WaitingForTrust;
        state.pending_trust_project_path = Some("/repo".into());
        with_permissions(&mut state, PermissionMode::Auto, None, false);
        for notice in [None, Some("Review this change")] {
            let screen =
                render_to_string_with_notice(30, 20, &state, &PromptEditor::default(), notice);
            let footer = screen.lines().last().unwrap();
            assert!(
                footer.contains("n deny") && footer.contains("edits/session plan"),
                "{screen}"
            );
        }
    }

    #[test]
    fn compact_approval_keeps_scope() {
        let mut state = UiState::new("fake".into(), Some("model".into()), None);
        state.view_status = ViewStatus::WaitingForApproval;
        with_permissions(&mut state, PermissionMode::AutoCommands, None, false);
        for (width, scope) in [(30, "cmds/session"), (48, "Auto (commands, session)")] {
            let screen = render_to_string(width, 20, &state, &PromptEditor::default());
            let footer = screen.lines().last().unwrap();
            assert!(
                footer.contains("approval") && footer.contains(scope),
                "{width}: {screen}"
            );
        }
        with_permissions(
            &mut state,
            PermissionMode::Ask,
            Some(PermissionMode::Ask),
            false,
        );
        let screen = render_to_string(40, 20, &state, &PromptEditor::default());
        let footer = screen.lines().last().unwrap();
        assert!(
            footer.contains("approval") && footer.contains("Ask") && footer.contains("ctx"),
            "{footer}"
        );
    }

    #[test]
    fn tiny_notice_preserves_scope() {
        let mut state = UiState::new("fake".into(), None, None);
        state.interaction_status = InteractionStatus::Compacting;
        with_permissions(&mut state, PermissionMode::Auto, None, false);
        let screen = render_to_string_with_notice(
            30,
            18,
            &state,
            &PromptEditor::default(),
            Some("Review this change"),
        );
        let footer = screen.lines().last().unwrap();
        assert!(
            screen.contains("Compacting context")
                && footer.contains("edits/session")
                && screen.contains("Review this change"),
            "{screen}"
        );
    }

    #[test]
    fn yolo_survives_narrow_and_short_layouts() {
        let draw = |width: u16, height: u16| {
            let mut state = UiState::new(
                "fake".into(),
                Some("a-long-model-name".into()),
                Some("high".into()),
            );
            state.mode_confirmed = true;
            with_permissions(
                &mut state,
                PermissionMode::Yolo,
                Some(PermissionMode::Yolo),
                false,
            );
            render_to_string(width, height, &state, &PromptEditor::default())
        };
        // The compact row drops the model and effort before the permission.
        let padded = draw(32, 20);
        assert!(padded.lines().last().unwrap().contains("YOLO"), "{padded}");
        assert!(!padded.contains("high"), "{padded}");
        // Short terminals keep the scope on the same row as the model.
        let short = draw(100, 12);
        let footer = short.lines().last().unwrap();
        assert!(
            ["a-long-model-name", "YOLO", "ctx"]
                .iter()
                .all(|part| footer.contains(part)),
            "{short}"
        );
        // Short and narrow at once, even the longer session label keeps its room.
        for (width, height) in [(40, 12), (30, 8)] {
            let mut state = UiState::new("fake".into(), Some("model-x".into()), None);
            state.mode_confirmed = true;
            with_permissions(&mut state, PermissionMode::Yolo, None, true);
            let screen = render_to_string(width, height, &state, &PromptEditor::default());
            let footer = screen.lines().last().unwrap();
            assert!(
                footer.contains("YOLO (session)"),
                "{width}x{height}\n{screen}"
            );
        }
        // During a run the status line names the run, and the footer keeps YOLO.
        let mut running = UiState::new("fake".into(), Some("model-x".into()), None);
        with_permissions(&mut running, PermissionMode::Yolo, None, true);
        running.view_status = ViewStatus::Running;
        running.interaction_status = crate::reducer::InteractionStatus::Compacting;
        let compacting = render_to_string(100, 12, &running, &PromptEditor::default());
        let footer = compacting.lines().last().unwrap();
        assert!(footer.contains("YOLO (session)"), "{compacting}");
    }

    #[test]
    fn unset_effort_shows_model_default() {
        // A documented default, an undocumented one, and a model without effort.
        for (model, shown) in [
            ("one", Some("medium")),
            ("two", Some("default")),
            ("three", None),
        ] {
            let mut state = UiState::new("alpha".into(), Some(model.into()), None);
            state.model_catalog = Some(
                serde_json::from_value(serde_json::json!({
                    "selection": {"provider": "alpha", "model": model,
                        "effective_model": model, "catalog_model": model, "effort": null},
                    "providers": [{"name": "alpha", "display_name": "Alpha",
                        "default_model": "one", "available": true, "models": [
                            {"id": "one", "effort_levels": ["low", "medium"],
                                "default_effort": "medium"},
                            {"id": "two", "effort_levels": ["low", "high"]},
                            {"id": "three", "effort_levels": []}]}]
                }))
                .unwrap(),
            );
            let line = Line::from(footer_model(&state));
            match shown {
                Some(level) => {
                    assert_eq!(line.to_string(), format!("{model} · {level}"));
                    let effort = line
                        .spans
                        .iter()
                        .find(|span| span.content == level)
                        .unwrap();
                    assert!(!effort.style.add_modifier.contains(Modifier::BOLD));
                    let identity = header_identity(&state).unwrap();
                    assert!(identity.ends_with(&format!(" · {level}")), "{identity}");
                }
                None => assert_eq!(line.to_string(), model),
            }
        }
    }

    #[test]
    fn status_markers_are_distinct_single_column_shapes() {
        use crate::tool_cards::ToolStatus;
        let marker = |status| ActionMark::from(status).marker().trim_end();
        for status in [
            ToolStatus::Requested,
            ToolStatus::AwaitingApproval,
            ToolStatus::Running,
            ToolStatus::Done,
            ToolStatus::Error,
            ToolStatus::Denied,
            ToolStatus::Cancelled,
        ] {
            // A double-width or emoji glyph would shift the whole action line.
            assert_eq!(marker(status).width(), 1, "{status:?}");
        }
        for frame in SPINNER_FRAMES {
            assert_eq!(frame.width(), 1);
        }
        let outcomes = [
            ActionMark::Verified.marker().trim_end(),
            marker(ToolStatus::AwaitingApproval),
            marker(ToolStatus::Done),
            marker(ToolStatus::Error),
            marker(ToolStatus::Denied),
            marker(ToolStatus::Running),
        ];
        let distinct: std::collections::HashSet<_> = outcomes.iter().collect();
        assert_eq!(distinct.len(), outcomes.len());
        assert_eq!(marker(ToolStatus::Denied), marker(ToolStatus::Cancelled));
    }

    #[test]
    fn only_active_tool_markers_spin_and_terminal_results_stay_steady() {
        use crate::tool_cards::ToolCallInput;
        let draw_with_motion = |state: &UiState, tick, palette, selected, mode| {
            let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
            let mut viewport = TranscriptViewport::default();
            let mut cache = TranscriptRowCache::medium();
            let mut composer_layout_cache = ComposerLayoutCache::default();
            terminal
                .draw(|frame| {
                    render_interactive(
                        frame,
                        frame.area(),
                        state,
                        &mut viewport,
                        &mut cache,
                        &mut composer_layout_cache,
                        &PromptEditor::default(),
                        &connection(),
                        None,
                        selected,
                        true,
                        None,
                        tick,
                        palette,
                        &Bindings::default(),
                        Welcome {
                            logo: LogoChoice::AdalBraille,
                            ..Welcome::default()
                        },
                        None,
                        Motion {
                            mode,
                            ..Motion::default()
                        },
                        StatusTimers {
                            run: None,
                            activity: Some(std::time::Duration::from_millis(100)),
                        },
                        None,
                        None,
                    );
                })
                .unwrap();
            terminal.backend().buffer().clone()
        };
        let draw = |state: &UiState, tick, palette, selected| {
            draw_with_motion(state, tick, palette, selected, MotionMode::Smooth)
        };
        // Only the animation tick changes; even a change in timer text is a failure.
        let spinning = |first: &ratatui::buffer::Buffer, later: &ratatui::buffer::Buffer| {
            let mut count = 0;
            for (a, b) in first.content.iter().zip(&later.content) {
                if a != b {
                    assert!(
                        SPINNER_FRAMES.contains(&a.symbol())
                            && SPINNER_FRAMES.contains(&b.symbol()),
                        "non-spinner cell changed: {a:?} -> {b:?}"
                    );
                    count += 1;
                }
            }
            count
        };
        for palette in [Palette::default(), crate::theme::themes()[0].palette(true)] {
            for tool in ["bash", "read"] {
                for outcome in ["success", "error", "denied", "cancelled"] {
                    let mut state = UiState::new("fake".into(), None, None);
                    state.view_status = ViewStatus::Running;
                    state.interaction_status = crate::reducer::InteractionStatus::Running;
                    state.transcript.append_prompt("run a check".into());
                    if tool == "read" {
                        state.transcript.observe_tool_call(ToolCallInput {
                            call_id: "earlier".into(),
                            name: "read".into(),
                            arguments: json!({"path": "earlier.txt"}),
                            detail_source: crate::tool_detail::ToolDetailSource::None,
                        });
                        state
                            .transcript
                            .observe_tool_result(tool_result("earlier", "finished"));
                    }
                    let call = ToolCallInput {
                        call_id: "pulse".into(),
                        name: tool.into(),
                        arguments: json!({"command": "cargo test"}),
                        detail_source: crate::tool_detail::ToolDetailSource::None,
                    };
                    // The card's marker and the status line both turn while the call runs.
                    state.transcript.observe_tool_call(call.clone());
                    assert_eq!(
                        spinning(
                            &draw(&state, 0, palette, None),
                            &draw(&state, 1, palette, None)
                        ),
                        2
                    );
                    assert_eq!(
                        spinning(
                            &draw_with_motion(&state, 0, palette, None, MotionMode::Still),
                            &draw_with_motion(&state, 3, palette, None, MotionMode::Still)
                        ),
                        0
                    );
                    // Awaiting approval, the card's bullet holds still.
                    state.transcript.observe_approval_requested(call);
                    assert_eq!(
                        spinning(
                            &draw(&state, 0, palette, None),
                            &draw(&state, 1, palette, None)
                        ),
                        1
                    );
                    if outcome == "denied" {
                        state
                            .transcript
                            .observe_approval_resolved("pulse", false, None);
                    } else {
                        state
                            .transcript
                            .observe_approval_resolved("pulse", true, None);
                        let first = draw(&state, 0, palette, None);
                        let later = draw(&state, 1, palette, None);
                        let selected = state
                            .transcript
                            .entries()
                            .iter()
                            .find(|entry| entry.tool_card().is_some())
                            .map(|entry| BrowseTarget::Entry(entry.id));
                        assert_eq!(
                            spinning(
                                &draw(&state, 0, palette, selected),
                                &draw(&state, 1, palette, selected)
                            ),
                            2
                        );
                        // Only the markers change between ticks, and they change shape,
                        // so the activity also reads in monochrome.
                        assert_eq!(spinning(&first, &later), 2, "{outcome}");
                        let mut result = tool_result("pulse", "finished");
                        result.is_error = outcome == "error";
                        if outcome == "cancelled" {
                            result.process_state = Some("cancelled".into());
                        }
                        state.transcript.observe_tool_result(result);
                    }
                    // Once the call settles, only the status line keeps turning.
                    let settled = draw(&state, 0, palette, None);
                    assert_eq!(
                        spinning(&settled, &draw(&state, 1, palette, None)),
                        1,
                        "{outcome}"
                    );
                    let marker = match outcome {
                        "success" => "•",
                        "error" => "✗",
                        _ => "⊘",
                    };
                    assert!(
                        settled.content.iter().any(|cell| cell.symbol() == marker),
                        "{outcome}"
                    );
                }
            }
        }
    }

    #[test]
    fn status_line_follows_the_run() {
        let status = |rendered: &str| {
            // The status line is the last spinning row; running cards spin above it.
            rendered
                .lines()
                .rev()
                .find(|line| SPINNER_FRAMES.iter().any(|frame| line.contains(frame)))
                .unwrap_or_else(|| panic!("status line: {rendered}"))
                .to_owned()
        };
        let mut state = UiState::new("fake".into(), None, None);
        state.view_status = ViewStatus::Running;
        state.interaction_status = crate::reducer::InteractionStatus::Running;
        state.transcript.append_prompt("check this".into());
        let waiting = render_to_string_with_activity(80, 18, &state, 0);
        assert!(status(&waiting).contains("⠋ Working…"), "{waiting}");
        state
            .transcript
            .append_message_delta(1, "I will check that.");
        state
            .transcript
            .complete_message(1, "I will check that.".into());
        state.transcript.append_thinking_delta(2, "Next step");
        let thinking = render_to_string_with_activity(80, 18, &state, 1);
        assert!(status(&thinking).contains("⠙ Thinking…"), "{thinking}");
        for index in 0..20 {
            state
                .transcript
                .observe_tool_call(crate::tool_cards::ToolCallInput {
                    call_id: format!("tool-{index}"),
                    name: "bash".into(),
                    arguments: json!({"command": format!("check {index}")}),
                    detail_source: crate::tool_detail::ToolDetailSource::None,
                });
        }
        // The latest call in progress names the run, at every size.
        for (width, height) in [(80, 18), (30, 8)] {
            let running = render_to_string_with_activity(width, height, &state, 1);
            let line = status(&running);
            // A narrow row clips the command.
            assert!(line.contains(" Bash c"), "{running}");
            assert!(width < 80 || line.contains(" Bash check 19"), "{running}");
            assert!(!line.contains("Working"), "{running}");
        }
        for index in 0..20 {
            state
                .transcript
                .observe_tool_result(tool_result(&format!("tool-{index}"), "done"));
        }
        let between_steps = render_to_string_with_activity(80, 18, &state, 2);
        assert!(
            status(&between_steps).contains("⠹ Working…"),
            "{between_steps}"
        );

        state
            .transcript
            .observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: "process-poll".into(),
                name: "bash".into(),
                arguments: json!({"operation": "poll", "process_id": "process-1"}),
                detail_source: crate::tool_detail::ToolDetailSource::None,
            });
        let mut process_result = tool_result("process-poll", "still running");
        process_result.name = "bash".into();
        process_result.process_id = Some("process-1".into());
        process_result.process_state = Some("running".into());
        state.transcript.observe_tool_result(process_result);
        // A background process never names the run, even one the agent just polled.
        let process = render_to_string_with_activity(80, 18, &state, 3);
        assert!(status(&process).contains("⠸ Working…"), "{process}");
        assert!(!status(&process).contains("Process"), "{process}");

        for status in [
            ViewStatus::Idle,
            ViewStatus::Error,
            ViewStatus::WaitingForApproval,
            ViewStatus::WaitingForTrust,
        ] {
            state.view_status = status;
            state.interaction_status = crate::reducer::InteractionStatus::Idle;
            let done = render_to_string_with_activity(80, 18, &state, 1);
            assert!(!done.contains("⠙"), "{done}");
        }
    }

    #[test]
    fn status_line_responding_and_tool_telemetry() {
        let mut state = running_state();
        state.run_progress = Some(crate::reducer::RunProgress {
            prompt: state.transcript.entries()[1].id,
            turn: 2,
            completed_output_tokens: 9_000,
            streaming_bytes: 1_800,
        });
        state.context.budget = Some(ContextBudget {
            estimate: ContextEstimate {
                total_tokens: 55_500,
            },
            observed_tokens: Some(55_500),
            observed_is_current: true,
            effective_tokens: None,
            accounting_method: ContextAccountingMethod::ProviderObserved,
            context_window: Some(400_000),
            reserve_tokens: 20_000,
        });
        state.transcript.begin_message(2);
        state.transcript.append_message_delta(2, "Here is the fix");

        let draw_row = |state: &UiState, width: u16, frame_idx: u8, timers: StatusTimers| {
            let mut terminal = Terminal::new(TestBackend::new(width, 1)).unwrap();
            let mut stop_rect = None;
            terminal
                .draw(|frame| {
                    stop_rect = render_status_line(
                        frame,
                        frame.area(),
                        state,
                        frame_idx,
                        MotionMode::Smooth,
                        timers,
                        false,
                        None,
                        Palette::default(),
                    );
                })
                .unwrap();
            let text = (0..width)
                .map(|x| terminal.backend().buffer()[(x, 0)].symbol())
                .collect::<String>();
            (text, stop_rect)
        };

        let (responding, stop) = draw_row(
            &state,
            100,
            2,
            StatusTimers {
                run: Some(std::time::Duration::from_secs(12)),
                activity: Some(std::time::Duration::from_secs(3)),
            },
        );
        assert!(stop.is_some());
        assert!(responding.starts_with("⠹ Responding… 3.0s"), "{responding}");
        assert!(
            responding.ends_with("12s · ⇣9.45k · 55.5K / 400K  [stop]"),
            "{responding}"
        );

        state
            .transcript
            .complete_message(2, "Running checks.".into());
        state
            .transcript
            .observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: "cargo-check".into(),
                name: "bash".into(),
                arguments: json!({
                    "command": "cargo test --workspace --all-features -- --nocapture"
                }),
                detail_source: crate::tool_detail::ToolDetailSource::None,
            });
        let (tool_row, tool_stop) = draw_row(
            &state,
            72,
            3,
            StatusTimers {
                run: Some(std::time::Duration::from_secs(18)),
                activity: None,
            },
        );
        assert!(tool_stop.is_some());
        assert!(tool_row.starts_with("⠸ Bash Rust tests "), "{tool_row}");
        // At a fixed animation tick, the tool timer should follow the supplied
        // frame snapshot, even across a change in label width.
        for (ms, label) in [(99, "<0.1s"), (100, "0.1s")] {
            let (row, _) = draw_row(
                &state,
                100,
                3,
                StatusTimers {
                    run: None,
                    activity: Some(std::time::Duration::from_millis(ms)),
                },
            );
            assert!(row.split_whitespace().any(|word| word == label), "{row}");
        }
        assert!(
            tool_row.contains("18s · ⇣9.45k · 55.5K / 400K  [stop]"),
            "{tool_row}"
        );

        state
            .transcript
            .observe_tool_result(tool_result("cargo-check", "ok"));
        state
            .transcript
            .observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: "read-long".into(),
                name: "read".into(),
                arguments: json!({
                    "path": "src/wisp/agent/loop/boundary_transitions.rs"
                }),
                detail_source: crate::tool_detail::ToolDetailSource::None,
            });
        let (clipped_row, clipped_stop) = draw_row(
            &state,
            55,
            3,
            StatusTimers {
                run: Some(std::time::Duration::from_secs(18)),
                activity: None,
            },
        );
        assert!(clipped_stop.is_some());
        assert!(clipped_row.starts_with("⠸ Read src/"), "{clipped_row}");
        assert!(clipped_row.contains('…'), "{clipped_row}");
        assert!(clipped_row.ends_with("[stop]"), "{clipped_row}");
    }

    #[test]
    fn context_thresholds_and_alignment() {
        let mut state = running_state();
        let make_budget = |used| ContextBudget {
            estimate: ContextEstimate { total_tokens: used },
            observed_tokens: Some(used),
            observed_is_current: true,
            effective_tokens: None,
            accounting_method: ContextAccountingMethod::ProviderObserved,
            context_window: Some(400_000),
            reserve_tokens: 20_000,
        };
        let palette = Palette::default();
        let draw_with_panel = |state: &UiState, panel_docked| {
            let mut terminal = Terminal::new(TestBackend::new(100, 1)).unwrap();
            let mut stop_rect = None;
            terminal
                .draw(|frame| {
                    stop_rect = render_status_line(
                        frame,
                        frame.area(),
                        state,
                        0,
                        MotionMode::Still,
                        StatusTimers::default(),
                        panel_docked,
                        None,
                        palette,
                    );
                })
                .unwrap();
            let text = (0..100)
                .map(|x| terminal.backend().buffer()[(x, 0)].symbol())
                .collect::<String>();
            (text, terminal, stop_rect)
        };

        let cases = [
            (200_000, "200K / 400K", palette.muted, false),
            (320_000, "320K / 400K", palette.warning, true),
            (380_000, "380K / 400K", palette.error, true),
        ];
        let mut stop_positions = Vec::new();
        for (used, label, expected_color, shown_when_docked) in cases {
            state.context.budget = Some(make_budget(used));
            let (undocked_text, backend, stop_rect) = draw_with_panel(&state, false);
            assert!(undocked_text.contains(label), "{undocked_text}");
            assert_eq!(
                style_at_text(backend.backend(), label).unwrap().0,
                expected_color
            );
            stop_positions.push(stop_rect.expect("stop rect").x);

            let (docked_text, _, _) = draw_with_panel(&state, true);
            assert_eq!(
                docked_text.contains(label),
                shown_when_docked,
                "{docked_text}"
            );
        }
        assert_eq!(stop_positions, vec![stop_positions[0]; 3]);
    }

    #[test]
    fn compact_token_and_stream_formatters() {
        for (tokens, expected) in [
            (0, "0"),
            (999, "999"),
            (1_000, "1K"),
            (55_500, "55.5K"),
            (400_000, "400K"),
            (1_200_000, "1.2M"),
        ] {
            assert_eq!(crate::context_split::compact_tokens_upper(tokens), expected);
        }
        for (tokens, expected) in [
            (420, "⇣420"),
            (9_450, "⇣9.45k"),
            (12_340, "⇣12.3k"),
            (1_230_000, "⇣1.23m"),
        ] {
            assert_eq!(format_streamed_tokens(tokens), expected);
        }
    }

    #[test]
    fn manual_compaction_omits_streamed_tokens() {
        let mut state = running_state();
        state.interaction_status = crate::reducer::InteractionStatus::Compacting;
        state.current_command = Some(ActiveCommand {
            id: "compact-1".into(),
            command_type: ActiveCommandType::Compact,
        });
        state.run_progress = Some(crate::reducer::RunProgress {
            prompt: state.transcript.entries()[1].id,
            turn: 6,
            completed_output_tokens: 9_000,
            streaming_bytes: 1_800,
        });
        let mut terminal = Terminal::new(TestBackend::new(100, 1)).unwrap();
        terminal
            .draw(|frame| {
                render_status_line(
                    frame,
                    frame.area(),
                    &state,
                    0,
                    MotionMode::Still,
                    StatusTimers {
                        run: Some(std::time::Duration::from_secs(4)),
                        activity: Some(std::time::Duration::from_secs(4)),
                    },
                    false,
                    None,
                    Palette::default(),
                );
            })
            .unwrap();
        let text = (0..100)
            .map(|x| terminal.backend().buffer()[(x, 0)].symbol())
            .collect::<String>();
        assert!(text.contains("⠋ Compacting context… 4.0s"), "{text}");
        assert!(!text.contains('⇣'), "{text}");
        assert!(text.ends_with("4.0s · ctx ~?  [stop]"), "{text}");
    }

    #[test]
    fn decision_choices_show_explanations_and_collapse_gracefully() {
        let palette = Palette::default();
        let mut state = UiState::unconfigured();
        state.view_status = ViewStatus::WaitingForApproval;
        state.pending_approval = Some(PendingApproval {
            call_id: "call-1".into(),
            name: "edit".into(),
            arguments: json!({"path": "lib.rs"}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            safety: "mutating".into(),
            grants_allowed: true,
            session_only_yolo: false,
            command_prefix: None,
            prompt_reason: None,
            outside_sandbox: false,
            inspection: None,
        });

        // Normal screen shows muted explanations and a contiguous full-width selection band.
        let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
        terminal
            .draw(|frame| {
                render_decision_panel(
                    frame,
                    Rect::new(0, 12, 100, 16),
                    &state,
                    None,
                    Some(1),
                    None,
                    palette,
                );
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        let screen: String = (12..28)
            .map(|y| (0..100).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        for expected in [
            "Run only this tool call.",
            "Allow all calls to this tool until the session ends.",
            "Block this tool call and tell the model.",
        ] {
            assert!(screen.contains(expected), "{screen}");
        }
        let option_row = (12..28)
            .find(|&y| {
                (0..100)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .contains("› 2  Allow edit for this session")
            })
            .unwrap();
        let desc_row = option_row + 1;
        assert!(
            (0..100)
                .map(|x| buf[(x, desc_row)].symbol())
                .collect::<String>()
                .contains("Allow all calls to this tool until the session ends.")
        );
        for x in 2..98 {
            assert_eq!(buf[(x, option_row)].bg, palette.selected);
            assert_eq!(buf[(x, desc_row)].bg, palette.selected);
        }
        assert!(!buf[(7, desc_row)].modifier.contains(Modifier::BOLD));

        // The minimum screen drops descriptions before choices.
        let compact = render_to_string(30, 8, &state, &PromptEditor::default());
        assert!(!compact.contains("Run only this tool call."));
        for choice in ["1  Allow once", "2  Allow for session", "3  Deny"] {
            assert!(compact.contains(choice), "{compact}");
        }

        // Confirm-every-call prioritizes Complete details over choice descriptions when tight.
        state.pending_approval = Some(PendingApproval {
            call_id: "mcp-1".into(),
            name: "propose_mcp_server".into(),
            arguments: json!({"name": "docs", "command": "npx", "args": ["docs"]}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            safety: "confirm".into(),
            grants_allowed: false,
            session_only_yolo: false,
            command_prefix: None,
            prompt_reason: None,
            outside_sandbox: false,
            inspection: None,
        });
        let wide_confirm = render_to_string(100, 28, &state, &PromptEditor::default());
        assert!(wide_confirm.contains("Apply this change once; Wisp asks again next time."));
        assert!(wide_confirm.contains("Cancel without changing saved servers."));
        assert!(decision_panel_complete(
            &state,
            Rect::new(0, 0, 100, 28),
            None
        ));
        // Tight height where Complete details (2 rows) + separator (1) + 2 choices (2) fit,
        // so descriptions collapse without breaking decision_panel_complete.
        let mut tight = Terminal::new(TestBackend::new(80, 10)).unwrap();
        tight
            .draw(|frame| {
                render_decision_panel(
                    frame,
                    Rect::new(0, 0, 80, 7),
                    &state,
                    None,
                    None,
                    None,
                    palette,
                );
            })
            .unwrap();
        let tight_text = tight.backend().to_string();
        assert!(tight_text.contains("Wisp runs this command every time it starts."));
        assert!(!tight_text.contains("Apply this change once"));

        // Trust prompt shows option explanations when room allows.
        state.view_status = ViewStatus::WaitingForTrust;
        state.pending_approval = None;
        state.pending_trust_project_path = Some("/repo".into());
        let trust = render_to_string(80, 24, &state, &PromptEditor::default());
        assert!(trust.contains("Allow project instructions, skills, and tools here."));
        assert!(trust.contains("Stay untrusted; block project instructions and tools."));
    }

    #[test]
    fn adaptive_footer_prioritizes_attention() {
        use std::sync::Arc;
        use wisp_protocol::events::{
            ContextAccountingMethod, ContextBudget, ContextEstimate, McpServerSnapshot,
            McpServerStatus, McpStatusSnapshot, SessionCostSummary, SessionStats,
            SessionTokenUsage,
        };

        let mut state = UiState::new("fake".into(), Some("model-x".into()), None);
        state.workspace_cwd = Some("/srv/wisp".into());
        state.git_branch = Some("feat/deck".into());
        state.selected_session = Some(SessionIdentity {
            session_id: "a780c86d-4bd9-4baa".into(),
            session_path: "/tmp/s.jsonl".into(),
            session_name: None,
        });
        let budget = ContextBudget {
            estimate: ContextEstimate {
                total_tokens: 84_000,
            },
            observed_tokens: Some(84_000),
            observed_is_current: true,
            effective_tokens: None,
            accounting_method: ContextAccountingMethod::ProviderObserved,
            context_window: Some(200_000),
            reserve_tokens: 1_000,
        };
        state.context.budget = Some(budget.clone());
        state.context.stats = Some(Box::new(SessionStats {
            session_id: None,
            active_message_count: 2,
            compaction_count: 0,
            usage: SessionTokenUsage {
                input_tokens: 1,
                output_tokens: 1,
                total_tokens: 2,
                cache_read_input_tokens: None,
                cache_write_input_tokens: None,
            },
            context: budget,
            compaction: None,
            cost: SessionCostSummary {
                known_usd: "0.14".into(),
                complete: true,
                priced_record_count: 1,
                unpriced_record_count: 0,
            },
            cache_summary: None,
            context_breakdown: None,
            branch: Default::default(),
            used_skill_names: Vec::new(),
        }));
        state.mcp.snapshot = Some(Arc::new(McpStatusSnapshot {
            servers: ["docs", "linear"]
                .into_iter()
                .map(|name| McpServerSnapshot {
                    name: name.into(),
                    status: McpServerStatus::Connected,
                    tool_names: Vec::new(),
                    read_only_tool_names: Vec::new(),
                    read_only_hint_tool_names: Vec::new(),
                    error: None,
                    launch: None,
                    sign_in: None,
                })
                .collect(),
        }));

        let mut terminal = Terminal::new(TestBackend::new(140, 20)).unwrap();
        terminal
            .draw(|frame| {
                render(
                    frame,
                    &state,
                    &mut TranscriptViewport::default(),
                    &mut TranscriptRowCache::default(),
                    &PromptEditor::default(),
                    &connection(),
                    None,
                );
            })
            .unwrap();
        let palette = Palette::default();
        let screen = terminal.backend().to_string();
        assert!(screen.contains("model-x /srv/wisp ⑂ feat/deck"), "{screen}");
        let identity = screen.lines().last().unwrap();
        assert!(
            !identity.contains("idle") && !identity.contains("2 MCP"),
            "{screen}"
        );
        assert!(!identity.contains("Ask"), "{screen}");
        assert!(!screen.contains("#a780c86d"), "{screen}");
        assert!(screen.contains("ctx 42% $0.140"), "{screen}");
        assert!(screen.contains("Ctrl+G help"), "{screen}");
        assert!(!screen.contains(" bg"), "{screen}");
        assert!(!screen.contains(" sub"), "{screen}");

        // Keycaps have no background fill.
        let key = style_at_text(terminal.backend(), "Ctrl+G").unwrap();
        let action = style_at_text(terminal.backend(), " help").unwrap();
        assert_eq!(key.1, action.1);

        // Degraded MCP + running subagent + error/approval state labels.
        state.mcp.snapshot = Some(Arc::new(McpStatusSnapshot {
            servers: vec![McpServerSnapshot {
                name: "docs".into(),
                status: McpServerStatus::Disconnected,
                tool_names: Vec::new(),
                read_only_tool_names: Vec::new(),
                read_only_hint_tool_names: Vec::new(),
                error: None,
                launch: None,
                sign_in: None,
            }],
        }));
        state
            .transcript
            .observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: "sub-1".into(),
                name: crate::script_card::SPAWN_AGENT.into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: json!({"task": "check"}),
            });
        state.view_status = ViewStatus::Running;
        let working = render_to_string(140, 20, &state, &PromptEditor::default());
        assert!(working.contains("Esc interrupt"), "{working}");
        assert!(working.contains("1 MCP off"), "{working}");
        assert!(
            !working.lines().last().unwrap().contains("1 sub"),
            "{working}"
        );

        state.view_status = ViewStatus::WaitingForApproval;
        let approval = render_to_string(140, 20, &state, &PromptEditor::default());
        let row = approval.lines().last().unwrap();
        assert!(row.contains("approval"), "{approval}");
        assert!(
            !approval.contains("y once"),
            "no request to answer: {approval}"
        );

        state.view_status = ViewStatus::Error;
        let mut err_term = Terminal::new(TestBackend::new(140, 20)).unwrap();
        err_term
            .draw(|frame| {
                render(
                    frame,
                    &state,
                    &mut TranscriptViewport::default(),
                    &mut TranscriptRowCache::default(),
                    &PromptEditor::default(),
                    &connection(),
                    None,
                );
            })
            .unwrap();
        let err_screen = err_term.backend().to_string();
        assert!(err_screen.contains("✗ error"), "{err_screen}");
        let (err_fg, _, err_mod) = style_at_text(err_term.backend(), "✗ error").unwrap();
        assert_eq!(Some(err_fg), palette.footer_chip(palette.error).fg);
        assert!(err_mod.contains(Modifier::BOLD));
        let (mcp_fg, _, mcp_mod) = style_at_text(err_term.backend(), "1 MCP off").unwrap();
        assert_eq!(mcp_fg, palette.error);
        assert!(mcp_mod.contains(Modifier::BOLD));

        // Height alone never changes the footer. Narrow columns drop the workspace.
        state.view_status = ViewStatus::Idle;
        let short = render_to_string(140, 14, &state, &PromptEditor::default());
        assert!(
            short.lines().last().unwrap().contains("feat/deck"),
            "{short}"
        );
        let narrow = render_to_string(50, 20, &state, &PromptEditor::default());
        assert!(
            !narrow.lines().last().unwrap().contains("feat/deck"),
            "{narrow}"
        );

        // Cost is opportunistic and the branch can stand alone.
        let at_120 = render_to_string(120, 20, &state, &PromptEditor::default());
        assert!(
            at_120.contains("$0.140") && !at_120.contains("#a780c86d"),
            "{at_120}"
        );

        let tight_deck = render_to_string(64, 20, &state, &PromptEditor::default());
        let telemetry = tight_deck.lines().last().unwrap();
        assert!(
            telemetry.contains("42%") && !telemetry.contains("$0.140"),
            "{tight_deck}"
        );
        assert!(!tight_deck.contains("(84K / 200K)"), "{tight_deck}");

        state.workspace_cwd = Some(String::new());
        let empty_cwd = render_to_string(140, 20, &state, &PromptEditor::default());
        assert!(
            empty_cwd.contains("model-x 1 MCP off ⑂ feat/deck"),
            "{empty_cwd}"
        );
    }
}
