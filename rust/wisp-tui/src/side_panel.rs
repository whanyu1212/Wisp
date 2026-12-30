//! The side panel: live work (plan, running subagents and background processes,
//! approvals, queue, context, and foldable inventories), beside
//! the transcript on a wide terminal or over it as an overlay opened with Ctrl+P.
//!
//! The panel only reads state. The reducer keeps its data loaded while it is on
//! screen (see `UiAction::SetSidePanelVisible`); this module decides where it goes
//! and draws it.

use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::context_split::Split;
use crate::keybindings::{Action as KeyAction, Bindings};
use crate::reducer::UiState;
use crate::reducer::git_diff::{GitDiff, GitDiffSnapshot};
use crate::theme::Palette;
use crate::transcript::TranscriptRole;
use crate::transcript_view::Verbosity;
use crate::ui::{self, sanitize_for_terminal};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEventKind};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Clear, Padding, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
};
use unicode_width::UnicodeWidthStr;
use wisp_protocol::commands::{CodemodePresentation, CodemodeSetting, PermissionMode};
use wisp_protocol::events::SessionBranchSummary;

/// Default width of the Session dock and the minimum manual width.
pub(crate) const PANEL_WIDTH: u16 = 40;

/// Preserve room for file previews and the timeline at the docking threshold.
const DETAIL_WIDTH: u16 = 44;

/// The widest a docked panel grows on its own, so long paths and names fit without
/// the panel becoming a second transcript. Dragging its border can go wider.
const MAX_PANEL_WIDTH: u16 = 76;

/// Columns straddling the panel's left edge that start a resize: one column left
/// of the seam, the left edge itself, and one column inside the left margin, so the
/// pointer finds the handle easily without a hairline target.
const BORDER_HIT_WIDTH: u16 = 3;

/// Two clicks on the border this close together are a double-click.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// What the transcript keeps beside a docked panel: replies wrap at 100 columns,
/// plus the turn rail and the conversation margins.
const MIN_TRANSCRIPT_WIDTH: u16 = 104;

/// Minimum transcript width preserved when the user explicitly drags the docked panel wider.
const MIN_DRAGGED_TRANSCRIPT_WIDTH: u16 = 60;

/// Maximum share of terminal width (in percent) the docked panel may occupy when dragged.
const MAX_DRAGGED_PANEL_PERCENT: u16 = 60;

/// Widest width the docked panel may be dragged to on a terminal `total` columns wide.
pub(crate) fn max_dragged_width(total: u16) -> u16 {
    let by_transcript = total.saturating_sub(MIN_DRAGGED_TRANSCRIPT_WIDTH);
    let by_ratio = (u32::from(total) * u32::from(MAX_DRAGGED_PANEL_PERCENT) / 100) as u16;
    by_transcript.min(by_ratio).max(PANEL_WIDTH)
}

/// Whether a terminal this wide docks the panel beside the transcript.
pub(crate) fn docks(width: u16) -> bool {
    width >= DETAIL_WIDTH + MIN_TRANSCRIPT_WIDTH
}

/// Which view the side panel shows.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum PanelMode {
    #[default]
    LiveWork,
    Files,
    Shortcuts,
}

impl PanelMode {
    /// Shortcuts is a transient reference opened through contextual help.
    pub(crate) const ALL: [Self; 2] = [Self::LiveWork, Self::Files];

    /// The view's tab label.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::LiveWork => "Session",
            Self::Files => "Files",
            Self::Shortcuts => "Shortcuts",
        }
    }

    fn cycle(self, forward: bool) -> Self {
        match self {
            Self::LiveWork => Self::Files,
            Self::Files => Self::LiveWork,
            Self::Shortcuts if forward => Self::LiveWork,
            Self::Shortcuts => Self::Files,
        }
    }
}

/// Duration of the docked side panel's right-edge slide transition.
pub(crate) const SLIDE_DURATION: Duration = Duration::from_millis(120);

/// Direction of an active docked side-panel slide transition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SlideDirection {
    Opening,
    Closing,
}

#[derive(Clone, Copy, Debug)]
struct SlideTransition {
    direction: SlideDirection,
    started: Instant,
    progress: f32,
    full_width: u16,
}

/// Where the panel is and whether the reducer knows it is on screen.
#[derive(Debug, Default)]
pub(crate) struct SidePanel {
    verbosity: Verbosity,
    /// Active view shown inside the panel.
    mode: PanelMode,
    /// Hidden with Ctrl+P on a terminal wide enough to dock it.
    hidden: bool,
    /// Opened with Ctrl+P on a terminal too narrow to dock it.
    overlay: bool,
    /// Temporarily expanded into a large centered overlay.
    expanded: bool,
    /// Whether closing the overlay hides the panel again, because the background
    /// strip opened a panel the user had hidden.
    rehide: bool,
    /// The width of the last frame, which decides whether the panel docks.
    width: u16,
    /// The visibility last reported to the reducer.
    reported_visible: bool,
    /// Whether `PanelMode::Files` was on screen when last reported to the reducer.
    reported_files_tab: bool,
    /// State and cached previews for `PanelMode::Files`.
    files_view: RefCell<files::FilesState>,
    shortcuts: RefCell<shortcuts::Shortcuts>,
    /// Whether the inline `Session` turn timeline waterfall is toggled in the docked panel.
    timeline_open: bool,
    /// State for the parallel turn & subagent swimlane waterfall.
    timeline_view: RefCell<timeline::TimelineState>,
    /// The width the user dragged the docked panel to, persisted in `~/.wisp/tui.json`.
    /// `None` follows the active tab. Clamped to the terminal at layout, so it returns
    /// when a terminal that shrank grows back.
    dragged_width: Option<u16>,
    width_to_persist: Option<Option<u16>>,
    resize: Option<Resize>,
    /// When the last click on the border that resized nothing was released.
    last_border_click: Option<Instant>,
    /// Active docked slide-out or slide-in transition.
    slide: Option<SlideTransition>,
    files: Option<FileSummary>,
    /// Spinner and run time shared with the transcript's status row.
    pub(crate) activity: Activity,
    /// The overlay's keyboard focus, when it has moved off the first row it can act
    /// on. Clamped to what the panel shows, since queues drain and files refresh.
    cursor: Option<Cursor>,
    /// Logical action rows from the last paint, including rows below the viewport.
    painted: RefCell<Painted>,
    scroll: Cell<usize>,
    /// Reveal a new approval once, without fighting subsequent user scrolling.
    shown_approval: RefCell<Option<String>>,
    /// The process shown under Running. The dock follows the first active process;
    /// the focused panel follows the selection.
    peek: Option<String>,
    /// Whether `x` asked to stop the peeked process and waits for `y`.
    confirm_stop: bool,
    output_view: peek::OutputView,
    /// Return keyboard focus to the composer after a click expanded the dock.
    output_from_dock: bool,
    /// Whether the next paint scrolls the peek that just opened into view.
    reveal_peek: Cell<bool>,
    /// Only explicit choices override the adaptive defaults.
    sections: std::collections::BTreeMap<String, bool>,
    changed_section: Option<(&'static str, bool)>,
    reveal_section: Cell<Option<Section>>,
    /// `/ps` temporarily opens Running even when the user normally keeps it folded.
    show_processes: bool,
    /// Whether focus moved to the background processes since the reducer was last
    /// asked to read them.
    processes_wanted: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Activity {
    pub spinner: &'static str,
    pub elapsed: Option<Duration>,
}

#[derive(Clone, Debug)]
struct ActionHit {
    line: usize,
    /// Parent paths continue the filename's click and keyboard target.
    height: usize,
    columns: Option<(u16, u16)>,
    section: Section,
    action: PanelAction,
}

#[derive(Debug, Default)]
struct Painted {
    output_button: Option<Rect>,
    surface: Rect,
    area: Rect,
    total: usize,
    actions: Vec<ActionHit>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Disclosure {
    /// The peek of a background process, by its id.
    Process(String),
    Section {
        section: Section,
        open: bool,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum PanelAction {
    ToggleExpand,
    OpenTimeline,
    Toggle(Disclosure),
    Open(Target),
}

/// A drag of the docked panel's border in progress.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Resize {
    /// Signed horizontal offset in columns from the panel's left edge (`panel.x`) where
    /// the press landed (`-1` when one column left of the seam, `0` on the edge, `+1`
    /// inside the margin), kept while dragging so the border does not jump.
    grab: i16,
    /// Whether the pointer has moved since the press: a press and release in place
    /// is a click, which can make a double-click.
    moved: bool,
}

/// A section of the panel that focus can land on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Section {
    /// The `[Expand]` / `[Restore]` row in Files and the timeline.
    Controls,
    Header,
    Current,
    Queue,
    Running,
    Context,
    Performance,
    Checks,
    ChangedFiles,
    Timeline,
    Plan,
    Mcp,
    Skills,
    Plugins,
}

impl Section {
    fn key(self) -> &'static str {
        match self {
            Self::Current => "current_turn",
            Self::Performance => "performance",
            Self::Running => "running",
            Self::Checks => "checks",
            Self::ChangedFiles => "changed_files",
            Self::Plan => "plan",
            Self::Queue => "queue",
            Self::Timeline => "recent_turns",
            Self::Context => "context",
            Self::Mcp => "mcp",
            Self::Skills => "skills",
            Self::Plugins => "plugins",
            Self::Header | Self::Controls => unreachable!("fixed rows cannot fold"),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Cursor {
    section: Section,
    row: usize,
}

/// What Enter on a focused row opens.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Target {
    /// `/diff`, at this file when one is named.
    Diff(Option<String>),
    Queue,
    Mcp,
    Skills,
    Plugins,
    Context,
    Tree,
    /// The transcript card of a background process, by its id.
    Process(String),
    /// The transcript card of a subagent, by its tool call id.
    Subagent(String),
    /// The transcript card of a tool call, by its call id.
    ToolCall(String),
    /// The exact retained attempt, independent of call-index eviction or reuse.
    Check(crate::transcript::TranscriptEntryId),
    /// A conversation turn in the transcript, by its prompt entry id.
    Turn(crate::transcript::TranscriptEntryId),
}

/// What a key in the overlay asks of the app.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum OverlayKey {
    Close,
    /// Close the overlay and open this view.
    Open(Target),
    /// Focus moved; repaint.
    Moved,
    /// Stop the background process with this id; the user confirmed it.
    Stop(String),
    /// Insert an `@path` file reference into the composer draft.
    InsertFileReference(String),
    /// Open a selected project file in the user's external editor.
    EditFile(String),
    /// Refresh project files and git status for the `Files` tab.
    RefreshFiles,
    /// Retry a failed Files sidebar directory listing.
    RetryProjectFileDirectory(String),
    Ignored,
}

impl SidePanel {
    pub(crate) fn with_preferences(
        width: Option<u16>,
        sections: std::collections::BTreeMap<String, bool>,
    ) -> Self {
        Self {
            dragged_width: width.filter(|&w| w >= PANEL_WIDTH),
            sections,
            ..Self::default()
        }
    }

    pub(crate) fn take_width_to_persist(&mut self) -> Option<Option<u16>> {
        self.width_to_persist.take()
    }

    pub(crate) fn take_section_change(&mut self) -> Option<(&'static str, bool)> {
        self.changed_section.take()
    }

    fn is_open(&self, section: Section, default: bool) -> bool {
        (section == Section::Running && self.show_processes)
            || self.sections.get(section.key()).copied().unwrap_or(default)
    }

    fn set_open(&mut self, section: Section, open: bool) {
        // In the dock the watched process is independent of other sections.
        // A focused peek, however, owns the keyboard cursor.
        if self.overlay || section == Section::Running {
            self.close_peek();
        }
        if section == Section::Running {
            self.show_processes = false;
        }
        self.sections.insert(section.key().into(), open);
        self.changed_section = Some((section.key(), open));
        self.cursor = Some(Cursor { section, row: 0 });
        self.reveal_section.set(Some(section));
    }

    pub(crate) fn docked(&self) -> bool {
        !self.hidden && docks(self.width)
    }

    pub(crate) fn overlay_open(&self) -> bool {
        self.overlay
    }

    pub(crate) fn expanded(&self) -> bool {
        self.expanded || self.output_view.expanded()
    }

    pub(crate) fn timeline_active(&self) -> bool {
        self.mode == PanelMode::LiveWork && (self.expanded || self.timeline_open)
    }

    pub(crate) fn toggle_expanded(&mut self) {
        self.slide = None;
        self.expanded = !self.expanded;
        self.scroll.set(0);
        self.close_peek();
        self.show_processes = false;
        if self.expanded {
            self.hidden = false;
            self.overlay = true;
            self.rehide = false;
        } else if docks(self.width) {
            self.overlay = false;
        }
    }

    pub(crate) fn mode(&self) -> PanelMode {
        self.mode
    }

    /// Show the panel at `mode`: un-hide a docked panel, or open the overlay on a
    /// terminal too narrow to dock it. An expanded panel stays expanded.
    pub(crate) fn show(&mut self, mode: PanelMode) {
        if mode == PanelMode::Shortcuts {
            self.expanded = false;
        }
        self.mode = mode;
        self.timeline_open = false;
        self.close_peek();
        self.show_processes = false;
        self.cursor = None;
        self.scroll.set(0);
        if docks(self.width) {
            self.hidden = false;
            if !self.expanded {
                self.overlay = false;
            }
        } else {
            self.overlay = true;
            self.rehide = false;
        }
    }

    /// Take the panel off screen: hide a docked panel, or close the overlay, which hides
    /// the panel again when the background strip opened it over a hidden one.
    pub(crate) fn close(&mut self) {
        self.close_overlay();
        if self.mode == PanelMode::Shortcuts {
            self.mode = PanelMode::LiveWork;
        }
        if docks(self.width) {
            self.hidden = true;
        }
    }

    /// The view whose bottom tab is marked active: the current one while the panel is
    /// on screen, and none while it is closed.
    pub(crate) fn active_tab(&self) -> Option<PanelMode> {
        self.visible().then_some(self.mode)
    }

    /// A click on the bottom tab for `mode`: the active tab closes the panel, and
    /// any other opens the panel at its view.
    pub(crate) fn click_tab(&mut self, mode: PanelMode) {
        if self.active_tab() == Some(mode) {
            self.close();
        } else {
            self.show(mode);
        }
    }

    pub(crate) fn painted_left_edge(&self) -> Option<u16> {
        let surface = self.painted.borrow().surface;
        (!surface.is_empty()).then_some(surface.x)
    }

    /// The footer can omit a duplicate reading only if its heading is on screen.
    pub(crate) fn section_visible(&self, wanted: Section) -> bool {
        let painted = self.painted.borrow();
        let first = self.scroll.get();
        let visible = first..first + usize::from(painted.area.height);
        self.mode == PanelMode::LiveWork
            && !self.output_view.expanded()
            && !self.timeline_active()
            && painted.actions.iter().any(|hit| {
                matches!(
                    hit.action,
                    PanelAction::Toggle(Disclosure::Section {
                        section,
                        ..
                    }) if section == wanted
                ) && visible.contains(&hit.line)
            })
    }

    pub(crate) fn visible(&self) -> bool {
        self.docked() || self.overlay_open()
    }

    /// Ctrl+P: hide or show the docked panel, or open or close the overlay. An
    /// overlay opens with focus on the first row it can act on.
    pub(crate) fn toggle(&mut self) {
        self.expanded = false;
        self.timeline_open = false;
        self.show_processes = false;
        if docks(self.width) {
            self.close_peek();
            self.rehide = false;
            self.hidden = !self.hidden;
            self.overlay = false;
        } else {
            if self.overlay {
                self.close_overlay();
            } else {
                self.overlay = true;
            }
            self.cursor = None;
            *self.painted.borrow_mut() = Painted::default();
        }
    }

    pub(crate) fn focus(&mut self) {
        self.slide = None;
        self.hidden = false;
        self.overlay = true;
        self.rehide = false;
        self.cursor = None;
        self.scroll.set(0);
    }

    /// Focuses the panel on its first background process, as the strip under the
    /// composer does. While nothing is listed there, focus falls back to the first
    /// row the panel can act on. A panel the user hid hides again when focus leaves.
    pub(crate) fn focus_background(&mut self) {
        let hidden = self.hidden;
        self.slide = None;
        self.close_peek();
        self.focus();
        self.mode = PanelMode::LiveWork;
        self.expanded = false;
        self.timeline_open = false;
        self.show_processes = true;
        self.reveal_section.set(Some(Section::Running));
        self.rehide = hidden;
        self.cursor = Some(Cursor {
            section: Section::Running,
            row: 1,
        });
        self.processes_wanted = true;
    }

    /// Whether focus moved to the background processes since this was last asked,
    /// so their list, ended ones included, should be read again.
    pub(crate) fn take_processes_wanted(&mut self) -> bool {
        std::mem::take(&mut self.processes_wanted)
    }

    pub(crate) fn set_verbosity(&mut self, verbosity: Verbosity) {
        self.verbosity = verbosity;
        if self.quiet_dock() {
            self.close_peek();
        }
    }

    fn quiet_dock(&self) -> bool {
        self.verbosity == Verbosity::Low && !self.overlay
    }

    /// The peek to give the reducer, which reads its output, when the two differ. A
    /// peek whose process the panel no longer lists closes first. The reducer's own
    /// peek is the comparison, since a transcript rebuild closes it there alone.
    pub(crate) fn peek_change(&mut self, state: &UiState) -> Option<Option<String>> {
        if let Some(process_id) = &self.peek {
            let processes = &state.background_processes;
            let listed = processes
                .running()
                .iter()
                .any(|process| process.process_id == *process_id)
                || processes
                    .finished()
                    .iter()
                    .any(|process| process.process_id == *process_id);
            let closing_slide = self
                .slide
                .is_some_and(|slide| slide.direction == SlideDirection::Closing);
            if !listed
                || self.quiet_dock()
                || (!self.visible() && !closing_slide)
                || self.mode != PanelMode::LiveWork
                || self.timeline_active()
            {
                self.close_peek();
            }
        }
        // Low only fetches output on demand. More detailed modes follow the first command.
        if !self.quiet_dock()
            && self.docked()
            && !self.overlay
            && self.mode == PanelMode::LiveWork
            && !self.timeline_active()
            && self.is_open(Section::Running, true)
            && let Some(first) = state.background_processes.running().first()
            && self.peek.as_ref() != Some(&first.process_id)
        {
            self.peek = Some(first.process_id.clone());
        }
        let reading = state
            .background_processes
            .peek()
            .map(|peek| peek.process_id.as_str());
        (self.peek.as_deref() != reading).then(|| self.peek.clone())
    }

    fn close_peek(&mut self) {
        self.restore_output();
        self.output_view = peek::OutputView::default();
        self.peek = None;
        self.confirm_stop = false;
    }

    /// The keys of an open peek: Enter opens the process's card, `x` asks to stop it
    /// and `y` confirms, and Esc closes the peek. Any other key cancels a pending
    /// stop. `None` leaves the key to the panel.
    fn peek_key(
        &mut self,
        key: KeyCode,
        focused: Option<&PanelAction>,
        state: &UiState,
    ) -> Option<OverlayKey> {
        let running = |process_id: &str| {
            state
                .background_processes
                .running()
                .iter()
                .any(|process| process.process_id == process_id)
        };
        // The confirmation names the peeked process, so `y` stops that one.
        if std::mem::take(&mut self.confirm_stop) {
            return Some(match (key, self.peek.clone()) {
                (KeyCode::Char('y'), Some(process_id)) if running(&process_id) => {
                    OverlayKey::Stop(process_id)
                }
                _ => OverlayKey::Moved,
            });
        }
        let Some(PanelAction::Toggle(Disclosure::Process(process_id))) = focused else {
            return None;
        };
        let running = running(process_id);
        let open = self.peek.as_ref() == Some(process_id);
        match key {
            KeyCode::Char('x') if running => {
                self.reveal_peek.set(!open);
                self.peek = Some(process_id.clone());
                self.confirm_stop = true;
                Some(OverlayKey::Moved)
            }
            KeyCode::Char('f') if open => {
                self.output_view.expand();
                Some(OverlayKey::Moved)
            }
            KeyCode::Enter if open => Some(OverlayKey::Open(Target::Process(process_id.clone()))),
            KeyCode::Esc if open => {
                self.close_peek();
                Some(OverlayKey::Moved)
            }
            _ => None,
        }
    }

    fn handle_files_key(&mut self, key: KeyCode, state: &UiState) -> OverlayKey {
        let (outcome, toggle_expand) =
            self.files_view
                .borrow_mut()
                .handle_key(key, self.expanded, state);
        if toggle_expand {
            self.toggle_expanded();
        }
        outcome
    }

    pub(crate) fn paste_shortcut_filter(&mut self, text: &str) {
        if self.mode == PanelMode::Shortcuts {
            self.shortcuts.get_mut().paste(text);
        }
    }

    pub(crate) fn key_activates(&self, key: KeyEvent) -> bool {
        if self.mode == PanelMode::Files {
            return !self.files_view.borrow().filter_active()
                && matches!(key.code, KeyCode::Enter | KeyCode::Char('e'));
        }
        key.code == KeyCode::Enter
            && !(self.mode == PanelMode::Shortcuts && self.shortcuts.borrow().filtering())
    }

    pub(crate) fn key_event(&mut self, key: KeyEvent, state: &UiState) -> OverlayKey {
        if self.mode == PanelMode::Shortcuts {
            let panel_key = matches!(key.code, KeyCode::Char('[' | ']' | 'f'))
                && matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT)
                && !self.shortcuts.get_mut().filtering();
            if !panel_key {
                return self.shortcuts.get_mut().key(key);
            }
        }
        if matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT) {
            self.key(key.code, state)
        } else {
            OverlayKey::Ignored
        }
    }

    /// Keyboard navigation follows the same rows and disclosure controls as clicks.
    pub(crate) fn key(&mut self, key: KeyCode, state: &UiState) -> OverlayKey {
        if self.output_view.expanded() {
            if matches!(key, KeyCode::Esc | KeyCode::Char('f')) {
                self.restore_output();
                return OverlayKey::Moved;
            }
            return self.output_view.key(key);
        }
        if self.mode == PanelMode::Files && self.files_view.borrow().filter_active() {
            return self.handle_files_key(key, state);
        }
        let focused = self
            .focused(state)
            .and_then(|cursor| self.targets(cursor.section, state).get(cursor.row).cloned());
        if let Some(handled) = self.peek_key(key, focused.as_ref(), state) {
            return handled;
        }
        if key == KeyCode::Esc {
            if self.mode == PanelMode::Files && self.files_view.borrow().has_filter() {
                return self.handle_files_key(key, state);
            }
            return OverlayKey::Close;
        }
        if key == KeyCode::Char('f') {
            self.toggle_expanded();
            return OverlayKey::Moved;
        }
        if matches!(key, KeyCode::Char('[') | KeyCode::Char(']')) {
            self.timeline_open = false;
            self.mode = self.mode.cycle(key == KeyCode::Char(']'));
            self.cursor = None;
            self.scroll.set(0);
            self.close_peek();
            self.show_processes = false;
            return OverlayKey::Moved;
        }
        if self.mode == PanelMode::LiveWork && key == KeyCode::Char('t') {
            self.scroll.set(0);
            self.close_peek();
            self.show_processes = false;
            if self.expanded {
                self.expanded = false;
                self.timeline_open = false;
                if docks(self.width) {
                    self.overlay = false;
                }
            } else {
                self.timeline_open = !self.timeline_open;
            }
            return OverlayKey::Moved;
        }
        if self.timeline_active() {
            return self.timeline_view.borrow_mut().handle_key(key, state);
        }
        if self.mode == PanelMode::Files {
            return self.handle_files_key(key, state);
        }
        if matches!(key, KeyCode::PageUp | KeyCode::PageDown) {
            let height = self.painted.borrow().area.height.max(1) as i32;
            self.scroll_by(if key == KeyCode::PageUp {
                -height
            } else {
                height
            });
            return OverlayKey::Moved;
        }
        let sections = self.sections(state);
        let Some(cursor) = self.focused(state) else {
            return OverlayKey::Ignored;
        };
        let targets = self.targets(cursor.section, state);
        let position = sections
            .iter()
            .position(|section| *section == cursor.section)
            .unwrap();
        let moved = match key {
            KeyCode::Tab => Cursor {
                section: sections[(position + 1) % sections.len()],
                row: 0,
            },
            KeyCode::BackTab => Cursor {
                section: sections[(position + sections.len() - 1) % sections.len()],
                row: 0,
            },
            KeyCode::Left | KeyCode::Right => {
                if let PanelAction::Toggle(Disclosure::Section { section, open }) = targets[0] {
                    let expand = key == KeyCode::Right;
                    // Context has a compact preview until the first explicit fold.
                    let preview =
                        section == Section::Context && !self.sections.contains_key(section.key());
                    if expand != open || preview {
                        self.set_open(section, expand);
                    }
                    return OverlayKey::Moved;
                }
                return OverlayKey::Ignored;
            }
            KeyCode::Up if cursor.row == 0 && position > 0 => {
                let section = sections[position - 1];
                Cursor {
                    section,
                    row: self.targets(section, state).len() - 1,
                }
            }
            KeyCode::Down if cursor.row + 1 == targets.len() && position + 1 < sections.len() => {
                Cursor {
                    section: sections[position + 1],
                    row: 0,
                }
            }
            KeyCode::Up => Cursor {
                row: cursor.row.saturating_sub(1),
                ..cursor
            },
            KeyCode::Down => Cursor {
                row: (cursor.row + 1).min(targets.len() - 1),
                ..cursor
            },
            KeyCode::Home => Cursor { row: 0, ..cursor },
            KeyCode::End => Cursor {
                row: targets.len() - 1,
                ..cursor
            },
            KeyCode::Enter | KeyCode::Char(' ') => {
                return self.activate(targets[cursor.row].clone());
            }
            _ => return OverlayKey::Ignored,
        };
        self.cursor = Some(moved);
        // The peek belongs to the row it opened under.
        if self.peek.is_some() {
            let target = self.targets(moved.section, state).get(moved.row).cloned();
            if target != focused {
                self.close_peek();
            }
        }
        if let Some(hit) = self
            .painted
            .borrow()
            .actions
            .iter()
            .filter(|hit| hit.section == moved.section)
            .nth(moved.row)
        {
            let height = usize::from(self.painted.borrow().area.height);
            let end = hit.line + hit.height.min(height);
            if hit.line < self.scroll.get() {
                self.scroll.set(hit.line);
            } else if end > self.scroll.get() + height {
                self.scroll.set(end - height);
            }
        }
        OverlayKey::Moved
    }

    fn sections(&self, _state: &UiState) -> Vec<Section> {
        let mut sections = Vec::new();
        for hit in &self.painted.borrow().actions {
            if hit.section == Section::Controls {
                continue;
            }
            if !sections.contains(&hit.section) {
                sections.push(hit.section);
            }
        }
        sections
    }

    fn targets(&self, section: Section, _state: &UiState) -> Vec<PanelAction> {
        self.painted
            .borrow()
            .actions
            .iter()
            .filter(|hit| hit.section == section && section != Section::Controls)
            .map(|hit| hit.action.clone())
            .collect()
    }

    fn focused(&self, state: &UiState) -> Option<Cursor> {
        // Focus stays on the peeked process while rows move, as when one ends and
        // leaves the running list.
        if let Some(process_id) = &self.peek {
            let peeked = PanelAction::Toggle(Disclosure::Process(process_id.clone()));
            if let Some(row) = self
                .targets(Section::Running, state)
                .iter()
                .position(|target| *target == peeked)
            {
                return Some(Cursor {
                    section: Section::Running,
                    row,
                });
            }
        }
        let sections = self.sections(state);
        let section = self
            .cursor
            .map(|cursor| cursor.section)
            .filter(|section| sections.contains(section))
            .or_else(|| sections.first().copied())?;
        let rows = self.targets(section, state).len();
        let row = self
            .cursor
            .filter(|cursor| cursor.section == section)
            .map_or(0, |cursor| cursor.row.min(rows - 1));
        Some(Cursor { section, row })
    }

    pub(crate) fn activate(&mut self, action: PanelAction) -> OverlayKey {
        match action {
            PanelAction::ToggleExpand => {
                self.toggle_expanded();
                OverlayKey::Moved
            }
            PanelAction::OpenTimeline => {
                self.timeline_open = true;
                self.overlay = true;
                self.scroll.set(0);
                self.close_peek();
                self.show_processes = false;
                OverlayKey::Moved
            }
            PanelAction::Open(target) => OverlayKey::Open(target),
            PanelAction::Toggle(Disclosure::Section { section, open }) => {
                self.set_open(section, !open);
                OverlayKey::Moved
            }
            PanelAction::Toggle(Disclosure::Process(process_id)) => {
                if self.overlay && self.peek.as_ref() == Some(&process_id) {
                    self.close_peek();
                } else {
                    self.peek = Some(process_id);
                    self.confirm_stop = false;
                    self.reveal_peek.set(true);
                    // The peek's keys need focus, which a click on the docked
                    // panel does not otherwise give it.
                    self.overlay = true;
                }
                // The row stays selected; the next paint rebuilds its hit regions.
                OverlayKey::Moved
            }
        }
    }

    pub(crate) fn contains(&self, column: u16, row: u16) -> bool {
        let area = self.painted.borrow().surface;
        self.visible()
            && column >= area.x
            && column < area.right()
            && row >= area.y
            && row < area.bottom()
    }

    fn restore_output(&mut self) {
        self.output_view.restore();
        if std::mem::take(&mut self.output_from_dock) {
            self.overlay = false;
        }
    }

    pub(crate) fn click(&mut self, column: u16, row: u16) -> OverlayKey {
        if !self.contains(column, row) {
            return OverlayKey::Ignored;
        }
        if self.mode == PanelMode::Shortcuts {
            let result = self.shortcuts.get_mut().click(column, row);
            match result {
                OverlayKey::Close => self.close(),
                OverlayKey::Moved => self.overlay = true,
                _ => {}
            }
            return result;
        }
        if self
            .painted
            .borrow()
            .output_button
            .is_some_and(|rect| rect.contains((column, row).into()))
        {
            if self.output_view.expanded() {
                self.restore_output();
            } else {
                self.output_from_dock = !self.overlay;
                self.overlay = true;
                self.output_view.expand();
            }
            return OverlayKey::Moved;
        }
        let hit = {
            let painted = self.painted.borrow();
            if row >= painted.area.y
                && row < painted.area.bottom()
                && column >= painted.area.x
                && column < painted.area.right()
            {
                let line = usize::from(row - painted.area.y) + self.scroll.get();
                let rel_col = column - painted.area.x;
                painted
                    .actions
                    .iter()
                    .enumerate()
                    .find(|(_, hit)| {
                        (hit.line..hit.line + hit.height).contains(&line)
                            && hit
                                .columns
                                .is_none_or(|(start, end)| rel_col >= start && rel_col < end)
                    })
                    .map(|(index, hit)| (index, hit.clone()))
            } else {
                None
            }
        };
        let Some((hit_index, hit)) = hit else {
            if self.timeline_active() {
                let outcome = self.timeline_view.borrow_mut().click(column, row);
                if outcome == OverlayKey::Moved {
                    self.overlay = true;
                }
                return outcome;
            }
            if self.mode == PanelMode::Files {
                let (outcome, toggle_expand) =
                    self.files_view
                        .borrow_mut()
                        .click(column, row, self.expanded);
                if self.files_view.borrow().filter_active()
                    || toggle_expand
                    || matches!(
                        outcome,
                        OverlayKey::Moved | OverlayKey::RetryProjectFileDirectory(_)
                    )
                {
                    // Focus the docked panel so the filter caret, row highlight,
                    // and Files shortcuts take effect immediately after clicking.
                    self.overlay = true;
                }
                if toggle_expand {
                    self.toggle_expanded();
                }
                return outcome;
            }
            return OverlayKey::Ignored;
        };
        let row = self
            .painted
            .borrow()
            .actions
            .iter()
            .take(hit_index)
            .filter(|other| other.section == hit.section)
            .count();
        self.cursor = Some(Cursor {
            section: hit.section,
            row,
        });
        self.activate(hit.action)
    }

    pub(crate) fn scroll_at(&self, column: u16, row: u16, lines: i32) {
        if self.mode == PanelMode::Shortcuts {
            self.shortcuts.borrow_mut().scroll(lines);
            return;
        }
        if self.output_view.expanded() {
            self.output_view.scroll(lines);
            return;
        }
        if self.timeline_active() {
            self.timeline_view.borrow().scroll_by(lines);
            return;
        }
        if self.mode == PanelMode::Files {
            let files_view = self.files_view.borrow();
            if !files_view.preview_contains(column, row) || !files_view.scroll_preview_by(lines) {
                files_view.scroll_list_by(lines);
            }
            return;
        }
        self.scroll_by(lines);
    }

    pub(crate) fn scroll_by(&self, lines: i32) {
        let painted = self.painted.borrow();
        let max = painted
            .total
            .saturating_sub(usize::from(painted.area.height));
        self.scroll.set(
            self.scroll
                .get()
                .saturating_add_signed(lines as isize)
                .min(max),
        );
    }

    pub(crate) fn clear_paint(&self) {
        *self.painted.borrow_mut() = Painted::default();
    }

    /// Whether Ctrl+P would open or close the overlay rather than the docked panel.
    pub(crate) fn toggles_overlay(&self) -> bool {
        !docks(self.width)
    }

    pub(crate) fn close_overlay(&mut self) {
        self.overlay = false;
        self.show_processes = false;
        self.expanded = false;
        self.timeline_open = false;
        self.close_peek();
        if std::mem::take(&mut self.rehide) {
            self.hidden = true;
        }
    }

    /// Follow the terminal's width. An overlay open when the terminal grows wide
    /// enough becomes the docked panel, unless the user explicitly expanded it.
    pub(crate) fn observe_width(&mut self, width: u16) {
        if self.width != width {
            self.slide = None;
        }
        if self.overlay
            && self.peek.is_none()
            && self.mode != PanelMode::Shortcuts
            && !self.expanded
            && !docks(self.width)
            && docks(width)
        {
            self.overlay = false;
            self.show_processes = false;
            // A panel the background strip opened over a hidden one stays hidden.
            self.hidden = std::mem::take(&mut self.rehide);
        }
        self.width = width;
    }

    /// Starts a right-edge slide transition for the docked panel.
    pub(crate) fn start_slide(&mut self, direction: SlideDirection, full_width: u16, now: Instant) {
        if full_width == 0 {
            self.slide = None;
            return;
        }
        let progress = match direction {
            SlideDirection::Closing => 0.12,
            SlideDirection::Opening => 0.18,
        };
        self.slide = Some(SlideTransition {
            direction,
            started: now,
            progress,
            full_width,
        });
    }

    /// Cancels any in-flight slide transition so the panel snaps to its target state.
    pub(crate) fn cancel_slide(&mut self) {
        self.slide = None;
    }

    /// Whether a docked slide transition is currently running.
    pub(crate) fn slide_active(&self) -> bool {
        self.slide.is_some()
    }

    /// Advances an active slide transition to `now`. Returns `true` while the frame
    /// should repaint (including the final completion frame).
    pub(crate) fn advance_slide(&mut self, now: Instant) -> bool {
        let Some(mut slide) = self.slide else {
            return false;
        };
        let elapsed = now.saturating_duration_since(slide.started);
        let t = (elapsed.as_secs_f32() / SLIDE_DURATION.as_secs_f32()).clamp(0.0, 1.0);
        slide.progress = slide.progress.max(t);
        if t >= 1.0 {
            self.slide = None;
        } else {
            self.slide = Some(slide);
        }
        true
    }

    /// The `(direction, full_width, visible_width)` of an active docked slide, or `None`
    /// when no slide is visible on `body_width`.
    pub(crate) fn slide_geometry(&self, body_width: u16) -> Option<(SlideDirection, u16, u16)> {
        let slide = self.slide?;
        let full_width = slide.full_width.min(body_width);
        if full_width == 0 {
            return None;
        }
        let ease = 1.0 - (1.0 - slide.progress).powi(3);
        let visible_width = match slide.direction {
            SlideDirection::Closing => ((1.0 - ease) * f32::from(full_width)).round() as u16,
            SlideDirection::Opening => (ease * f32::from(full_width)).round().max(1.0) as u16,
        };
        match slide.direction {
            SlideDirection::Closing if visible_width == 0 => None,
            SlideDirection::Opening if visible_width >= full_width => None,
            _ => Some((slide.direction, full_width, visible_width)),
        }
    }

    /// The docked panel's width at the last observed terminal width.
    pub(crate) fn current_docked_width(&self) -> u16 {
        self.docked_width(self.width)
    }

    /// The docked panel's width on a terminal `total` columns wide, its border included:
    /// the dragged width, kept to between [`PANEL_WIDTH`] and [`max_dragged_width`],
    /// or the automatic width of the current view when nothing was dragged.
    pub(crate) fn docked_width(&self, total: u16) -> u16 {
        self.dragged_width.map_or_else(
            || {
                if self.mode == PanelMode::LiveWork && !self.timeline_active() {
                    PANEL_WIDTH
                } else {
                    detail_width(total)
                }
            },
            |width| width.min(max_dragged_width(total)).max(PANEL_WIDTH),
        )
    }

    /// Split a frame into the conversation and the docked panel at its right.
    pub(crate) fn split(&self, area: Rect) -> (Rect, Rect) {
        let width = self.docked_width(area.width).min(area.width);
        (
            Rect {
                width: area.width - width,
                ..area
            },
            Rect {
                x: area.right() - width,
                width,
                ..area
            },
        )
    }

    /// Whether a drag of the border is in progress, which highlights it.
    pub(crate) fn resizing(&self) -> bool {
        self.resize.is_some()
    }

    /// A left press on the docked panel's border at `now`, `grab` columns relative to
    /// the panel's left edge (`panel.x`): start a resize, or, as the second click of a
    /// double-click, restore automatic sizing instead.
    pub(crate) fn press_border(&mut self, now: Instant, grab: i16) {
        self.slide = None;
        let double_click = self
            .last_border_click
            .take()
            .is_some_and(|click| now.saturating_duration_since(click) <= DOUBLE_CLICK);
        if double_click {
            if self.dragged_width.take().is_some() {
                self.width_to_persist = Some(None);
            }
            self.resize = None;
        } else {
            self.resize = Some(Resize { grab, moved: false });
        }
    }

    /// A press anywhere ends a resize whose release was lost, so the next drag selects
    /// text instead of moving the border. Says whether one ended, which repaints the
    /// border.
    pub(crate) fn cancel_resize(&mut self) -> bool {
        let Some(resize) = self.resize.take() else {
            return false;
        };
        if resize.moved {
            self.width_to_persist = Some(self.dragged_width);
        }
        true
    }

    /// A press off the border: the next border click starts a new double-click.
    pub(crate) fn forget_border_click(&mut self) {
        self.last_border_click = None;
    }

    /// Follow a drag or release while a resize is in progress, and say whether it was
    /// one. Both move the border with the pointer at `column`, keeping where it was
    /// grabbed: a fast drag or sparse motion reports can leave the release as the only
    /// event at the final column. A release ends the resize, at `now`, and counts as a
    /// click only when the border never moved.
    pub(crate) fn continue_resize(
        &mut self,
        kind: MouseEventKind,
        column: u16,
        now: Instant,
    ) -> bool {
        let Some(resize) = self.resize else {
            return false;
        };
        // The terminal shrank below docking mid-drag: drags do nothing, and the
        // release still ends the resize.
        let docked = self.docked();
        let total = self.width;
        let border_x = i32::from(total.saturating_sub(self.docked_width(total)));
        let held_at = border_x + i32::from(resize.grab);
        let moved = resize.moved || (docked && i32::from(column) != held_at);
        if moved && docked {
            let new_border_x =
                (i32::from(column) - i32::from(resize.grab)).clamp(0, i32::from(total)) as u16;
            let width = total.saturating_sub(new_border_x);
            self.dragged_width = Some(width.min(max_dragged_width(total)).max(PANEL_WIDTH));
        }
        if matches!(kind, MouseEventKind::Up(_)) {
            if moved {
                self.width_to_persist = Some(self.dragged_width);
            }
            self.last_border_click = (!moved).then_some(now);
            self.resize = None;
        } else {
            self.resize = Some(Resize { moved, ..resize });
        }
        true
    }

    /// The visibility to report to the reducer, once, after it changes.
    pub(crate) fn take_visibility_change(&mut self) -> Option<bool> {
        let visible = self.visible();
        (visible != self.reported_visible).then(|| {
            self.reported_visible = visible;
            visible
        })
    }

    /// Whether the `Files` tab needs project discovery snapshots loaded, once after it changes.
    pub(crate) fn take_files_tab_change(&mut self) -> Option<bool> {
        let wanted = self.visible() && self.mode == PanelMode::Files;
        (wanted != self.reported_files_tab).then(|| {
            self.reported_files_tab = wanted;
            wanted
        })
    }

    pub(crate) fn sync_files_context(&self, state: &UiState) {
        self.files_view.borrow_mut().sync_context(state);
    }

    pub(crate) fn files_search_open(&self) -> bool {
        let view = self.files_view.borrow();
        self.visible()
            && self.mode == PanelMode::Files
            && (view.filter_active() || view.has_filter())
    }

    pub(crate) fn files_requested_directories(&self, state: &UiState) -> Vec<String> {
        if self.visible() && self.mode == PanelMode::Files {
            self.files_view.borrow().requested_directories(state)
        } else {
            Vec::new()
        }
    }

    pub(crate) fn file_edit_target(
        path: &str,
        state: &UiState,
    ) -> Result<crate::external_editor::FileTarget, &'static str> {
        files::edit_target(path, state)
    }

    pub(crate) fn invalidate_file_preview(&self) {
        self.files_view.borrow().invalidate_preview();
    }

    pub(crate) fn reset_files_view(&mut self) {
        self.files_view.borrow_mut().reset_for_workspace();
    }

    pub(crate) fn reset_timeline_view(&mut self) {
        self.timeline_view.borrow_mut().reset_for_session();
        self.timeline_open = false;
    }

    /// Count lines once per snapshot. A retired snapshot must not expose stale paths.
    pub(crate) fn sync_files(&mut self, files: &GitDiff) {
        let Some(snapshot) = &files.snapshot else {
            self.files = None;
            return;
        };
        if self
            .files
            .as_ref()
            .is_none_or(|summary| !Arc::ptr_eq(&summary.snapshot, snapshot))
        {
            self.files = Some(FileSummary::new(snapshot.clone()));
        }
    }
}

/// The panel's area on a terminal too narrow to dock it: the right-hand side of the
/// conversation, above the composer, so the prompt stays in view.
pub(crate) fn overlay_area(above_composer: Rect) -> Rect {
    let width = DETAIL_WIDTH.min(above_composer.width);
    Rect {
        x: above_composer.right() - width,
        width,
        ..above_composer
    }
}

/// The panel's area when expanded (`f` / `[Expand]`): a large centered overlay that
/// gives the panel generous room on any terminal size.
pub(crate) fn expanded_area(frame: Rect) -> Rect {
    let margin_x = if frame.width >= 20 { 2 } else { 0 };
    let margin_y = if frame.height >= 12 { 1 } else { 0 };
    let max_w = frame.width.saturating_sub(margin_x * 2);
    let max_h = frame.height.saturating_sub(margin_y * 2);
    let width = ((u32::from(frame.width) * 90) / 100) as u16;
    let height = ((u32::from(frame.height) * 88) / 100) as u16;
    let width = width.clamp(DETAIL_WIDTH.min(max_w), max_w);
    let height = height.clamp(10.min(max_h), max_h);
    Rect {
        x: frame.x + (frame.width.saturating_sub(width)) / 2,
        y: frame.y + (frame.height.saturating_sub(height)) / 2,
        width,
        height,
    }
}

/// The docked panel's width on a terminal `total` columns wide when its border was
/// not dragged, its border included. The panel and the transcript share the columns
/// beyond the docking threshold evenly, up to [`MAX_PANEL_WIDTH`].
fn detail_width(total: u16) -> u16 {
    let spare = total.saturating_sub(DETAIL_WIDTH + MIN_TRANSCRIPT_WIDTH);
    (DETAIL_WIDTH + spare / 2).min(MAX_PANEL_WIDTH)
}

/// The cells straddling a docked panel's left edge (`panel.x - 1..=panel.x + 1`)
/// where hovering shows the resize handle and a left press starts a resize.
pub(crate) fn border_hit_area(panel: Rect) -> Rect {
    let x = panel.x.saturating_sub(1);
    let right = panel
        .x
        .saturating_add(BORDER_HIT_WIDTH.saturating_sub(1))
        .min(panel.right());
    Rect {
        x,
        width: right.saturating_sub(x),
        ..panel
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ChangedFileEntry {
    pub(super) path: String,
    pub(super) status: char,
    pub(super) added: u64,
    pub(super) deleted: u64,
}

#[derive(Debug)]
struct FileSummary {
    snapshot: Arc<GitDiffSnapshot>,
    entries: Vec<ChangedFileEntry>,
    counts_complete: bool,
    total_added: u64,
    total_deleted: u64,
}

impl FileSummary {
    fn new(snapshot: Arc<GitDiffSnapshot>) -> Self {
        let mut entries = Vec::with_capacity(snapshot.files.len());
        let mut counts_complete = true;
        let mut total_added = 0u64;
        let mut total_deleted = 0u64;
        for file in &snapshot.files {
            let badge = files::compute_git_badge(file);
            let (added, deleted) = if crate::git_diff_view::counted(file) {
                (badge.added, badge.deleted)
            } else {
                counts_complete = false;
                (0, 0)
            };
            total_added = total_added.saturating_add(added);
            total_deleted = total_deleted.saturating_add(deleted);
            entries.push(ChangedFileEntry {
                path: file.path.clone(),
                status: badge.status,
                added,
                deleted,
            });
        }
        Self {
            snapshot,
            entries,
            counts_complete,
            total_added,
            total_deleted,
        }
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn render(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &UiState,
    panel: &SidePanel,
    bindings: &Bindings,
    palette: Palette,
) {
    render_panel(frame, area, state, panel, bindings, palette, false, false);
}

/// Draw the panel into `area`. A docked panel uses the raised surface tier with no
/// divider line (showing a subtle left edge on hover and a primary edge while dragged);
/// an overlay is boxed so it reads as lying over the transcript.
///
/// A pending decision precedes the current turn and processes. Unfinished plans
/// and changes come before history and diagnostics.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &UiState,
    panel: &SidePanel,
    bindings: &Bindings,
    palette: Palette,
    ignore_overlay_rect: bool,
    border_hovered: bool,
) {
    render_panel_with_surface(
        frame,
        area,
        state,
        panel,
        bindings,
        palette,
        ignore_overlay_rect,
        border_hovered,
        false,
    );
}

/// Paints the docked panel sliding over the right edge of `body` without reflowing
/// the settled conversation column underneath.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_sliding_panel(
    frame: &mut Frame<'_>,
    body: Rect,
    full_width: u16,
    visible_width: u16,
    direction: SlideDirection,
    state: &UiState,
    panel: &SidePanel,
    bindings: &Bindings,
    palette: Palette,
) {
    let full_width = full_width.min(body.width);
    let visible_width = visible_width.min(full_width);
    if visible_width == 0 || full_width == 0 || body.height == 0 {
        return;
    }
    let full_rect = Rect {
        x: body.right().saturating_sub(full_width),
        y: body.y,
        width: full_width,
        height: body.height,
    };
    let visible_x = body.right().saturating_sub(visible_width);
    let uncovered_width = full_width.saturating_sub(visible_width);
    let uncovered_rect = Rect {
        x: full_rect.x,
        y: full_rect.y,
        width: uncovered_width,
        height: full_rect.height,
    };

    let mut saved =
        Vec::with_capacity(usize::from(uncovered_width) * usize::from(full_rect.height));
    {
        let buf = frame.buffer_mut();
        for y in uncovered_rect.y..uncovered_rect.bottom() {
            for x in uncovered_rect.x..uncovered_rect.right() {
                saved.push(buf[(x, y)].clone());
            }
        }
    }

    frame.render_widget(Clear, full_rect);
    render_panel_with_surface(
        frame, full_rect, state, panel, bindings, palette, true, false, true,
    );

    let buf = frame.buffer_mut();
    for y in full_rect.y..full_rect.bottom() {
        for col in (0..visible_width).rev() {
            let src_x = full_rect.x + col;
            let dst_x = visible_x + col;
            if dst_x != src_x {
                buf[(dst_x, y)] = buf[(src_x, y)].clone();
            }
        }
        let last_x = body.right() - 1;
        if buf[(last_x, y)].symbol().width() > 1 {
            buf[(last_x, y)].set_symbol(" ");
        }
    }

    let mut edge_style = palette.border();
    if palette.shows_bands() {
        edge_style = edge_style.bg(palette.surface);
    }
    for y in full_rect.y..full_rect.bottom() {
        let cell = &mut buf[(visible_x, y)];
        cell.set_symbol("│");
        cell.set_style(edge_style);
    }

    let mut idx = 0usize;
    for y in uncovered_rect.y..uncovered_rect.bottom() {
        for x in uncovered_rect.x..uncovered_rect.right() {
            buf[(x, y)] = saved[idx].clone();
            idx += 1;
        }
        if uncovered_width > 0 && visible_x > uncovered_rect.x {
            let seam_left = visible_x - 1;
            if buf[(seam_left, y)].symbol().width() > 1 {
                buf[(seam_left, y)].set_symbol(" ");
            }
        }
    }

    // Slide renders at shifted coordinates, so never leave unshifted `full_rect`
    // hit regions over the live transcript or misaligned panel rows.
    let _ = direction;
    panel.clear_paint();
}

#[allow(clippy::too_many_arguments)]
fn render_panel_with_surface(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &UiState,
    panel: &SidePanel,
    bindings: &Bindings,
    palette: Palette,
    ignore_overlay_rect: bool,
    border_hovered: bool,
    force_docked_surface: bool,
) {
    // A docked panel is also painted behind the centered overlay. Only the
    // foreground pass owns the output viewport, cache, and mouse geometry.
    if panel.output_view.expanded() && !ignore_overlay_rect {
        return;
    }
    let overlay = !force_docked_surface && (!panel.docked() || panel.expanded());
    let surface = if palette.shows_bands() {
        palette.base().bg(palette.surface)
    } else {
        palette.overlay()
    };
    let block = if overlay {
        Block::default()
            .borders(Borders::ALL)
            .border_style(if panel.overlay_open() {
                Style::default().fg(palette.primary)
            } else {
                palette.border()
            })
            .padding(Padding::horizontal(1))
    // The dock reserves its last row for tabs. Floating views sit above the footer.
    } else if panel.resizing() || panel.overlay_open() {
        // Highlight the left edge while dragging without shifting content.
        Block::default()
            .borders(Borders::LEFT)
            .border_style(Style::default().fg(palette.primary))
            .padding(Padding::new(1, 1, 0, 1))
    } else if border_hovered {
        // Show a subtle left edge while the pointer hovers the resize handle.
        Block::default()
            .borders(Borders::LEFT)
            .border_style(palette.border())
            .padding(Padding::new(1, 1, 0, 1))
    } else {
        Block::default()
            .borders(Borders::NONE)
            .padding(Padding::new(2, 1, 0, 1))
    };
    let inner = block.inner(area);
    frame.render_widget(block.style(surface), area);
    let width = usize::from(inner.width);
    let height = usize::from(inner.height);
    if width == 0 || height == 0 {
        *panel.painted.borrow_mut() = Painted::default();
        return;
    }

    if panel.mode == PanelMode::Shortcuts {
        *panel.painted.borrow_mut() = Painted {
            surface: area,
            area: inner,
            ..Painted::default()
        };
        panel
            .shortcuts
            .borrow_mut()
            .render(frame, inner, bindings, palette, panel.overlay_open());
        return;
    }
    if panel.output_view.expanded() {
        peek::render_expanded(frame, inner, area, state, panel, palette);
        return;
    }

    if panel.mode == PanelMode::Files {
        files::render(frame, inner, area, state, panel, palette);
        return;
    }

    if panel.timeline_active() {
        timeline::render(frame, inner, area, state, panel, palette);
        return;
    }

    let docked = force_docked_surface || (panel.docked() && !panel.expanded());
    let footer_height = usize::from(inner.height > 1);
    let body_rect = Rect {
        height: inner.height.saturating_sub(footer_height as u16),
        ..inner
    };
    // Reserve a steady 1-column scrollbar gutter so overflow never shifts row clipping.
    let gutter = u16::from(body_rect.width > 1);
    let row_rect = Rect {
        width: body_rect.width - gutter,
        ..body_rect
    };
    let body_width = usize::from(row_rect.width);
    let body_height = usize::from(row_rect.height);

    // Use the same two columns for each disclosure marker and its body indent.
    let width = body_width.saturating_sub(2);
    let mut rows = PanelRows::new(palette);
    let recent = timeline::recent_turns(state, reading::MAX_RECENT_TURNS);
    // A new prompt joins the timeline only after its first response or tool call.
    let current = state.run_progress.map(|run| {
        recent
            .1
            .first()
            .filter(|turn| turn.entry_id == run.prompt)
            .map_or(recent.0 + 1, |turn| turn.turn_number)
    });
    // A decision always comes first and cannot be folded away.
    if let Some(approval) = approval_lines(state, current, width, palette) {
        for line in approval {
            rows.push(line, None);
        }
        rows.last_open = true;
    } else {
        current_turn_rows(&mut rows, state, panel, current, width, palette);
    }
    let (header, branch_row) = header_lines(state, bindings, docked, width, palette);
    if !header.is_empty() {
        rows.section(Section::Header, header);
        if let Some(row) = branch_row {
            rows.action(row, PanelAction::Open(Target::Tree));
        }
    }

    // With focus, as `/ps` and the background strip open it, every running/finished
    // item is listed so each can be selected; the docked panel bounds each bucket.
    let (shown_active, shown_finished) = if panel.overlay_open() {
        (usize::MAX, usize::MAX)
    } else {
        (running::MAX_RUNNING_ROWS, running::MAX_FINISHED_ROWS)
    };
    let running_rows = |peek_lines| {
        running::running_lines(
            state,
            panel,
            shown_active,
            shown_finished,
            peek_lines,
            width,
            palette,
        )
    };
    let mut running = running_rows(peek::MIN_PEEK_LINES);
    let running_open = running.as_ref().is_some_and(|r| r.open);
    let idle = state.pending_approval.is_none()
        && !ui::run_in_status_line(state)
        && !running.as_ref().is_some_and(|items| items.active);
    let reserved = rows.lines.len()
        + usize::from(rows.last_open)
        + running
            .as_ref()
            .map_or(0, |items| items.lines.len() + usize::from(running_open));
    let workspace = workspace_rows(
        state,
        panel,
        bindings,
        width,
        palette,
        idle,
        recent,
        body_height.saturating_sub(reserved),
    );

    // Grow the live output only into space left by the other visible sections.
    if let Some(base) = &running
        && base.peek.is_some()
    {
        let used = rows.lines.len()
            + workspace.lines.len()
            + base.lines.len()
            + usize::from(workspace.starts_open());
        let spare = body_height.saturating_sub(used);
        if spare > 0 {
            let expanded =
                (usize::from(peek::MIN_PEEK_LINES) + spare).min(usize::from(peek::MAX_PEEK_LINES));
            running = running_rows(expanded as u16);
        }
    }

    let mut peek_span = None;
    let mut peek_confirming = false;
    if let Some(running) = running
        && rows.disclosure(Section::Running, running.lines, running_open)
    {
        let start = rows.current.unwrap().0;
        peek_span = running
            .peek
            .map(|(first, last)| (start + first, start + last));
        peek_confirming = running.peek_confirming;
        for (line, action) in running.actions {
            rows.action(line, action);
        }
    }
    rows.append(workspace);

    let max_scroll = rows.lines.len().saturating_sub(body_height);
    let mut offset = panel.scroll.get().min(max_scroll);
    // Reveal as much of the expanded section or peek as fits, keeping its heading in view.
    for (first, last) in [
        peek_span.filter(|_| panel.reveal_peek.take()),
        panel
            .reveal_section
            .take()
            .and_then(|section| rows.span(section)),
    ]
    .into_iter()
    .flatten()
    {
        let view_h = body_height.max(1);
        if last >= offset + view_h {
            offset = (last + 1 - view_h).min(first);
        } else if first < offset {
            offset = first;
        }
    }
    let approval_id = state
        .pending_approval
        .as_ref()
        .map(|request| &request.call_id);
    if panel.shown_approval.borrow().as_ref() != approval_id {
        *panel.shown_approval.borrow_mut() = approval_id.cloned();
        if approval_id.is_some() {
            offset = 0;
        }
    }
    panel.scroll.set(offset);
    *panel.painted.borrow_mut() = Painted {
        surface: area,
        area: row_rect,
        output_button: peek_span.and_then(|(_, hint)| {
            let y = hint.checked_sub(offset)?;
            if y >= body_height || peek_confirming {
                return None;
            }
            Some(peek::expand_button(
                Rect {
                    x: row_rect.x.saturating_add(2),
                    width: width as u16,
                    ..row_rect
                },
                row_rect.y + y as u16,
                panel.overlay_open(),
            ))
        }),
        total: rows.lines.len(),
        actions: rows.actions,
    };
    if let Some(cursor) = panel.overlay_open().then(|| panel.focused(state)).flatten() {
        if let Some(hit) = panel
            .painted
            .borrow()
            .actions
            .iter()
            .filter(|hit| hit.section == cursor.section)
            .nth(cursor.row)
            .cloned()
        {
            mark_focus(&mut rows.lines, &hit, body_width, palette);
        }
    }
    let visible: Vec<_> = rows
        .lines
        .into_iter()
        .skip(offset)
        .take(body_height)
        .collect();
    frame.render_widget(Paragraph::new(visible), row_rect);
    if gutter > 0 && max_scroll > 0 && body_height > 0 {
        let mut scrollbar_state = ScrollbarState::new(max_scroll + 1)
            .position(offset)
            .viewport_content_length(body_height);
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .track_symbol(Some("│"))
            .track_style(Style::default().fg(palette.dim()))
            .thumb_symbol("┃")
            .thumb_style(Style::default().fg(palette.muted));
        frame.render_stateful_widget(scrollbar, body_rect, &mut scrollbar_state);
    }

    if footer_height > 0 {
        let muted = Style::default().fg(palette.muted);
        let footer = Rect {
            y: body_rect.bottom(),
            height: footer_height as u16,
            ..inner
        };
        let hint = if panel.overlay_open() {
            ui::keycap_hints("↑↓ move · Enter open · Esc return", palette).spans
        } else {
            let mut hints = Vec::new();
            for (action, label) in [
                (KeyAction::FocusPanel, "focus"),
                (KeyAction::TogglePanel, "hide"),
            ] {
                let key = ui::primary_label(bindings, action);
                if key != "Unbound" {
                    hints.push(format!("{key} {label}"));
                }
            }
            ui::keycap_hints(&hints.join(" · "), palette).spans
        };
        let more = if max_scroll > 0 {
            format!(" {}/{}", offset + 1, max_scroll + 1)
        } else {
            String::new()
        };
        frame.render_widget(
            Paragraph::new(spread(
                hint,
                vec![Span::styled(more, muted)],
                usize::from(inner.width),
            )),
            footer,
        );
    }
}

/// Keep the same turn numbering as the timeline, including steers within a run.
/// At idle, Recent turns already supplies the compact summary and jump target.
fn current_turn_rows(
    rows: &mut PanelRows,
    state: &UiState,
    panel: &SidePanel,
    current: Option<usize>,
    width: usize,
    palette: Palette,
) {
    let muted = Style::default().fg(palette.muted);
    let running = ui::run_in_status_line(state);
    let failure = reading::latest_failure(state, panel.is_open(Section::Checks, true));
    if !running && failure.is_none() {
        return;
    }
    let number = current
        .map(|n| vec![Span::styled(format!("#{n}"), muted)])
        .unwrap_or_default();
    let title = if running { "Current turn" } else { "Last turn" };
    let open = panel.is_open(Section::Current, true);
    let summary = if failure.is_some() && !open {
        vec![Span::styled("Failed", Style::default().fg(palette.error))]
    } else {
        number
    };
    let header = spread(vec![heading(title, palette)], summary, width);
    if !rows.disclosure(Section::Current, vec![header], open) {
        return;
    }
    if let Some((name, target)) = failure {
        let error = Style::default().fg(palette.error);
        rows.push(
            spread(
                vec![Span::styled("✗ ", error), Span::raw(name)],
                vec![Span::styled("Failed", error)],
                width,
            ),
            Some(PanelAction::Open(target)),
        );
    }
    if !running {
        return;
    }
    let activity = panel.activity;
    let (label, target) = if let Some((_, card)) = ui::active_tool(state) {
        let action = sanitize_for_terminal(&card.action_label());
        let detail = first_line(&card.display_arguments());
        (
            if card.name == "spawn_agent" {
                action
            } else {
                format!("{action} {detail}")
            },
            Some(PanelAction::Open(Target::ToolCall(card.call_id.clone()))),
        )
    } else {
        (ui::activity_phase(state), None)
    };
    let elapsed = activity
        .elapsed
        .map(|elapsed| vec![Span::styled(duration(elapsed), muted)])
        .unwrap_or_default();
    rows.push(
        spread(
            vec![
                Span::styled(
                    format!("{} ", activity.spinner),
                    Style::default().fg(palette.accent),
                ),
                Span::styled(label, Style::default().fg(palette.foreground)),
            ],
            elapsed,
            width,
        ),
        target,
    );
}

/// Session sections below Running, in reading and keyboard order.
#[allow(clippy::too_many_arguments)]
fn workspace_rows(
    state: &UiState,
    panel: &SidePanel,
    bindings: &Bindings,
    width: usize,
    palette: Palette,
    idle: bool,
    recent: (usize, Vec<timeline::TurnDigest>),
    height: usize,
) -> PanelRows {
    let mut workspace = PanelRows::new(palette);
    if let Some(plan) = plan::extract(state) {
        let open = panel.is_open(Section::Plan, plan.done_count() < plan.total());
        let first_step = workspace.lines.len() + usize::from(workspace.last_open) + 1;
        let visible_steps = height.saturating_sub(first_step);
        workspace.disclosure(
            Section::Plan,
            plan::plan_lines(&plan, width, visible_steps, palette),
            open,
        );
    }
    checks::rows(&mut workspace, state, panel, width, palette);
    let room = height.saturating_sub(workspace.lines.len());
    // Prefer extra path rows when there is still room for history and diagnostics.
    let file_rows = if room >= 2 * reading::MAX_CHANGED_FILE_ROWS + 10 {
        2 * reading::MAX_CHANGED_FILE_ROWS
    } else {
        reading::MAX_CHANGED_FILE_ROWS
    };
    reading::changed_files_rows(
        &mut workspace,
        panel,
        &state.git_diff,
        file_rows,
        width,
        palette,
    );
    if let Some(lines) = queue_lines(
        state,
        state.pending_approval.is_some(),
        bindings,
        width,
        palette,
    ) && workspace.disclosure(Section::Queue, lines, panel.is_open(Section::Queue, false))
    {
        let count = (state.queued_steering() + state.queued_follow_ups()).min(MAX_QUEUE_ROWS + 1);
        for index in 1..=count {
            workspace.action(index, PanelAction::Open(Target::Queue));
        }
    }
    reading::recent_turns_rows(
        &mut workspace,
        recent,
        panel.is_open(Section::Timeline, idle),
        width,
        palette,
    );
    reading::context_line(&mut workspace, state, panel, width, palette);
    inventory::inventory_section(&mut workspace, state, panel, width, palette);

    workspace
}

/// A row with `left` at the start and `right` against the end; the left side is
/// clipped to leave room for the right.
pub(crate) fn spread(
    left: Vec<Span<'static>>,
    right: Vec<Span<'static>>,
    width: usize,
) -> Line<'static> {
    let right_width: usize = right.iter().map(|span| span.content.width()).sum();
    let room = width.saturating_sub(right_width + usize::from(right_width > 0));
    let mut spans = clip_spans(left, room);
    let left_width: usize = spans.iter().map(|span| span.content.width()).sum();
    spans.push(Span::raw(
        " ".repeat(width.saturating_sub(left_width + right_width)),
    ));
    spans.extend(right);
    Line::from(spans)
}

/// `spans` cut to `width` columns, clipping the span that crosses it.
pub(crate) fn clip_spans(spans: Vec<Span<'static>>, width: usize) -> Vec<Span<'static>> {
    let mut used = 0;
    let mut clipped = Vec::new();
    for span in spans {
        let span_width = span.content.width();
        if used + span_width <= width {
            used += span_width;
            clipped.push(span);
        } else {
            let text = ui::clip_columns(&span.content, width - used);
            clipped.push(Span::styled(text, span.style));
            break;
        }
    }
    clipped
}

/// Highlight the focused row across the panel's `width`, or a single column range
/// when a line holds several inline links (such as the inventory summary).
fn mark_focus(lines: &mut [Line<'static>], hit: &ActionHit, width: usize, palette: Palette) {
    let Some((start, end)) = hit.columns else {
        for line in lines.iter_mut().skip(hit.line).take(hit.height) {
            let padding = width.saturating_sub(line.width());
            line.spans.push(Span::raw(" ".repeat(padding)));
            *line = palette.selected_line(std::mem::take(line));
        }
        return;
    };
    let Some(line) = lines.get_mut(hit.line) else {
        return;
    };
    let start = usize::from(start);
    let end = usize::from(end);
    let mut col = 0usize;
    let selection = palette.selection();
    for span in &mut line.spans {
        let span_end = col + span.content.width();
        if col >= start && span_end <= end {
            span.style = palette.selected_row(span.style).patch(selection);
        }
        col = span_end;
    }
}

fn heading(title: &str, palette: Palette) -> Span<'static> {
    Span::styled(
        title.to_owned(),
        Style::default()
            .fg(palette.foreground)
            .add_modifier(Modifier::BOLD),
    )
}

/// The session's title, sanitized for the terminal: its name, or the first line of
/// its first prompt before it has one, or `New session`.
pub(crate) fn session_title(state: &UiState) -> String {
    state
        .selected_session
        .as_ref()
        .and_then(|session| session.session_name.as_deref())
        .map(sanitize_for_terminal)
        .or_else(|| {
            state
                .transcript
                .entries()
                .iter()
                .find(|entry| entry.role == TranscriptRole::User)
                .map(|entry| first_line(entry.display_content()))
        })
        .unwrap_or_else(|| "New session".to_owned())
}

/// Header lines for the `Session` tab. When docked, omit the session title (already
/// in the top bar) and workspace path (already in the footer) to keep the top of the
/// dashboard compact. Returns the header lines and the branch row index when present.
fn header_lines(
    state: &UiState,
    bindings: &Bindings,
    docked: bool,
    width: usize,
    palette: Palette,
) -> (Vec<Line<'static>>, Option<usize>) {
    let muted = Style::default().fg(palette.muted);
    let mut lines = if docked {
        Vec::new()
    } else {
        let mut overlay_lines = Vec::new();
        let workspace = ui::footer_workspace_parts(state);
        if !workspace.is_empty() {
            overlay_lines.push(Line::styled(
                ui::clip_columns(&workspace.join(" · "), width),
                muted,
            ));
        }
        overlay_lines
    };
    lines.extend(codemode_line(state, width, palette));
    let mut branch_row = None;
    if let Some(branch) = state
        .context
        .stats
        .as_ref()
        .and_then(|stats| branch_text(&stats.branch))
    {
        let key = match ui::primary_label(bindings, KeyAction::SessionTree).as_str() {
            "Unbound" => "/tree".to_owned(),
            key => key.to_owned(),
        };
        branch_row = Some(lines.len());
        lines.push(spread(
            vec![Span::styled("⑂ ", muted), Span::styled(branch, muted)],
            vec![Span::styled(key, palette.keycap())],
            width,
        ));
    }
    (lines, branch_row)
}

/// Whether the next prompt offers codemode, and which setting decides it. The
/// automatic setting has no row while it leaves codemode off, which is the usual case
/// when no MCP tool is one a script may call.
fn codemode_line(state: &UiState, width: usize, palette: Palette) -> Option<Line<'static>> {
    let snapshot = state.codemode.snapshot.as_deref()?;
    let setting = crate::discovery_view::codemode_label(snapshot.setting);
    let (text, color) = if snapshot.presentation == CodemodePresentation::CodemodeOnly {
        if snapshot.effective_presentation == CodemodePresentation::CodemodeOnly {
            (format!("codemode only · {setting}"), palette.muted)
        } else {
            (
                "codemode only · using direct tools".to_owned(),
                palette.warning,
            )
        }
    } else if !snapshot.available && snapshot.setting == CodemodeSetting::Always {
        (
            format!("codemode {setting} · needs wisp-ai[codemode]"),
            palette.warning,
        )
    } else if snapshot.offered {
        (format!("codemode on · {setting}"), palette.muted)
    } else if snapshot.setting == CodemodeSetting::Automatic {
        return None;
    } else {
        (format!("codemode off · {setting}"), palette.muted)
    };
    Some(Line::styled(
        ui::clip_columns(&text, width),
        Style::default().fg(color),
    ))
}

/// Where the active path sits in the session tree: `from turn 4 · 2
/// siblings`, or `root · 2 branches` on the original line. A session that never
/// branched has no line.
fn branch_text(branch: &SessionBranchSummary) -> Option<String> {
    let plural = |count: u64, one: &str, many: &str| {
        format!("{count} {}", if count == 1 { one } else { many })
    };
    match branch.branched_from_turn {
        Some(0) => Some(format!(
            "from start · {}",
            plural(branch.siblings, "sibling", "siblings")
        )),
        Some(turn) => Some(format!(
            "from turn {turn} · {}",
            plural(branch.siblings, "sibling", "siblings")
        )),
        None if branch.branches > 0 => Some(format!(
            "root · {}",
            plural(branch.branches, "branch", "branches")
        )),
        None => None,
    }
}

fn first_line(text: &str) -> String {
    sanitize_for_terminal(
        text.lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or(""),
    )
    .trim()
    .to_owned()
}

fn duration(elapsed: Duration) -> String {
    crate::tool_cards::format_duration(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
}

/// Queued rows listed before the rest are counted.
const MAX_QUEUE_ROWS: usize = 5;

/// Messages waiting for the run, in the order it takes them in: steers join at its
/// next step, follow-ups once it ends. Nothing while the queue is empty.
fn queue_lines(
    state: &UiState,
    held: bool,
    bindings: &Bindings,
    width: usize,
    palette: Palette,
) -> Option<Vec<Line<'static>>> {
    let muted = Style::default().fg(palette.muted);
    let queued: Vec<_> = state
        .queue
        .steering
        .iter()
        .map(|message| ("↪ steer    ", message))
        .chain(
            state
                .queue
                .follow_up
                .iter()
                .map(|message| ("⏎ follow-up", message)),
        )
        .collect();
    if queued.is_empty() {
        return None;
    }
    let mut lines = vec![spread(
        vec![
            heading("Queue ", palette),
            Span::styled(queued.len().to_string(), muted),
        ],
        vec![Span::styled(
            if held {
                "held until you answer"
            } else {
                "delivered in order"
            },
            muted,
        )],
        width,
    )];
    let number_width = queued.len().min(MAX_QUEUE_ROWS).to_string().len();
    for (index, (kind, message)) in queued.iter().enumerate().take(MAX_QUEUE_ROWS) {
        let lead = format!("{:>number_width$} {kind} ", index + 1);
        let mut room = width.saturating_sub(lead.width());
        let mut row = vec![Span::styled(lead, Style::default().fg(palette.secondary))];
        // The image note comes first so a long message cannot clip it away.
        if let Some(note) = message.image_note() {
            let note = format!("{note} ");
            room = room.saturating_sub(note.width());
            row.push(Span::styled(note, muted));
        }
        row.push(Span::raw(ui::clip_columns(
            &first_line(&message.content),
            room,
        )));
        lines.push(Line::from(row));
    }
    if queued.len() > MAX_QUEUE_ROWS {
        lines.push(Line::styled(
            format!("+{} more · /queue to review", queued.len() - MAX_QUEUE_ROWS),
            muted,
        ));
    }
    // A held queue waits on the decision, which takes the keyboard until answered.
    if held {
        return Some(lines);
    }
    lines.push(Line::styled(
        ui::clip_columns("steers join at the next step", width),
        muted,
    ));
    let restore = ui::primary_label(bindings, KeyAction::RestoreQueue);
    let hints = if restore == "Unbound" {
        "/queue manage".to_owned()
    } else {
        format!("{restore} restore newest · /queue")
    };
    lines.push(ui::keycap_hints(&hints, palette).style(muted));
    Some(lines)
}

/// `Needs approval`: the call waiting on the user, how long it has waited, and what
/// the permission mode means for it. A call missing from the transcript is named by
/// its tool alone.
fn approval_lines(
    state: &UiState,
    current: Option<usize>,
    width: usize,
    palette: Palette,
) -> Option<Vec<Line<'static>>> {
    let pending = state.pending_approval.as_ref()?;
    let muted = Style::default().fg(palette.muted);
    let entry = state
        .transcript
        .tool_entry_for_call(&pending.call_id)
        .and_then(|id| state.transcript.entry_index(id))
        .map(|index| &state.transcript.entries()[index]);
    let tool = entry.and_then(|entry| entry.tool_card());
    let (label, detail) = match (tool, entry.and_then(|entry| entry.process_card())) {
        (Some(card), _) => (card.action_label(), card.display_arguments()),
        // Polling or stopping a background process asks about the process itself.
        (None, Some(card)) => (
            card.action_label().to_owned(),
            card.task_label
                .clone()
                .unwrap_or_else(|| "Background command".to_owned()),
        ),
        (None, None) => (pending.name.clone(), String::new()),
    };
    let label = sanitize_for_terminal(&label);
    let detail = sanitize_for_terminal(&detail.split_whitespace().collect::<Vec<_>>().join(" "));
    // A tool card's clock starts at its call, so it times the wait; a process card's
    // clock is the process's own age.
    let waited = tool
        .and(entry)
        .and_then(|entry| entry.running_elapsed())
        .map(|elapsed| {
            vec![Span::styled(
                duration(elapsed),
                Style::default().fg(palette.warning),
            )]
        })
        .unwrap_or_default();
    let mut lines = vec![spread(
        vec![Span::styled(
            "Needs approval",
            Style::default()
                .fg(palette.warning)
                .add_modifier(Modifier::BOLD),
        )],
        waited,
        width,
    )];
    let inline_room = width.saturating_sub(label.width() + 1);
    let mut tool = Line::from(Span::styled(label.clone(), palette.chip(&label)));
    if detail.width() > inline_room {
        lines.push(tool);
        lines.push(Line::raw(ui::clip_columns(&detail, width)));
    } else {
        tool.push_span(" ");
        tool.push_span(detail);
        lines.push(tool);
    }
    let mut paused = vec![sanitize_for_terminal(&pending.safety)];
    paused.push(if let Some(turn) = current {
        format!("turn #{turn} paused")
    } else {
        "run paused".to_owned()
    });
    lines.push(Line::styled(
        ui::clip_columns(&paused.join(" · "), width),
        muted,
    ));
    if let Some(mode) = permission_mode(state) {
        let note = if pending.grants_allowed {
            format!("permissions {mode}")
        } else {
            "asks on every call".into()
        };
        lines.push(Line::styled(ui::clip_columns(&note, width), muted));
    }
    Some(lines)
}

fn permission_mode(state: &UiState) -> Option<&'static str> {
    state
        .permissions
        .snapshot
        .as_ref()
        .map(|permissions| match permissions.mode {
            PermissionMode::Ask => "ask",
            PermissionMode::Auto => "auto (edits)",
            PermissionMode::AutoCommands => "auto (commands)",
            PermissionMode::Yolo => "YOLO",
        })
}

fn push_controls(rows: &mut PanelRows, panel: &SidePanel, width: usize, palette: Palette) {
    let toggle_label = if panel.expanded {
        "[Restore]"
    } else {
        "[Expand]"
    };
    let toggle_width = toggle_label.width();
    if toggle_width > width {
        return;
    }
    let start = (width - toggle_width) as u16;
    rows.section(
        Section::Controls,
        vec![Line::from(vec![
            Span::raw(" ".repeat(width - toggle_width)),
            Span::styled(toggle_label, Style::default().fg(palette.muted)),
        ])],
    );
    rows.action_range(0, start, width as u16, PanelAction::ToggleExpand);
}

mod checks;
mod files;
mod inventory;
mod peek;
mod perf;
mod plan;
mod reading;
mod running;
mod shortcuts;
mod terminal_output;
mod timeline;

#[derive(Default)]
struct PanelRows {
    lines: Vec<Line<'static>>,
    actions: Vec<ActionHit>,
    current: Option<(usize, Section)>,
    last_open: bool,
    palette: Palette,
}

impl PanelRows {
    fn new(palette: Palette) -> Self {
        Self {
            palette,
            ..Self::default()
        }
    }

    fn section(&mut self, kind: Section, lines: Vec<Line<'static>>) {
        self.current = Some((self.lines.len(), kind));
        self.lines.extend(lines);
    }

    /// Register the heading first so folded bodies contribute no mouse or keyboard targets.
    fn disclosure(&mut self, section: Section, mut lines: Vec<Line<'static>>, open: bool) -> bool {
        if open && self.last_open {
            self.divider();
        }
        self.last_open = open;
        if !open {
            lines.truncate(1);
        }
        for (i, line) in lines.iter_mut().enumerate() {
            let prefix = match (i, open) {
                (0, true) => " ",
                (0, false) => " ",
                _ => "  ",
            };
            line.spans.insert(
                0,
                Span::styled(prefix, Style::default().fg(self.palette.muted)),
            );
        }
        self.section(section, lines);
        self.action(
            0,
            PanelAction::Toggle(Disclosure::Section { section, open }),
        );
        open
    }

    fn span(&self, section: Section) -> Option<(usize, usize)> {
        let start = self.actions.iter().find(|hit| hit.section == section)?.line;
        let end = self
            .actions
            .iter()
            .find(|hit| hit.line > start && hit.section != section)
            .map_or(self.lines.len(), |hit| hit.line);
        Some((start, end.saturating_sub(1)))
    }

    fn starts_open(&self) -> bool {
        matches!(
            self.actions.first().map(|hit| &hit.action),
            Some(PanelAction::Toggle(Disclosure::Section { open: true, .. }))
        )
    }

    fn append(&mut self, mut other: PanelRows) {
        if self.last_open && other.starts_open() {
            self.divider();
        }
        let offset = self.lines.len();
        self.lines.extend(other.lines);
        for hit in &mut other.actions {
            hit.line += offset;
        }
        self.actions.extend(other.actions);
    }

    fn divider(&mut self) {
        self.lines.push(Line::default());
    }

    fn action(&mut self, row: usize, action: PanelAction) {
        let (start, kind) = self.current.expect("section before action");
        if start + row < self.lines.len() {
            self.actions.push(ActionHit {
                line: start + row,
                height: 1,
                columns: None,
                section: kind,
                action,
            });
        }
    }

    fn action_range(&mut self, row: usize, start_col: u16, end_col: u16, action: PanelAction) {
        let (start, kind) = self.current.expect("section before action");
        if start + row < self.lines.len() {
            self.actions.push(ActionHit {
                line: start + row,
                height: 1,
                columns: Some((start_col, end_col)),
                section: kind,
                action,
            });
        }
    }

    fn continuation(&mut self, line: Line<'static>) {
        if let Some(hit) = self.actions.last_mut()
            && hit.line + hit.height == self.lines.len()
        {
            hit.height += 1;
        }
        self.push(line, None);
    }

    fn push(&mut self, mut line: Line<'static>, action: Option<PanelAction>) {
        line.spans.insert(0, Span::raw("  "));
        if let Some(action) = action {
            let (_, kind) = self.current.expect("section before row");
            self.actions.push(ActionHit {
                line: self.lines.len(),
                height: 1,
                columns: None,
                section: kind,
                action,
            });
        }
        self.lines.push(line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keybindings::Bindings;
    use crate::prompt_editor::PromptEditor;
    use crate::reducer::ViewStatus;
    use crate::reducer::git_diff::GitDiffFile;
    use crate::startup_logo::LogoChoice;
    use crate::transcript::{RunOutcome, RunResult};
    use crate::transcript_view::{TranscriptRowCache, TranscriptViewport};
    use crate::ui::{ComposerLayoutCache, ConnectionInfo};
    use crossterm::event::MouseButton;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use wisp_protocol::events::{
        ContextAccountingMethod, ContextBreakdown, ContextBudget, ContextEstimate, ContextItem,
        ContextSource, ContextSourceItem, ContextSourceUsage, ContextTurnGrowth, McpServerSnapshot,
        McpServerStatus, McpStatusSnapshot, PermissionState, SessionCostSummary, SessionStats,
        SessionTokenUsage,
    };

    fn budget() -> ContextBudget {
        ContextBudget {
            estimate: ContextEstimate {
                total_tokens: 198_800,
            },
            observed_tokens: Some(198_800),
            observed_is_current: true,
            effective_tokens: None,
            accounting_method: ContextAccountingMethod::ProviderObserved,
            context_window: Some(272_000),
            reserve_tokens: 1_000,
        }
    }

    fn file(path: &str, status: &str, before: &str, after: &str) -> GitDiffFile {
        GitDiffFile {
            path: path.into(),
            status: status.into(),
            before: before.into(),
            after: after.into(),
            notice: String::new(),
            ..Default::default()
        }
    }

    fn changes(files: Vec<GitDiffFile>) -> Arc<GitDiffSnapshot> {
        Arc::new(GitDiffSnapshot {
            generation: 1,
            head: "abc123".into(),
            files,
            truncated: false,
        })
    }

    /// A session two runs in, with everything the panel shows loaded.
    fn session() -> UiState {
        let mut state = UiState::new(
            "openai-codex".into(),
            Some("gpt-6-astra".into()),
            Some("high".into()),
        );
        state.workspace_cwd = Some("/srv/wisp".into());
        state.git_branch = Some("fix/timeouts".into());
        state.context.budget = Some(budget());
        state.context.stats = Some(Box::new(SessionStats {
            session_id: None,
            active_message_count: 4,
            compaction_count: 0,
            usage: SessionTokenUsage {
                input_tokens: 1,
                output_tokens: 1,
                total_tokens: 2,
                cache_read_input_tokens: None,
                cache_write_input_tokens: None,
            },
            context: budget(),
            compaction: None,
            cost: SessionCostSummary {
                known_usd: "1.8412".into(),
                complete: true,
                priced_record_count: 3,
                unpriced_record_count: 0,
            },
            cache_summary: None,
            context_breakdown: None,
            branch: Default::default(),
            used_skill_names: Vec::new(),
        }));
        state.permissions.snapshot = Some(Arc::new(PermissionState {
            mode: PermissionMode::Ask,
            saved_mode: None,
            project_path: None,
            session_only_yolo: false,
            command_allow_rules: Vec::new(),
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
        state.git_diff.snapshot = Some(changes(vec![
            file("src/lib.rs", "modified", "a\nb\n", "a\nc\nd\n"),
            file("notes.md", "untracked", "", "new\n"),
        ]));
        for (turn, (prompt, outcome)) in [
            ("why does codex time out", RunOutcome::Completed),
            ("add a read timeout setting", RunOutcome::Cancelled),
        ]
        .into_iter()
        .enumerate()
        {
            let id = state.transcript.append_prompt(prompt.into());
            state
                .transcript
                .complete_message(turn as u64 + 1, "Done.".into());
            state.transcript.attach_run_result(
                id,
                RunResult {
                    duration_ms: Some(252_000),
                    outcome,
                },
            );
        }
        state
    }

    fn screen(state: &UiState, panel: &mut SidePanel, width: u16) -> Vec<String> {
        screen_of_height(state, panel, width, 40)
    }

    fn screen_of_height(
        state: &UiState,
        panel: &mut SidePanel,
        width: u16,
        height: u16,
    ) -> Vec<String> {
        panel.observe_width(width);
        panel.sync_files(&state.git_diff);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                ui::render_interactive(
                    frame,
                    frame.area(),
                    state,
                    &mut TranscriptViewport::default(),
                    &mut TranscriptRowCache::default(),
                    &mut ComposerLayoutCache::default(),
                    &PromptEditor::default(),
                    &ConnectionInfo {
                        backend_version: "test".into(),
                    },
                    None,
                    None,
                    true,
                    None,
                    0,
                    Palette::default(),
                    &Bindings::default(),
                    crate::ui::Welcome {
                        logo: LogoChoice::AdalBraille,
                        ..crate::ui::Welcome::default()
                    },
                    None,
                    ui::Motion::default(),
                    ui::StatusTimers::default(),
                    None,
                    Some(panel),
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect())
            .collect()
    }

    /// The panel's columns of each row.
    fn panel_text(rows: &[String], width: u16) -> String {
        let start = usize::from(
            width
                - if docks(width) {
                    PANEL_WIDTH
                } else {
                    DETAIL_WIDTH
                },
        );
        rows.iter()
            .map(|row| {
                row.chars()
                    .skip(start)
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn compact_session_gives_the_transcript_room() {
        let mut panel = SidePanel::default();
        let mut state = running();
        state
            .transcript
            .complete_message(3, "- [x] Inspect\n- [ ] Verify".into());
        let text = panel_text(&screen(&state, &mut panel, 180), 180);
        let order = [
            "Current turn",
            "Plan",
            "Changed files",
            "Recent turns",
            "Context",
        ];
        for pair in order.windows(2) {
            assert!(row_of(&text, pair[0]) < row_of(&text, pair[1]), "{text}");
        }
        assert!(text.contains("#3") && !text.contains("────"), "{text}");
        assert_eq!(panel.current_docked_width(), 40);
        assert!(text.contains(" Recent turns"));
        let idle = panel_text(&screen(&session(), &mut panel, 180), 180);
        assert!(!idle.contains("Current turn") && idle.contains(" Recent turns"));
    }

    #[test]
    fn wide_terminal_docks_panel() {
        let rows = screen(&session(), &mut SidePanel::default(), 200);
        let panel = panel_text(&rows, 200);
        for expected in [
            "73% · $1.84",
            "F8 focus",
            " Context",
            " Changed files",
            "M lib.rs",
            "      src",
            "? notes.md",
            " Recent turns",
            " MCP",
        ] {
            assert!(panel.contains(expected), "{expected}\n{panel}");
        }
        // Docked panel drops duplicated title/workspace and keeps static inventories compact.
        for omitted in [
            "/srv/wisp · fix/timeouts",
            "Permissions",
            "Ctrl+P panel",
            "MCP servers",
            "Breakdown",
            "No changes",
            "reading…",
        ] {
            assert!(!panel.contains(omitted), "{omitted}\n{panel}");
        }
        // With the Session panel already docked, offer tree navigation in the footer.
        let footer = rows.last().unwrap();
        assert!(
            footer.contains("Ctrl+T tree") && !footer.contains("Ctrl+P panel"),
            "{footer}"
        );
    }

    #[test]
    fn docked_panel_leaves_yolo_to_main_column() {
        let mut state = session();
        state.permissions.snapshot = Some(Arc::new(wisp_protocol::events::PermissionState {
            mode: PermissionMode::Yolo,
            saved_mode: Some(PermissionMode::Yolo),
            project_path: Some("/srv/wisp".into()),
            session_only_yolo: false,
            command_allow_rules: Vec::new(),
        }));
        let mut compacting = state.clone();
        compacting.view_status = ViewStatus::Running;
        compacting.interaction_status = crate::reducer::InteractionStatus::Compacting;
        // The footer names it in both tall and short terminals, also while
        // the status line names a compaction the composer cannot frame.
        for (state, height) in [(&state, 40), (&state, 12), (&compacting, 40)] {
            let rows = screen_of_height(state, &mut SidePanel::default(), 200, height);
            let panel = panel_text(&rows, 200);
            assert!(!panel.contains("YOLO"), "{panel}");
            assert!(
                rows.iter().any(|row| row.contains("YOLO")),
                "{height}\n{rows:#?}"
            );
        }
    }

    fn reading_session() -> UiState {
        let mut state = with_split(session());
        let mut catalog = crate::commands::tests::skills();
        catalog.entries = ["wisp-development", "playwright", "frontend-design"]
            .into_iter()
            .map(|name| wisp_protocol::events::SkillCatalogEntry {
                prerequisites: None,
                name: name.into(),
                description: format!("Instructions for {name}"),
                source: wisp_protocol::events::SkillSource::PackageWisp,
            })
            .collect();
        catalog.project_trusted = true;
        catalog.diagnostics.clear();
        state.skills.snapshot = Some(Arc::new(catalog));
        state.context.stats.as_mut().unwrap().used_skill_names = vec!["wisp-development".into()];
        state
    }

    #[test]
    fn empty_sections_disappear() {
        let mut lone = UiState::new("openai-codex".into(), None, None);
        lone.transcript
            .append_prompt("why does codex time out".into());
        lone.git_diff.snapshot = Some(changes(Vec::new()));
        let docked = panel_text(&screen(&lone, &mut SidePanel::default(), 200), 200);
        let focused = overlay_text(&lone);
        assert!(!docked.contains("Session"), "{docked}");
        assert!(docked.contains("F8 focus"), "{docked}");
        assert!(!docked.contains("why does codex time out"), "{docked}");
        assert!(!focused.contains("why does codex time out"), "{focused}");
        for text in [&docked, &focused] {
            for absent in [
                "Plan",
                "Running",
                "Queue",
                "Needs attention",
                "Context",
                "Changed files",
                "MCP",
                "skills",
                "No changes",
                "reading…",
                "Recent turns",
            ] {
                assert!(!text.contains(absent), "{absent}\n{text}");
            }
        }
    }

    #[test]
    fn short_panel_shows_next_step() {
        let mut state = running();
        state.transcript.complete_message(
            2,
            format!("Plan:\n{}- [ ] Verify tests", "- [x] Finished\n".repeat(8)),
        );
        let text = panel_text(
            &screen_of_height(&state, &mut SidePanel::default(), 200, 13),
            200,
        );
        assert!(text.contains("8 of 9"), "{text}");
        assert!(text.contains("○ Verify tests"), "{text}");
    }

    #[test]
    fn running_leads_with_plan_and_running_items() {
        let mut state = running();
        state.transcript.complete_message(
            2,
            "Plan:\n- [x] Inspect side panel\n- [x] Update layout\n- [ ] Verify tests".into(),
        );
        // Active subagent with a nested tool call.
        let subagent_call = crate::tool_cards::ToolCallInput {
            call_id: "sub-1".into(),
            name: "spawn_agent".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({"task": "audit side panel tests"}),
        };
        state.transcript.observe_tool_call(subagent_call);
        assert!(state.transcript.observe_script_call("sub-1", |script| {
            script.call_started(
                "nested-1",
                "read",
                serde_json::json!({"path": "side_panel.rs"}),
            )
        }));
        // Running background process with retained output.
        backend(
            &mut state,
            crate::reducer::BackendEvent::from_projection_value(&serde_json::json!({
                "type": "rpc.state", "command_id": "get_state-1",
                "timestamp": "2026-11-15T09:00:00Z",
                "state": {
                    "provider": "fake", "auto_compaction_enabled": true,
                    "steering_mode": "one_at_a_time", "follow_up_mode": "one_at_a_time",
                    "pending_steering_count": 0, "pending_follow_up_count": 0,
                    "background_processes": [
                        {"process_id": "server", "command": "cargo watch -x test", "started_at_ms": 0}
                    ]
                }
            }))
            .unwrap(),
        );

        let docked = panel_text(&screen(&state, &mut SidePanel::default(), 200), 200);
        let focused = overlay_text(&state);
        assert!(!docked.contains("Reading side_panel.rs"));
        assert!(focused.contains("Reading side_panel.rs"));
        for panel in [&docked, &focused] {
            for expected in [
                "Running",
                "1  cargo watch -x test",
                " audit side panel tests",
                "1 call",
                "Plan",
                "2 of 3",
                "○ Verify tests",
            ] {
                assert!(panel.contains(expected), "{expected}\n{panel}");
            }
            assert!(
                row_of(panel, "Running") < row_of(panel, "Changed files"),
                "{panel}"
            );
            assert!(
                row_of(panel, "Plan") < row_of(panel, "Changed files"),
                "{panel}"
            );
            assert!(row_of(panel, "Plan") < row_of(panel, "Context"), "{panel}");
        }

        // The first child in Running is the background process;
        // Down moves to the subagent and Enter opens its transcript card.
        let mut panel = overlay(&state);
        focus_section(&mut panel, &state, Section::Running);
        panel.key(KeyCode::Down, &state);
        panel.key(KeyCode::Down, &state);
        assert_eq!(
            panel.key(KeyCode::Enter, &state),
            OverlayKey::Open(Target::Subagent("sub-1".into()))
        );
    }

    fn set_linear(state: &mut UiState, status: McpServerStatus) {
        let snapshot = Arc::make_mut(state.mcp.snapshot.as_mut().unwrap());
        snapshot.servers[1].status = status;
    }

    #[test]
    fn failure_links_to_tool() {
        let mut state = running();
        backend(
            &mut state,
            crate::reducer::BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.result", "call_id": "push-1", "name": "bash",
                "output": "failed", "is_error": true
            }))
            .unwrap(),
        );
        let mut folded = SidePanel::default();
        folded.set_open(Section::Current, false);
        let text = panel_text(&screen(&state, &mut folded, 200), 200);
        assert!(
            text.lines()
                .any(|line| line.contains("turn") && line.contains("Failed")),
            "{text}"
        );
        let mut panel = overlay(&state);
        focus_section(&mut panel, &state, Section::Current);
        panel.key(KeyCode::Down, &state);
        assert_eq!(
            panel.key(KeyCode::Enter, &state),
            OverlayKey::Open(Target::ToolCall("push-1".into()))
        );
        state.transcript.append_prompt("Try again".into());
        paint_overlay(&state, &panel);
        assert!(
            !panel
                .targets(Section::Current, &state)
                .contains(&PanelAction::Open(Target::ToolCall("push-1".into())))
        );
    }

    #[test]
    fn missing_snapshots_show_actionable_status_in_place() {
        let mut state = UiState::new("fake".into(), None, None);
        state.mcp.error = Some("private details".into());
        state.skills.error = Some("private details".into());
        state.plugins.error = Some("private details".into());
        state.git_diff.error = Some("private details".into());
        let mut panel = SidePanel::default();
        let text = panel_text(&screen(&state, &mut panel, 200), 200);
        assert!(!text.contains("Needs attention") && !text.contains("private details"));
        for (title, command, section, target) in [
            (
                "Changed files",
                "/diff",
                Section::ChangedFiles,
                Target::Diff(None),
            ),
            ("MCP", "/mcp", Section::Mcp, Target::Mcp),
            ("Skills", "/skills", Section::Skills, Target::Skills),
            ("Plugins", "/plugin", Section::Plugins, Target::Plugins),
        ] {
            assert!(
                text.lines().any(|line| line.contains(title)
                    && line.contains("Unavailable")
                    && line.contains(command)),
                "{text}"
            );
            assert_eq!(
                panel.targets(section, &state),
                vec![PanelAction::Open(target)]
            );
        }
    }

    #[test]
    fn loading_and_project_trust_belong_to_their_inventory() {
        use crate::reducer::{UiAction, reduce};
        let mut state = UiState::new("fake".into(), None, None);
        for action in [UiAction::LoadMcpStatus, UiAction::LoadSkills] {
            reduce(&mut state, action, &mut Ids).unwrap();
        }
        let text = panel_text(&screen(&state, &mut SidePanel::default(), 200), 200);
        for title in ["MCP", "Skills"] {
            assert!(
                text.lines()
                    .any(|line| line.contains(title) && line.contains("Loading…")),
                "{text}"
            );
        }
        let mut state = reading_session();
        let catalog = Arc::make_mut(state.skills.snapshot.as_mut().unwrap());
        catalog.entries.clear();
        catalog.project_trusted = false;
        let text = panel_text(&screen(&state, &mut SidePanel::default(), 200), 200);
        assert!(
            text.lines()
                .any(|line| line.contains("Skills") && line.contains("Awaiting trust")),
            "{text}"
        );
    }

    #[test]
    fn mcp_heading_states_status_in_words() {
        let mut state = reading_session();
        let healthy = panel_text(&screen(&state, &mut SidePanel::default(), 200), 200);
        assert!(!healthy.contains("Needs attention"), "{healthy}");
        assert!(!healthy.contains("Disconnected"), "{healthy}");

        set_linear(&mut state, McpServerStatus::Disconnected);
        let disconnected = panel_text(&screen(&state, &mut SidePanel::default(), 200), 200);
        assert!(!disconnected.contains("Needs attention"), "{disconnected}");
        assert!(
            disconnected
                .lines()
                .any(|line| line.contains("MCP") && line.contains("Disconnected")),
            "{disconnected}"
        );
        assert!(
            disconnected.contains("Disconnected · /mcp"),
            "{disconnected}"
        );

        let mut open = SidePanel::default();
        open.set_open(Section::Mcp, true);
        let details = panel_text(&screen(&state, &mut open, 200), 200);
        assert!(
            details
                .lines()
                .any(|line| line.contains("linear") && line.contains("disconnected")),
            "{details}"
        );
        set_linear(&mut state, McpServerStatus::Connecting);
        let connecting = panel_text(&screen(&state, &mut SidePanel::default(), 200), 200);
        assert!(connecting.contains("Connecting · /mcp"), "{connecting}");

        let mut mixed = state.clone();
        let snapshot = Arc::make_mut(mixed.mcp.snapshot.as_mut().unwrap());
        snapshot.servers[0].status = McpServerStatus::Disconnected;
        let mut unavailable = snapshot.servers[0].clone();
        unavailable.status = McpServerStatus::Unavailable;
        snapshot.servers.push(unavailable);
        let text = panel_text(&screen(&mixed, &mut SidePanel::default(), 200), 200);
        assert!(text.contains("2 off · 1 connecting"), "{text}");
        set_linear(&mut state, McpServerStatus::Disabled);
        let disabled = panel_text(&screen(&state, &mut SidePanel::default(), 200), 200);
        assert!(!disabled.contains("Needs attention"), "{disabled}");
    }

    #[test]
    fn context_line_turns_amber_and_red() {
        let palette = Palette::default();
        let color_for = |tokens: u64| {
            let mut state = session();
            let budget = state.context.budget.as_mut().unwrap();
            budget.observed_tokens = Some(tokens);
            budget.context_window = Some(100_000);
            let mut panel = SidePanel::default();
            panel.observe_width(200);
            let mut terminal = Terminal::new(TestBackend::new(52, 20)).unwrap();
            terminal
                .draw(|frame| {
                    render(
                        frame,
                        frame.area(),
                        &state,
                        &panel,
                        &Bindings::default(),
                        palette,
                    );
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            let y = (0..20)
                .find(|&y| {
                    (0..52)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                        .contains("Context")
                })
                .expect("context line");
            let pct_x = (0..52)
                .find(|&x| buffer[(x, y)].symbol() == "%")
                .expect("percent symbol");
            buffer[(pct_x, y)].fg
        };
        assert_eq!(color_for(14_000), palette.muted);
        assert_eq!(color_for(75_000), palette.warning);
        assert_eq!(color_for(92_000), palette.error);
    }

    fn expanded_context() -> SidePanel {
        let mut panel = SidePanel::default();
        panel.set_open(Section::Context, true);
        panel.set_open(Section::Performance, true);
        panel
    }

    #[test]
    fn context_section_renders_bar_sparkline_and_telemetry() {
        let mut state = session();
        state.context.budget.as_mut().unwrap().reserve_tokens = 20_000;
        // Without turns or run totals, only summary + segmented bar render.
        let basic = panel_text(&screen(&state, &mut expanded_context(), 200), 200);
        assert!(basic.contains("198.8K / 272K"), "{basic}");
        assert_eq!(basic.matches("73%").count(), 1, "{basic}");
        assert!(basic.contains('━'), "{basic}");
        assert!(basic.contains('┃'), "{basic}");
        assert!(basic.contains('╍'), "{basic}");
        assert!(
            !basic
                .lines()
                .any(|line| line.trim_start().starts_with("turns ")),
            "{basic}"
        );
        assert!(!basic.contains("tok/s"), "{basic}");

        // With turns and finished run totals (throughput + duration), the 3-line layout appears.
        let stats = state.context.stats.as_mut().unwrap();
        stats.context_breakdown = Some(ContextBreakdown {
            sources: vec![ContextSourceUsage {
                source: ContextSource::Messages,
                tokens: 150_000,
                count: Some(6),
                children: Vec::new(),
            }],
            scaled: false,
            turns: vec![
                ContextTurnGrowth {
                    turn: 1,
                    tokens: 10_000,
                },
                ContextTurnGrowth {
                    turn: 2,
                    tokens: 25_000,
                },
                ContextTurnGrowth {
                    turn: 3,
                    tokens: 15_000,
                },
            ],
            largest: Vec::new(),
        });
        let mut totals = crate::transcript::RunTotals::finished(1_400, 2);
        totals.output_tokens = Some(58);
        totals.model_ms = Some(1_000);
        state.transcript.attach_run_summary(totals);

        let rich = panel_text(&screen(&state, &mut expanded_context(), 200), 200);
        assert!(rich.contains("turns "), "{rich}");
        assert!(rich.contains("1.4s"), "{rich}");
        assert!(rich.contains("Speed"), "{rich}");
        assert!(rich.contains("58.0 tok/s"), "{rich}");
        assert!(rich.contains("avg 58.0"), "{rich}");
        assert!(rich.contains("pk 58.0"), "{rich}");

        // Duration-only RunTotals omits `tok/s` and `Speed` card while keeping duration.
        state
            .transcript
            .attach_run_summary(crate::transcript::RunTotals::finished(1_400, 1));
        let duration_only = panel_text(&screen(&state, &mut expanded_context(), 200), 200);
        assert!(duration_only.contains("turns "), "{duration_only}");
        assert!(!duration_only.contains("tok/s"), "{duration_only}");
        assert!(!duration_only.contains("Speed"), "{duration_only}");
        assert!(duration_only.contains("1.4s"), "{duration_only}");

        state.context.stats.as_mut().unwrap().context_breakdown = None;
        let plain = panel_text(&screen(&state, &mut expanded_context(), 200), 200);
        assert!(
            plain
                .lines()
                .any(|row| row.contains("Last run") && row.contains("1.4s")),
            "{plain}"
        );

        // The first detail row opens the full context view.
        let mut panel = overlay(&state);
        focus_section(&mut panel, &state, Section::Context);
        assert_eq!(panel.key(KeyCode::Enter, &state), OverlayKey::Moved);
        paint_overlay(&state, &panel);
        panel.key(KeyCode::Down, &state);
        assert_eq!(
            panel.key(KeyCode::Enter, &state),
            OverlayKey::Open(Target::Context)
        );
    }

    #[test]
    fn inventory_summary_links_open_dialogs() {
        let mut state = reading_session();
        state.plugins.snapshot = Some(Arc::new(wisp_protocol::events::PluginsSnapshot {
            plugins: vec![wisp_protocol::events::InstalledPluginSummary {
                plugin_id: "demo@market".into(),
                name: "demo".into(),
                marketplace: "market".into(),
                version: None,
                description: String::new(),
                enabled: true,
                commit_sha: "abc".into(),
                skill_names: vec!["s".into()],
                command_names: Vec::new(),
                mcp_server_names: Vec::new(),
                mcp_servers: Vec::new(),
                unsupported_hooks: Vec::new(),
                unsupported_agents: Vec::new(),
                unsupported_lsp: Vec::new(),
                diagnostics: Vec::new(),
                scope: wisp_protocol::events::PluginScope::User,
            }],
            ..Default::default()
        }));

        // Collapsed headings keep inventory totals visible.
        let mut panel = SidePanel::default();
        let closed = panel_text(&screen(&state, &mut panel, 200), 200);
        let closed = closed.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(closed.contains(" MCP 2"), "{closed}");
        assert!(closed.contains(" Skills 3"), "{closed}");
        assert!(closed.contains(" Plugins 1"), "{closed}");
        assert!(!closed.contains("demo@market"), "{closed}");

        // Inspect the inventory without taking focus from the composer.
        screen(&state, &mut panel, 200);
        let hit_for = |panel: &SidePanel, action: &PanelAction| -> (u16, u16) {
            let painted = panel.painted.borrow();
            let hit = painted
                .actions
                .iter()
                .find(|hit| &hit.action == action)
                .expect("expected inventory hit");
            let col = hit.columns.map_or(0, |(start, _)| start);
            (painted.area.x + col, painted.area.y + hit.line as u16)
        };
        let (x, y) = hit_for(
            &panel,
            &PanelAction::Toggle(Disclosure::Section {
                section: Section::Plugins,
                open: false,
            }),
        );
        assert_eq!(panel.click(x, y), OverlayKey::Moved);
        assert!(!panel.overlay_open());
        let open_plugins = panel_text(&screen(&state, &mut panel, 200), 200);
        assert!(open_plugins.contains(" Plugins"), "{open_plugins}");
        assert!(open_plugins.contains("demo@market"), "{open_plugins}");
        assert!(open_plugins.contains("/plugin"), "{open_plugins}");

        // Clicking the drawer footer opens `/plugin`.
        let (fx, fy) = hit_for(&panel, &PanelAction::Open(Target::Plugins));
        assert_eq!(panel.click(fx, fy), OverlayKey::Open(Target::Plugins));

        // Clicking the same heading folds the inventory.
        let (px, py) = hit_for(
            &panel,
            &PanelAction::Toggle(Disclosure::Section {
                section: Section::Plugins,
                open: true,
            }),
        );
        assert_eq!(panel.click(px, py), OverlayKey::Moved);
        let collapsed_again = panel_text(&screen(&state, &mut panel, 200), 200);
        assert!(
            !collapsed_again.contains("demo@market"),
            "{collapsed_again}"
        );

        let mut panel = overlay(&state);
        for (section, target) in [
            (Section::Mcp, Target::Mcp),
            (Section::Skills, Target::Skills),
        ] {
            focus_section(&mut panel, &state, section);
            assert_eq!(panel.key(KeyCode::Enter, &state), OverlayKey::Moved);
            paint_overlay(&state, &panel);
            panel.key(KeyCode::Down, &state);
            assert_eq!(panel.key(KeyCode::Enter, &state), OverlayKey::Open(target));
        }
        assert!(panel.is_open(Section::Mcp, false));
        assert!(panel.is_open(Section::Skills, false));
        assert_eq!(panel.key(KeyCode::Esc, &state), OverlayKey::Close);
    }

    #[test]
    fn folds_survive_background_activity() {
        let mut state = reading_session();
        let mut panel = overlay(&state);
        focus_section(&mut panel, &state, Section::Mcp);
        panel.key(KeyCode::Right, &state);
        assert_eq!(panel.take_section_change(), Some(("mcp", true)));
        state
            .transcript
            .observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: "sub-1".into(),
                name: "spawn_agent".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: serde_json::json!({"task": "work"}),
            });

        paint_overlay(&state, &panel);
        assert!(
            panel
                .targets(Section::Mcp, &state)
                .contains(&PanelAction::Open(Target::Mcp))
        );
        assert_eq!(panel.take_section_change(), None);
        panel.show(PanelMode::Files);
        panel.focus();
        assert_eq!(panel.key(KeyCode::Esc, &state), OverlayKey::Close);
        panel.show(PanelMode::LiveWork);
        panel.focus();
        panel.timeline_open = true;
        assert_eq!(panel.key(KeyCode::Esc, &state), OverlayKey::Close);
        assert!(panel.is_open(Section::Mcp, false));
    }

    #[test]
    fn presentation_row_shows_fallback() {
        use wisp_protocol::events::CodemodeState;
        for (effective, expected) in [
            (
                CodemodePresentation::CodemodeOnly,
                "codemode only · automatic",
            ),
            (
                CodemodePresentation::DirectAndCodemode,
                "codemode only · using direct tools",
            ),
        ] {
            let mut state = UiState::unconfigured();
            state.codemode.snapshot = Some(Arc::new(CodemodeState {
                setting: CodemodeSetting::Automatic,
                presentation: CodemodePresentation::CodemodeOnly,
                effective_presentation: effective,
                available: true,
                offered: effective == CodemodePresentation::CodemodeOnly,
                env_setting: None,
                mcp_tools: 0,
                scriptable_mcp_tools: 0,
            }));
            let line = codemode_line(&state, 44, Palette::default()).unwrap();
            assert_eq!(
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>(),
                expected
            );
        }
    }

    #[test]
    fn codemode_row_names_setting() {
        use wisp_protocol::events::CodemodeState;
        let cases = [
            (
                CodemodeSetting::Automatic,
                true,
                true,
                Some("codemode on · automatic"),
            ),
            (CodemodeSetting::Automatic, true, false, None),
            (
                CodemodeSetting::Always,
                true,
                true,
                Some("codemode on · always"),
            ),
            (
                CodemodeSetting::Never,
                true,
                false,
                Some("codemode off · never"),
            ),
            (
                CodemodeSetting::Always,
                false,
                false,
                Some("codemode always · needs wisp-ai[codemode]"),
            ),
        ];
        for (setting, available, offered, expected) in cases {
            let mut state = UiState::unconfigured();
            assert!(codemode_line(&state, 44, Palette::default()).is_none());
            state.codemode.snapshot = Some(Arc::new(CodemodeState {
                setting,
                presentation: Default::default(),
                effective_presentation: Default::default(),
                available,
                offered,
                env_setting: None,
                mcp_tools: 0,
                scriptable_mcp_tools: 0,
            }));
            let text = codemode_line(&state, 44, Palette::default()).map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            });
            assert_eq!(text.as_deref(), expected, "{setting:?}");
        }
    }

    #[test]
    fn small_viewports_render_without_panicking() {
        let state = reading_session();
        let mut panel = overlay(&state);
        for (width, height) in [(1, 1), (24, 8), (80, 24), (148, 40), (200, 48)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            panel.observe_width(width);
            terminal
                .draw(|frame| {
                    render(
                        frame,
                        frame.area(),
                        &state,
                        &panel,
                        &Bindings::default(),
                        Palette::default(),
                    )
                })
                .unwrap();
        }
    }

    #[test]
    fn reading_render_snapshot() {
        let state = reading_session();
        let mut panel = SidePanel::default();
        panel.observe_width(200);
        panel.sync_files(&state.git_diff);
        let mut terminal = Terminal::new(TestBackend::new(52, 40)).unwrap();
        terminal
            .draw(|frame| {
                render(
                    frame,
                    frame.area(),
                    &state,
                    &panel,
                    &Bindings::default(),
                    Palette::default(),
                )
            })
            .unwrap();
        // Optional visual QA capture of the actual Ratatui cells, never a hand-built mock.
        if let Ok(path) = std::env::var("WISP_TEST_SIDEBAR_SNAPSHOT") {
            let buffer = terminal.backend().buffer();
            let cells: Vec<_> = buffer.content.iter().map(|cell| serde_json::json!({"text":cell.symbol(), "fg":format!("{:?}", cell.fg), "bg":format!("{:?}", cell.bg), "bold":cell.modifier.contains(Modifier::BOLD)})).collect();
            std::fs::write(
                path,
                serde_json::to_string(&serde_json::json!({"width":52,"height":40,"cells":cells}))
                    .unwrap(),
            )
            .unwrap();
        }
    }

    #[test]
    fn docked_footer_keeps_offline_warning_until_mcp_is_visible() {
        let mut state = reading_session();
        set_linear(&mut state, McpServerStatus::Disconnected);
        let mut panel = SidePanel::default();
        let warns = |rows: &[String]| rows.last().unwrap().contains("1 MCP off");
        let session = screen(&state, &mut panel, 200);
        assert!(panel_text(&session, 200).contains("Disconnected"));
        assert!(!warns(&session));
        for mode in [PanelMode::Files, PanelMode::Shortcuts] {
            panel.show(mode);
            assert!(warns(&screen(&state, &mut panel, 200)), "{mode:?}");
        }
        panel.show(PanelMode::LiveWork);
        let short = screen_of_height(&state, &mut panel, 200, 10);
        assert!(!panel_text(&short, 200).contains("Disconnected"));
        assert!(warns(&short));
        state.mcp.error = Some("refresh failed".into());
        let failed = screen(&state, &mut panel, 200);
        assert!(panel_text(&failed, 200).contains("Unavailable"));
        assert!(warns(&failed));
    }

    #[test]
    fn docked_footer_omits_only_visible_telemetry() {
        let mut quiet = session();
        quiet.context.budget.as_mut().unwrap().observed_tokens = Some(61_400);
        quiet.context.stats.as_mut().unwrap().context = quiet.context.budget.clone().unwrap();
        let rows = screen(&quiet, &mut SidePanel::default(), 200);
        let conversation = |row: &str| {
            row.chars()
                .take(usize::from(200 - PANEL_WIDTH))
                .collect::<String>()
        };
        assert!(conversation(&rows[rows.len() - 2]).trim().is_empty());
        assert!(!conversation(rows.last().unwrap()).contains('$'));
        assert!(rows.iter().any(|row| row.contains("Context")));
        assert!(!conversation(rows.last().unwrap()).contains("ctx"));
        let mut panel = SidePanel {
            mode: PanelMode::Files,
            ..Default::default()
        };
        let files = screen(&quiet, &mut panel, 200);
        assert!(conversation(files.last().unwrap()).contains("ctx"));
        let high = screen(&session(), &mut SidePanel::default(), 200);
        assert!(
            conversation(high.last().unwrap()).contains("! ctx"),
            "{high:?}"
        );
    }

    #[test]
    fn docked_panel_grows_capped() {
        for (total, panel) in [
            (148, 44),
            (160, 50),
            (161, 50),
            (180, 60),
            (200, 70),
            (212, 76),
            (240, 76),
        ] {
            let mut view = SidePanel::default();
            assert_eq!(view.docked_width(total), PANEL_WIDTH);
            view.mode = PanelMode::Files;
            let (conversation, docked) = view.split(Rect::new(0, 0, total, 10));
            view.mode = PanelMode::LiveWork;
            view.timeline_open = true;
            assert_eq!(view.docked_width(total), panel);
            assert_eq!((conversation.width, docked.width), (total - panel, panel));
        }
        // The overlay on a terminal too narrow to dock keeps the narrowest width.
        assert_eq!(overlay_area(Rect::new(0, 0, 150, 10)).width, DETAIL_WIDTH);
    }

    const DRAG: MouseEventKind = MouseEventKind::Drag(MouseButton::Left);
    const RELEASE: MouseEventKind = MouseEventKind::Up(MouseButton::Left);

    #[test]
    fn dragged_width_clamps() {
        let now = Instant::now();
        let mut panel = SidePanel::default();
        panel.observe_width(200);
        panel.press_border(now, 0);
        assert!(panel.resizing());
        // The border follows the pointer: column 110 leaves 90 columns.
        assert!(panel.continue_resize(DRAG, 110, now));
        assert_eq!(panel.docked_width(200), 90);
        // Never below the narrowest width, and clamped by the standardized drag ceiling.
        panel.continue_resize(DRAG, 190, now);
        assert_eq!(panel.docked_width(200), PANEL_WIDTH);
        panel.continue_resize(DRAG, 10, now);
        assert_eq!(panel.docked_width(200), max_dragged_width(200));
        panel.continue_resize(DRAG, 110, now);
        assert!(panel.continue_resize(RELEASE, 110, now));
        assert!(!panel.resizing());
        // A terminal that shrinks squeezes the width, and growing back restores it.
        assert_eq!(panel.docked_width(140), max_dragged_width(140));
        assert_eq!(panel.docked_width(200), 90);
        // With no resize in progress, drags belong to someone else.
        assert!(!panel.continue_resize(DRAG, 120, now));
    }

    #[test]
    fn expanded_area_and_toggle_apply_to_both_modes() {
        let expanded = expanded_area(Rect::new(0, 0, 160, 40));
        assert!(expanded.width >= 140 && expanded.width < 160);
        assert!(expanded.height >= 34 && expanded.height < 40);

        let mut panel = SidePanel::default();
        panel.observe_width(160);
        assert!(!panel.expanded());
        panel.toggle_expanded();
        assert!(panel.expanded());
        assert!(panel.overlay_open());
        panel.toggle_expanded();
        assert!(!panel.expanded());
        assert!(!panel.overlay_open());
    }

    #[test]
    fn double_click_resets_width() {
        let start = Instant::now();
        let at = |millis| start + Duration::from_millis(millis);
        let mut panel = SidePanel::default();
        panel.observe_width(200);
        panel.press_border(at(0), 0);
        panel.continue_resize(DRAG, 110, at(0));
        panel.continue_resize(RELEASE, 110, at(0));
        // A drag's release is not a click, so a quick press after it resizes again.
        panel.press_border(at(100), 0);
        assert!(panel.resizing());
        panel.continue_resize(RELEASE, 110, at(150));
        // A slow second click is two clicks.
        panel.press_border(at(1_000), 0);
        assert!(panel.resizing());
        panel.continue_resize(RELEASE, 110, at(1_000));
        assert_eq!(panel.docked_width(200), 90);
        panel.press_border(at(1_200), 0);
        assert!(!panel.resizing());
        assert_eq!(panel.docked_width(200), PANEL_WIDTH);

        // A press elsewhere between two border clicks breaks the double-click.
        panel.press_border(at(2_000), 0);
        panel.continue_resize(DRAG, 110, at(2_000));
        panel.continue_resize(RELEASE, 110, at(2_000));
        panel.press_border(at(2_100), 0);
        panel.continue_resize(RELEASE, 110, at(2_100));
        panel.forget_border_click();
        panel.press_border(at(2_200), 0);
        assert!(panel.resizing());
        assert_eq!(panel.docked_width(200), 90);
    }

    #[test]
    fn drag_keeps_grab_offset() {
        let now = Instant::now();
        let mut panel = SidePanel::default();
        panel.observe_width(200);
        // Pressed one column right of the border at 124: moving down only keeps the width.
        panel.press_border(now, 1);
        panel.continue_resize(DRAG, 125, now);
        assert_eq!(panel.docked_width(200), 76);
        panel.continue_resize(DRAG, 111, now);
        assert_eq!(panel.docked_width(200), 90);
        panel.continue_resize(RELEASE, 111, now);

        // Pressed one column left of the border (in the handle straddle at column 109):
        // releasing in place moves nothing and arms double-click, while dragging moves cleanly.
        panel.press_border(now, -1);
        panel.continue_resize(DRAG, 109, now);
        assert_eq!(panel.docked_width(200), 90);
        panel.continue_resize(DRAG, 99, now);
        assert_eq!(panel.docked_width(200), 100);
        panel.continue_resize(RELEASE, 99, now);

        // Press and release in place at -1 left of the border at 100 counts as a click, not a drag.
        panel.press_border(now, -1);
        panel.continue_resize(RELEASE, 99, now);
        panel.press_border(now + Duration::from_millis(100), -1);
        assert!(!panel.resizing());
        assert_eq!(panel.docked_width(200), PANEL_WIDTH);
    }

    #[test]
    fn release_moves_border() {
        let start = Instant::now();
        let mut panel = SidePanel::default();
        panel.observe_width(200);
        // No drag reported between the press at the border and the release at 110.
        panel.press_border(start, 0);
        panel.continue_resize(RELEASE, 110, start);
        assert_eq!(panel.docked_width(200), 90);
        // That release moved the border, so it is not the first click of a double-click.
        panel.press_border(start + Duration::from_millis(100), 0);
        assert!(panel.resizing());
        assert_eq!(panel.docked_width(200), 90);
    }

    #[test]
    fn held_border_highlights() {
        let palette = Palette::default();
        let edge_cell = |panel: &SidePanel| {
            let mut terminal = Terminal::new(TestBackend::new(200, 20)).unwrap();
            terminal
                .draw(|frame| {
                    let area = panel.split(frame.area()).1;
                    let bindings = Bindings::default();
                    render(frame, area, &session(), panel, &bindings, palette);
                })
                .unwrap();
            let cell = &terminal.backend().buffer()[(200 - panel.docked_width(200), 5)];
            (cell.symbol().to_owned(), cell.fg, cell.bg)
        };
        let mut panel = SidePanel::default();
        panel.observe_width(200);
        // At rest the docked panel uses the surface tier with no vertical divider line.
        let (sym, _, bg) = edge_cell(&panel);
        assert_eq!(sym, " ");
        assert_eq!(bg, palette.surface);
        // While hovering, the left edge shows in the subtle border style.
        let hovered_edge_cell = {
            let mut terminal = Terminal::new(TestBackend::new(200, 20)).unwrap();
            terminal
                .draw(|frame| {
                    let area = panel.split(frame.area()).1;
                    let bindings = Bindings::default();
                    render_panel(
                        frame,
                        area,
                        &session(),
                        &panel,
                        &bindings,
                        palette,
                        false,
                        true,
                    );
                })
                .unwrap();
            let cell = &terminal.backend().buffer()[(200 - panel.docked_width(200), 5)];
            (cell.symbol().to_owned(), cell.fg)
        };
        assert_eq!(hovered_edge_cell.0, "│");
        assert_eq!(hovered_edge_cell.1, palette.border().fg.unwrap());
        // While dragging, the left edge highlights in the primary colour.
        panel.press_border(Instant::now(), 0);
        let (sym, fg, _) = edge_cell(&panel);
        assert_eq!(sym, "│");
        assert_eq!(fg, palette.primary);
    }

    #[test]
    fn undocked_footer_offers_panel() {
        let rows = screen(&session(), &mut SidePanel::default(), 140);
        let footer = rows[rows.len() - 2..].join("\n");
        assert!(!rows.iter().any(|row| row.contains("2 MCP · 2 changed")));
        assert!(
            footer.contains("wisp") && footer.contains("fix/timeouts"),
            "{footer}"
        );
        assert!(footer.contains("Ctrl+P panel"), "{footer}");
    }

    #[test]
    fn partial_snapshot_says_so() {
        let mut state = session();
        let mut snapshot = changes(vec![file("src/lib.rs", "modified", "a\n", "b\n")]);
        Arc::get_mut(&mut snapshot).unwrap().truncated = true;
        state.git_diff.snapshot = Some(snapshot);
        let panel = panel_text(&screen(&state, &mut SidePanel::default(), 200), 200);
        assert!(
            panel.contains("1+") && panel.contains("Changed files"),
            "{panel}"
        );
        assert!(panel.contains("partial snapshot · /diff"), "{panel}");

        let mut empty = changes(Vec::new());
        Arc::get_mut(&mut empty).unwrap().truncated = true;
        state.git_diff.snapshot = Some(empty);
        let panel = panel_text(&screen(&state, &mut SidePanel::default(), 200), 200);
        assert!(!panel.contains("No changes"), "{panel}");
        assert!(
            panel
                .lines()
                .any(|line| line.contains("Changed files") && line.ends_with("0+")),
            "{panel}"
        );
        assert!(panel.contains("partial snapshot · /diff"), "{panel}");
    }

    #[test]
    fn tree_line_follows_branch() {
        let line = |branch: SessionBranchSummary| {
            let mut state = session();
            state.context.stats.as_mut().unwrap().branch = branch;
            let panel = panel_text(&screen(&state, &mut SidePanel::default(), 200), 200);
            panel
                .lines()
                .find_map(|line| line.find('⑂').map(|start| line[start..].to_owned()))
        };
        // A root session that never branched has no line.
        assert_eq!(line(SessionBranchSummary::default()), None);
        let root = line(SessionBranchSummary {
            branches: 2,
            ..Default::default()
        })
        .unwrap();
        assert!(root.starts_with("⑂ root · 2 branches"), "{root}");
        assert!(root.ends_with("Ctrl+T"), "{root}");
        let branched = line(SessionBranchSummary {
            branched_from_turn: Some(4),
            siblings: 1,
            branches: 0,
        })
        .unwrap();
        assert!(
            branched.starts_with("⑂ from turn 4 · 1 sibling "),
            "{branched}"
        );
        let sibling = line(SessionBranchSummary {
            branched_from_turn: Some(4),
            siblings: 2,
            branches: 0,
        })
        .unwrap();
        assert!(
            sibling.starts_with("⑂ from turn 4 · 2 siblings"),
            "{sibling}"
        );
        let rows = screen(&session(), &mut SidePanel::default(), 200);
        assert!(!panel_text(&rows, 200).contains("Ctrl+T tree"));
        assert!(
            rows.iter().any(|row| row.contains("Ctrl+T tree")),
            "{rows:#?}"
        );
    }

    #[test]
    fn small_costs_keep_precision() {
        let cost = |usd: &str| {
            let mut state = session();
            state.context.stats.as_mut().unwrap().cost.known_usd = usd.into();
            crate::context_view::session_cost(&state).unwrap()
        };
        assert_eq!(cost("0.0012"), "$0.0012");
        assert_eq!(cost("0.25"), "$0.250");
        assert_eq!(cost("0.00001"), "<$0.0001");
        assert_eq!(cost("1.8412"), "$1.84");
    }

    /// The third user prompt, with a separate per-run model step counter.
    fn awaiting_first_response() -> UiState {
        let mut state = session();
        let prompt = state.transcript.append_prompt("now push it".into());
        state.run_progress = Some(crate::reducer::RunProgress {
            prompt,
            turn: 6,
            completed_output_tokens: 0,
            streaming_bytes: 0,
        });
        state.view_status = ViewStatus::Running;
        state
    }

    fn running() -> UiState {
        let mut state = awaiting_first_response();
        state.transcript.observe_tool_call(push_call());
        state
    }

    fn push_call() -> crate::tool_cards::ToolCallInput {
        crate::tool_cards::ToolCallInput {
            call_id: "push-1".into(),
            name: "bash".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({"command": "git push -u origin fix/timeouts"}),
        }
    }

    struct Ids;
    impl crate::reducer::CommandIdSource for Ids {
        fn next_id(&mut self, kind: crate::reducer::CommandKind) -> String {
            format!("{}-1", kind.prefix())
        }
    }

    fn backend(state: &mut UiState, event: crate::reducer::BackendEvent) {
        crate::reducer::reduce(
            state,
            crate::reducer::UiAction::BackendEvent(event),
            &mut Ids,
        )
        .unwrap();
    }

    fn queue(state: &mut UiState, steering: &[&str], follow_up: &[&str]) {
        backend(
            state,
            crate::reducer::BackendEvent::QueueUpdated {
                steering: steering.iter().map(|&text| text.into()).collect(),
                follow_up: follow_up.iter().map(|&text| text.into()).collect(),
                follow_up_image_counts: Vec::new(),
                steering_image_counts: Vec::new(),
            },
        );
    }

    /// The running session waiting to approve its push, with a follow-up queued.
    fn approving() -> UiState {
        let mut state = running();
        state.transcript.observe_approval_requested(push_call());
        state.pending_approval = Some(crate::reducer::PendingApproval {
            call_id: "push-1".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"command": "git push -u origin fix/timeouts"}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            safety: "command".into(),
            grants_allowed: true,
            session_only_yolo: false,
            command_prefix: None,
            prompt_reason: None,
            outside_sandbox: false,
            inspection: None,
        });
        state.view_status = ViewStatus::WaitingForApproval;
        queue(&mut state, &[], &["then open the PR"]);
        state
    }

    /// The mocks' split: 198.8k of 272.0k, compacting at 85%.
    fn breakdown() -> ContextBreakdown {
        let item = |label: &str, tokens: u64, count: Option<u64>| ContextSourceItem {
            label: label.into(),
            tokens,
            count,
        };
        let source = |source, tokens, count, children| ContextSourceUsage {
            source,
            tokens,
            count,
            children,
        };
        ContextBreakdown {
            sources: vec![
                source(
                    ContextSource::Messages,
                    152_600,
                    Some(55),
                    vec![
                        item("user", 16_400, Some(8)),
                        item("assistant", 41_000, Some(6)),
                        item("tool output", 95_200, Some(41)),
                    ],
                ),
                source(ContextSource::BuiltInTools, 9_800, Some(12), Vec::new()),
                source(
                    ContextSource::McpTools,
                    14_100,
                    Some(38),
                    vec![
                        item("github", 7_900, Some(21)),
                        item("linear", 3_600, Some(11)),
                        item("deepwiki", 1_400, Some(3)),
                        item("docs-langchain", 1_200, Some(3)),
                    ],
                ),
                source(ContextSource::SystemPrompt, 6_200, None, Vec::new()),
                source(ContextSource::Skills, 2_400, None, Vec::new()),
                source(
                    ContextSource::ProjectInstructions,
                    8_700,
                    Some(2),
                    vec![
                        item("AGENTS.md", 7_900, None),
                        item("rust/AGENTS.md", 800, None),
                    ],
                ),
                source(ContextSource::ProjectContext, 5_000, None, Vec::new()),
            ],
            scaled: true,
            turns: [22_100, 41_300, 12_000, 55_600, 29_600, 38_200]
                .into_iter()
                .zip(1..)
                .map(|(tokens, turn)| ContextTurnGrowth { turn, tokens })
                .collect(),
            largest: vec![ContextItem {
                label: "gh pr checks 766 output".into(),
                tokens: 21_400,
                turn: 6,
            }],
        }
    }

    /// `state` with the mocks' split and a reserve that compacts at 85%.
    fn with_split(mut state: UiState) -> UiState {
        let mut budget = budget();
        budget.reserve_tokens = 40_800;
        state.context.budget = Some(budget.clone());
        let stats = state.context.stats.as_mut().unwrap();
        stats.context = budget;
        stats.context_breakdown = Some(breakdown());
        state
    }

    fn row_of(panel: &str, text: &str) -> usize {
        panel
            .lines()
            .position(|line| line.contains(text))
            .unwrap_or_else(|| panic!("{text}\n{panel}"))
    }

    #[test]
    fn idle_needs_no_badge() {
        let rows = screen(&session(), &mut SidePanel::default(), 200);
        let panel = panel_text(&rows, 200);
        let start = usize::from(200 - PANEL_WIDTH);
        let column: Vec<String> = rows
            .iter()
            .map(|row| row.chars().take(start).collect())
            .collect();
        assert!(!panel.contains("idle"), "{panel}");
        assert!(!column.last().unwrap().contains("idle"), "{column:#?}");
    }

    /// Whether the panel has a `Now` section heading.
    fn has_now(panel: &str) -> bool {
        panel.lines().any(|line| line.trim() == "Now")
    }

    #[test]
    fn current_turn_does_not_reuse_the_previous_number_while_waiting() {
        let panel = panel_text(
            &screen(&awaiting_first_response(), &mut SidePanel::default(), 200),
            200,
        );
        let current = panel
            .lines()
            .find(|row| row.contains("Current turn"))
            .unwrap();
        assert!(current.contains("#3"), "{panel}");
    }

    #[test]
    fn left_folds_the_default_context_preview() {
        let state = reading_session();
        let mut panel = overlay(&state);
        focus_section(&mut panel, &state, Section::Context);
        assert_eq!(panel.targets(Section::Context, &state).len(), 2);
        panel.key(KeyCode::Left, &state);
        paint_overlay(&state, &panel);
        assert_eq!(panel.targets(Section::Context, &state).len(), 1);
        assert_eq!(panel.take_section_change(), Some(("context", false)));
    }

    #[test]
    fn current_turn_matches_the_status_line() {
        let rows = screen(&running(), &mut SidePanel::default(), 200);
        let panel = panel_text(&rows, 200);
        assert!(
            panel.contains("Current turn") && panel.contains("#3"),
            "{panel}"
        );
        assert!(panel.contains("Bash git push"), "{panel}");
        assert!(!panel.contains("turn 6"), "{panel}");
        assert!(
            rows.iter()
                .any(|row| row.contains("⠋ Bash git push -u origin fix/timeouts")),
            "{rows:#?}"
        );
        // An empty queue takes no rows.
        assert!(!panel.contains("Queue"), "{panel}");
    }

    #[test]
    fn background_lists_running() {
        let mut state = session();
        let process = |id: &str, command: &str| serde_json::json!({"process_id": id, "command": command, "started_at_ms": 0});
        let processes = vec![
            process("server", "npm run dev\u{1b}]0;owned\u{7}"),
            process("ci", "gh pr checks 1 --watch"),
        ];
        backend(
            &mut state,
            crate::reducer::BackendEvent::from_projection_value(&serde_json::json!({
                "type": "rpc.state", "command_id": "get_state-1",
                "timestamp": "2026-11-13T09:00:00Z",
                "state": {
                    "provider": "fake", "auto_compaction_enabled": true,
                    "steering_mode": "one_at_a_time", "follow_up_mode": "one_at_a_time",
                    "pending_steering_count": 0, "pending_follow_up_count": 0,
                    "background_processes": processes
                }
            }))
            .unwrap(),
        );

        let panel = panel_text(&screen(&state, &mut SidePanel::default(), 200), 200);

        assert!(panel.contains("Running"), "{panel}");
        assert!(panel.contains("1  npm run dev"), "{panel}");
        assert!(panel.contains("2  gh pr checks 1 --watch"), "{panel}");
        assert!(
            !panel.contains('\u{1b}') && !panel.contains('\u{7}'),
            "{panel:?}"
        );

        // Enter on a row opens its peek.
        let mut panel = overlay(&state);
        focus_section(&mut panel, &state, Section::Running);
        panel.key(KeyCode::Down, &state);
        assert_eq!(panel.key(KeyCode::Enter, &state), OverlayKey::Moved);
        assert_eq!(panel.peek.as_deref(), Some("server"));
    }

    #[test]
    fn docked_lists_only_failed_exits() {
        let mut state = session();
        for (process_id, exit_code) in [("lint", 0), ("tests", 1)] {
            backend(
                &mut state,
                crate::reducer::BackendEvent::from_projection_value(&serde_json::json!({
                    "type": "process.ended", "timestamp": "2026-11-13T09:00:00Z",
                    "process_id": process_id, "command": format!("make {process_id}"),
                    "state": "completed", "exit_code": exit_code,
                    "duration_ms": 1_000, "notify": true,
                }))
                .unwrap(),
            );
        }

        // Docked, the clean exit is only counted.
        let docked = panel_text(&screen(&state, &mut SidePanel::default(), 200), 200);
        assert!(docked.contains("Finished"), "{docked}");
        assert!(!docked.contains("Running"), "{docked}");
        assert!(docked.contains("2 ended"), "{docked}");
        assert!(docked.contains("✗ make tests"), "{docked}");
        assert!(!docked.contains("make lint"), "{docked}");
        assert!(docked.contains("2 ended · 1 failed"), "{docked}");
        assert!(!docked.contains("+1 more · /ps"));

        // A previously watched successful command keeps its final output while
        // the composer owns focus, even when another section opens.
        let mut panel = SidePanel {
            verbosity: Verbosity::Medium,
            peek: Some("lint".into()),
            ..Default::default()
        };
        let visible = panel_text(&screen(&state, &mut panel, 200), 200);
        assert!(visible.contains("✓ make lint"), "{visible}");
        panel.set_open(Section::Context, true);
        let visible = panel_text(&screen(&state, &mut panel, 200), 200);
        assert!(visible.contains("✓ make lint"), "{visible}");
        panel.set_open(Section::Running, false);
        assert!(panel.peek.is_none());

        // Opened over the conversation, as `/ps` opens it, both are listed cleanly.
        let focused = overlay_text(&state);
        assert!(focused.contains("✓ make lint"), "{focused}");
        assert!(focused.contains("done"), "{focused}");
        assert!(!focused.contains("[done]"), "{focused}");
        assert!(focused.contains("✗ make tests"), "{focused}");
        assert!(!focused.contains("more · /ps"), "{focused}");
    }

    #[test]
    fn idle_panel_has_no_background() {
        let panel = panel_text(&screen(&session(), &mut SidePanel::default(), 200), 200);
        assert!(!panel.contains("Running"), "{panel}");
    }

    #[test]
    fn queue_lists_steers_first() {
        let mut state = running();
        queue(
            &mut state,
            &["also check the docs"],
            &["then draft release notes"],
        );
        let mut view = SidePanel::default();
        let folded = panel_text(&screen(&state, &mut view, 200), 200);
        assert!(folded.contains(" Queue 2") && !folded.contains("also check the docs"));
        view.set_open(Section::Queue, true);
        let panel = panel_text(&screen(&state, &mut view, 200), 200);
        for expected in [
            "Queue 2",
            "delivered in order",
            "steers join at the next step",
            "Alt+Up restore newest · /queue",
        ] {
            assert!(panel.contains(expected), "{expected}\n{panel}");
        }
        let steer = row_of(&panel, "1 ↪ steer");
        assert!(
            panel
                .lines()
                .nth(steer)
                .unwrap()
                .contains("also check the docs")
        );
        assert_eq!(row_of(&panel, "2 ⏎ follow-up then draft"), steer + 1);
        assert!(
            row_of(&panel, "Queue") < row_of(&panel, "Context"),
            "{panel}"
        );
    }

    #[test]
    fn new_approval_reveals_the_decision_once_without_pinning_scroll() {
        let state = approving();
        let mut panel = SidePanel::default();
        panel.scroll.set(12);
        let short = panel_text(&screen_of_height(&state, &mut panel, 200, 12), 200);
        assert!(short.contains("Needs approval"), "{short}");
        assert_eq!(panel.scroll.get(), 0);
        panel.scroll.set(3);
        screen_of_height(&state, &mut panel, 200, 12);
        assert_eq!(panel.scroll.get(), 3);
    }

    #[test]
    fn approval_leads_with_decision() {
        let state = approving();
        let mut view = SidePanel::default();
        view.set_open(Section::Current, false);
        view.set_open(Section::Queue, true);
        let panel = panel_text(&screen(&state, &mut view, 200), 200);
        for expected in [
            "Needs approval",
            "Bash",
            "git push -u origin fix/timeouts",
            "command · turn #3 paused",
            "permissions ask",
            "Queue 1",
            "held until you answer",
            "1 ⏎ follow-up then open the PR",
        ] {
            assert!(panel.contains(expected), "{expected}\n{panel}");
        }
        assert!(
            row_of(&panel, "Needs approval") < row_of(&panel, "Queue"),
            "{panel}"
        );
        assert!(
            row_of(&panel, "Queue") < row_of(&panel, "Context"),
            "{panel}"
        );
        // The run is paused, not running, and the mode is stated once.
        assert!(!panel.contains("Now"), "{panel}");
        assert!(!panel.contains("steers join"), "{panel}");
        assert!(!panel.contains("restore newest"), "{panel}");
        assert_eq!(panel.matches("permissions").count(), 1, "{panel}");
    }

    fn overlay_text(state: &UiState) -> String {
        let mut panel = SidePanel::default();
        panel.observe_width(140);
        panel.toggle();
        panel.sync_files(&state.git_diff);
        let mut terminal = Terminal::new(TestBackend::new(140, 40)).unwrap();
        terminal
            .draw(|frame| {
                let area = overlay_area(frame.area());
                render(
                    frame,
                    area,
                    state,
                    &panel,
                    &Bindings::default(),
                    Palette::default(),
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let rows: Vec<String> = (0..buffer.area.height)
            .map(|y| (0..140).map(|x| buffer[(x, y)].symbol()).collect())
            .collect();
        panel_text(&rows, 140)
    }

    #[test]
    fn overlay_follows_state() {
        let panel = overlay_text(&running());
        assert!(!has_now(&panel), "{panel}");
        assert!(panel.contains("Context"), "{panel}");
        assert!(
            panel.contains("↑↓ move · Enter open · Esc return"),
            "{panel}"
        );
        let panel = overlay_text(&approving());
        assert!(
            row_of(&panel, "Needs approval") < row_of(&panel, "Queue"),
            "{panel}"
        );
        assert!(
            row_of(&panel, "Queue") < row_of(&panel, "Context"),
            "{panel}"
        );
    }

    /// The overlay open on `state` at a normal width, its files counted.
    fn overlay(state: &UiState) -> SidePanel {
        let mut panel = SidePanel::default();
        panel.observe_width(140);
        panel.toggle();
        panel.sync_files(&state.git_diff);
        paint_overlay(state, &panel);
        panel
    }

    fn paint_overlay(state: &UiState, panel: &SidePanel) {
        let mut terminal = Terminal::new(TestBackend::new(140, 40)).unwrap();
        terminal
            .draw(|frame| {
                render(
                    frame,
                    overlay_area(frame.area()),
                    state,
                    panel,
                    &Bindings::default(),
                    Palette::default(),
                )
            })
            .unwrap();
    }

    fn focus_section(panel: &mut SidePanel, state: &UiState, section: Section) {
        for _ in 0..12 {
            if panel
                .focused(state)
                .is_some_and(|cursor| cursor.section == section)
            {
                return;
            }
            panel.key(KeyCode::Tab, state);
        }
        panic!("missing section {section:?}");
    }

    #[test]
    fn tab_cycles_sections() {
        let mut state = running();
        state.context.stats.as_mut().unwrap().branch = SessionBranchSummary {
            branches: 2,
            ..Default::default()
        };
        queue(&mut state, &["steer"], &["later"]);
        let mut panel = overlay(&state);
        assert_eq!(panel.focused(&state).unwrap().section, Section::Current);
        panel.key(KeyCode::Tab, &state);
        assert_eq!(
            panel.key(KeyCode::Enter, &state),
            OverlayKey::Open(Target::Tree)
        );
        for section in [
            Section::ChangedFiles,
            Section::Queue,
            Section::Timeline,
            Section::Context,
            Section::Mcp,
            Section::Current,
            Section::Header,
        ] {
            panel.key(KeyCode::Tab, &state);
            assert_eq!(panel.focused(&state).unwrap().section, section);
        }
        panel.key(KeyCode::BackTab, &state);
        assert_eq!(panel.focused(&state).unwrap().section, Section::Current);
        panel.key(KeyCode::BackTab, &state);
        assert_eq!(panel.focused(&state).unwrap().section, Section::Mcp);
        panel.key(KeyCode::BackTab, &state);
        assert_eq!(panel.focused(&state).unwrap().section, Section::Context);
        assert_eq!(panel.key(KeyCode::Char('x'), &state), OverlayKey::Ignored);
        assert_eq!(panel.key(KeyCode::Esc, &state), OverlayKey::Close);
    }

    #[test]
    fn focus_lists_every_process() {
        let mut state = session();
        let processes: Vec<_> = (1..=8)
            .map(|n| serde_json::json!({"process_id": format!("p{n}"), "command": format!("job {n}"), "started_at_ms": 0}))
            .collect();
        backend(
            &mut state,
            crate::reducer::BackendEvent::from_projection_value(&serde_json::json!({
                "type": "rpc.state", "command_id": "get_state-1",
                "timestamp": "2026-11-15T09:00:00Z",
                "state": {
                    "provider": "fake", "auto_compaction_enabled": true,
                    "steering_mode": "one_at_a_time", "follow_up_mode": "one_at_a_time",
                    "pending_steering_count": 0, "pending_follow_up_count": 0,
                    "background_processes": processes
                }
            }))
            .unwrap(),
        );

        // The docked panel shows five and points at /ps for the rest.
        let docked = panel_text(&screen(&state, &mut SidePanel::default(), 200), 200);
        assert!(docked.contains("5  job 5"), "{docked}");
        assert!(!docked.contains("job 6"), "{docked}");
        assert!(docked.contains("+3 active · /ps"), "{docked}");

        // Focused, every process is listed and the last one can be selected.
        let mut panel = SidePanel::default();
        panel.observe_width(140);
        panel.focus_background();
        paint_overlay(&state, &panel);
        panel.key(KeyCode::End, &state);
        panel.key(KeyCode::Enter, &state);
        assert_eq!(panel.peek.as_deref(), Some("p8"));
    }

    #[test]
    fn background_focus_skips_queue() {
        let mut state = running();
        queue(&mut state, &["steer"], &[]);
        backend(
            &mut state,
            crate::reducer::BackendEvent::from_projection_value(&serde_json::json!({
                "type": "rpc.state", "command_id": "get_state-1",
                "timestamp": "2026-11-15T09:00:00Z",
                "state": {
                    "provider": "fake", "auto_compaction_enabled": true,
                    "steering_mode": "one_at_a_time", "follow_up_mode": "one_at_a_time",
                    "pending_steering_count": 1, "pending_follow_up_count": 0,
                    "background_processes": [
                        {"process_id": "server", "command": "npm run dev", "started_at_ms": 0}
                    ]
                }
            }))
            .unwrap(),
        );
        let mut panel = SidePanel::default();
        panel.observe_width(200);
        panel.set_open(Section::Running, false);
        assert_eq!(panel.take_section_change(), Some(("running", false)));
        assert_eq!(panel.peek_change(&state), None);
        assert!(!panel_text(&screen(&state, &mut panel, 200), 200).contains(""));
        let snapshot = Arc::make_mut(state.mcp.snapshot.as_mut().unwrap());
        let mut warning = snapshot.servers[1].clone();
        warning.status = McpServerStatus::Disconnected;
        snapshot.servers = vec![warning; 8];
        let dock = panel_text(&screen_of_height(&state, &mut panel, 200, 12), 200);
        assert!(
            !dock.contains("Needs attention")
                && dock.contains("Current turn")
                && dock.contains("Running"),
            "{dock}"
        );
        let tall = panel_text(&screen(&state, &mut panel, 200), 200);
        assert!(tall.contains("8 Disconnected · /mcp"), "{tall}");
        panel.focus_background();
        let visible = panel_text(&screen_of_height(&state, &mut panel, 200, 12), 200);
        assert!(visible.contains("npm run dev"), "{visible}");

        // Focus starts on the running process.
        assert_eq!(panel.focused(&state).unwrap().section, Section::Running);
        panel.key(KeyCode::Enter, &state);
        assert_eq!(panel.peek.as_deref(), Some("server"));
        panel.close_overlay();
        assert_eq!(panel.peek_change(&state), None);
        assert!(!panel.is_open(Section::Running, true));
        assert_eq!(panel.take_section_change(), None);
    }

    #[test]
    fn focus_skips_empty_sections() {
        let mut state = running();
        queue(&mut state, &["steer"], &[]);
        let mut panel = overlay(&state);
        focus_section(&mut panel, &state, Section::Queue);
        queue(&mut state, &[], &[]);
        paint_overlay(&state, &panel);
        assert_eq!(panel.focused(&state).unwrap().section, Section::Current);
        panel.key(KeyCode::Tab, &state);
        assert_eq!(
            panel.focused(&state).unwrap().section,
            Section::ChangedFiles
        );
        assert_eq!(panel.key(KeyCode::Enter, &state), OverlayKey::Moved);
        paint_overlay(&state, &panel);
        assert_eq!(panel.targets(Section::ChangedFiles, &state).len(), 1);
        panel.key(KeyCode::Right, &state);
        paint_overlay(&state, &panel);
        panel.key(KeyCode::End, &state);
        assert_eq!(
            panel.key(KeyCode::Enter, &state),
            OverlayKey::Open(Target::Diff(Some("notes.md".into())))
        );
    }

    /// The background of the middle of the panel's row that contains `text`.
    fn row_background(
        panel: &SidePanel,
        state: &UiState,
        width: u16,
        text: &str,
    ) -> Option<ratatui::style::Color> {
        let mut terminal = Terminal::new(TestBackend::new(width, 40)).unwrap();
        terminal
            .draw(|frame| {
                let area = if panel.docked() {
                    panel.split(frame.area()).1
                } else {
                    overlay_area(frame.area())
                };
                render(
                    frame,
                    area,
                    state,
                    panel,
                    &Bindings::default(),
                    Palette::default(),
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let y = (0..buffer.area.height)
            .find(|&y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .contains(text)
            })
            .unwrap_or_else(|| panic!("{text}"));
        buffer[(width - panel.docked_width(width) / 2, y)]
            .style()
            .bg
    }

    #[test]
    fn overflow_rows_take_focus() {
        let selection = Palette::default().selection().bg;
        let mut state = running();
        let follow_ups: Vec<String> = (1..=6).map(|index| format!("later {index}")).collect();
        let follow_ups: Vec<&str> = follow_ups.iter().map(String::as_str).collect();
        queue(&mut state, &[], &follow_ups);
        let mut panel = overlay(&state);
        focus_section(&mut panel, &state, Section::Queue);
        panel.key(KeyCode::Right, &state);
        paint_overlay(&state, &panel);
        // The queue's row counting the rest is the last one focus reaches.
        panel.key(KeyCode::End, &state);
        assert_eq!(
            row_background(&panel, &state, 140, "+1 more · /queue"),
            selection
        );
        assert_ne!(row_background(&panel, &state, 140, "later 5"), selection);
        panel.key(KeyCode::Up, &state);
        assert_eq!(row_background(&panel, &state, 140, "later 5"), selection);
        focus_section(&mut panel, &state, Section::Queue);
        assert_eq!(
            panel.key(KeyCode::Enter, &state),
            OverlayKey::Open(Target::Queue)
        );
    }

    #[test]
    fn overlay_marks_focus() {
        let state = session();
        let selection = Palette::default().selection().bg;
        let panel = overlay(&state);
        assert_eq!(
            row_background(&panel, &state, 140, "Changed files"),
            selection
        );
        let mut docked = SidePanel::default();
        docked.observe_width(200);
        docked.sync_files(&state.git_diff);
        assert_ne!(
            row_background(&docked, &state, 200, "Changed files"),
            selection
        );
    }

    #[test]
    fn stale_run_costs_latest_turn() {
        let priced = |nano_usd| {
            Some(crate::web_search::MessageCost {
                label: String::new(),
                nano_usd: Some(nano_usd),
                lower_bound: false,
            })
        };
        let mut state = session();
        let first = state.transcript.entries()[0].id;
        state.transcript.append_prompt("third".into());
        state
            .transcript
            .complete_message_with_cost(3, "Done.".into(), priced(500_000_000));
        state.transcript.append_prompt("fourth".into());
        state
            .transcript
            .complete_message_with_cost(4, "Done.".into(), priced(20_000_000));
        // A replaced transcript leaves the finished run's prompt id naming an older
        // entry; at idle only the latest prompt's replies count.
        state.run_progress = Some(crate::reducer::RunProgress {
            prompt: first,
            turn: 1,
            completed_output_tokens: 0,
            streaming_bytes: 0,
        });
        assert_eq!(
            crate::context_view::turn_cost(&state).as_deref(),
            Some("$0.020")
        );
        // Compacting starts no run, so the latest turn still counts.
        state.current_command = Some(crate::reducer::ActiveCommand {
            id: "compact-1".into(),
            command_type: crate::reducer::ActiveCommandType::Compact,
        });
        assert_eq!(
            crate::context_view::turn_cost(&state).as_deref(),
            Some("$0.020")
        );
    }

    #[test]
    fn steered_run_keeps_total() {
        let priced = |nano_usd| {
            Some(crate::web_search::MessageCost {
                label: String::new(),
                nano_usd: Some(nano_usd),
                lower_bound: false,
            })
        };
        let mut state = session();
        let prompt = state.transcript.append_prompt("push it".into());
        state.run_progress = Some(crate::reducer::RunProgress {
            prompt,
            turn: 3,
            completed_output_tokens: 0,
            streaming_bytes: 0,
        });
        state
            .transcript
            .complete_message_with_cost(3, "Pushing.".into(), priced(210_000_000));
        // A steer the run took in reads as a prompt of its own.
        state.transcript.append_prompt("also open the PR".into());
        state
            .transcript
            .complete_message_with_cost(4, "Opened.".into(), priced(100_000_000));
        backend(
            &mut state,
            crate::reducer::BackendEvent::RunCompleted(crate::transcript::RunTotals {
                outcome: "completed".into(),
                duration_ms: Some(9_000),
                tool_calls: 2,
                ..Default::default()
            }),
        );
        let cost = |state: &UiState| crate::context_view::turn_cost(state);
        assert_eq!(cost(&state).as_deref(), Some("$0.310"));
        // A history sync replaces the transcript; the run keeps its total.
        state.transcript = Default::default();
        assert_eq!(cost(&state).as_deref(), Some("$0.310"));
    }

    #[test]
    fn turn_cost_marks_floors() {
        let cost = |nano_usd, lower_bound| crate::web_search::MessageCost {
            label: String::new(),
            nano_usd,
            lower_bound,
        };
        let mut state = session();
        let turn = |state: &UiState| crate::context_view::turn_cost(state);
        assert_eq!(turn(&state), None);
        state.transcript.append_prompt("price it".into());
        state.transcript.complete_message_with_cost(
            3,
            "Reading.".into(),
            Some(cost(Some(210_000_000), false)),
        );
        state.transcript.complete_message_with_cost(
            4,
            "Done.".into(),
            Some(cost(Some(100_000_000), false)),
        );
        assert_eq!(turn(&state).as_deref(), Some("$0.310"));
        let panel = panel_text(&screen(&state, &mut SidePanel::default(), 200), 200);
        assert!(
            !panel.contains("this turn"),
            "cost details stay behind Breakdown"
        );

        // An unpriced reply or a web search leaves only a floor.
        state
            .transcript
            .complete_message_with_cost(5, "Searched.".into(), Some(cost(None, false)));
        assert_eq!(turn(&state).as_deref(), Some("≥$0.310"));
    }

    #[test]
    fn visibility_reports_once() {
        let mut panel = SidePanel::default();
        panel.observe_width(200);
        assert_eq!(panel.take_visibility_change(), Some(true));
        assert_eq!(panel.take_visibility_change(), None);
        panel.toggle();
        assert_eq!(panel.take_visibility_change(), Some(false));
        // Narrowing leaves the panel hidden until Ctrl+P opens the overlay.
        panel.observe_width(100);
        assert_eq!(panel.take_visibility_change(), None);
        panel.toggle();
        assert!(panel.overlay_open());
        assert_eq!(panel.take_visibility_change(), Some(true));
    }

    #[test]
    fn context_legend_shows_top_four_sources_and_stacks_narrowly() {
        let mut state = with_split(session());
        state.context.stats.as_mut().unwrap().context_breakdown = Some(ContextBreakdown {
            sources: vec![
                ContextSourceUsage {
                    source: ContextSource::Messages,
                    tokens: 148_000,
                    count: None,
                    children: Vec::new(),
                },
                ContextSourceUsage {
                    source: ContextSource::BuiltInTools,
                    tokens: 46_000,
                    count: None,
                    children: Vec::new(),
                },
                ContextSourceUsage {
                    source: ContextSource::SystemPrompt,
                    tokens: 28_000,
                    count: None,
                    children: Vec::new(),
                },
                ContextSourceUsage {
                    source: ContextSource::McpTools,
                    tokens: 12_000,
                    count: None,
                    children: Vec::new(),
                },
                ContextSourceUsage {
                    source: ContextSource::Skills,
                    tokens: 1_500,
                    count: None,
                    children: Vec::new(),
                },
            ],
            scaled: false,
            turns: Vec::new(),
            largest: Vec::new(),
        });
        let wide = panel_text(&screen(&state, &mut expanded_context(), 200), 200);
        for expected in [
            "■ messages",
            "148K",
            "■ tools",
            "46K",
            "■ system",
            "28K",
            "■ mcp",
            "12K",
        ] {
            assert!(wide.contains(expected), "{expected}\n{wide}");
        }
        assert!(!wide.contains("■ skills"), "{wide}");

        // Narrow overlays (< 36 cols inner) stack one legend entry per row without panicking.
        let mut narrow_panel = expanded_context();
        narrow_panel.observe_width(34);
        narrow_panel.focus();
        let mut terminal = Terminal::new(TestBackend::new(34, 30)).unwrap();
        terminal
            .draw(|frame| {
                render_panel(
                    frame,
                    frame.area(),
                    &state,
                    &narrow_panel,
                    &Bindings::default(),
                    Palette::default(),
                    true,
                    false,
                )
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        let narrow_text: String = (0..30)
            .map(|y| (0..34).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(narrow_text.contains("■ messages"), "{narrow_text}");
    }

    #[test]
    fn changed_files_sanitizes_tail_clips_and_overflows() {
        let mut state = session();
        let mut list = (1..=6)
            .map(|idx| {
                file(
                    &format!("crates/very/deeply/nested/module_{idx}/implementation_file.rs"),
                    "modified",
                    "old\n",
                    "old\nadded\n",
                )
            })
            .collect::<Vec<_>>();
        list[0].path = "src/\x1b[31mevil\x07/long_nested_module/target_name.rs".into();
        state.git_diff.snapshot = Some(changes(list));

        let panel_txt = panel_text(&screen(&state, &mut SidePanel::default(), 200), 200);
        assert!(
            panel_txt.contains("6 · +6 −0") && panel_txt.contains("Changed files"),
            "{panel_txt}"
        );
        assert!(panel_txt.contains("+1 more · /diff"), "{panel_txt}");
        assert!(panel_txt.contains("target_name.rs"), "{panel_txt}");
        assert!(!panel_txt.contains('\x1b'), "{panel_txt}");
        assert!(!panel_txt.contains("module_6"), "{panel_txt}");

        let mut panel = overlay(&state);
        focus_section(&mut panel, &state, Section::ChangedFiles);
        panel.key(KeyCode::Down, &state);
        assert_eq!(
            panel.key(KeyCode::Enter, &state),
            OverlayKey::Open(Target::Diff(Some(
                "src/\x1b[31mevil\x07/long_nested_module/target_name.rs".into()
            )))
        );
        panel.key(KeyCode::End, &state);
        assert_eq!(
            panel.key(KeyCode::Enter, &state),
            OverlayKey::Open(Target::Diff(None))
        );
    }

    #[test]
    fn recent_turns_list_newest_first_with_jump_and_timeline_targets() {
        let mut state = session();
        let second_prompt = state
            .transcript
            .entries()
            .iter()
            .rfind(|entry| entry.role == TranscriptRole::User)
            .unwrap()
            .id;
        state.transcript.append_prompt("third \x1b[31mturn".into());
        let _ = state.transcript.start_message(3);
        let _ = state.transcript.complete_message(3, "Done.".into());

        let text = panel_text(&screen(&state, &mut SidePanel::default(), 200), 200);
        assert!(
            text.lines()
                .any(|line| line.contains("Recent turns") && line.ends_with('3')),
            "{text}"
        );
        assert!(text.contains("t timeline"), "{text}");
        assert!(!text.contains('\x1b'), "{text}");
        assert!(
            row_of(&text, "#3 third") < row_of(&text, "#2 add a read timeout"),
            "{text}"
        );

        let mut panel = overlay(&state);
        focus_section(&mut panel, &state, Section::Timeline);
        panel.key(KeyCode::End, &state);
        assert_eq!(panel.key(KeyCode::Enter, &state), OverlayKey::Moved);
        assert!(panel.timeline_active());

        let mut panel = overlay(&state);
        focus_section(&mut panel, &state, Section::Timeline);
        panel.key(KeyCode::Down, &state);
        panel.key(KeyCode::Down, &state);
        assert_eq!(
            panel.key(KeyCode::Enter, &state),
            OverlayKey::Open(Target::Turn(second_prompt))
        );
    }

    #[test]
    fn inventory_reflects_skill_warnings() {
        let mut state = reading_session();
        Arc::make_mut(state.skills.snapshot.as_mut().unwrap()).diagnostics =
            vec![wisp_protocol::events::SkillDiagnostic {
                code: "symlink".into(),
                severity: wisp_protocol::events::SkillDiagnosticSeverity::Error,
                source: wisp_protocol::events::SkillSource::UserAgents,
                path: Some("/home/.agents/skills/tb".into()),
                message: "symlink".into(),
            }];
        let text = panel_text(&screen(&state, &mut SidePanel::default(), 200), 200);
        assert!(text.contains("3 ⚠ 1"), "{text}");
        assert!(
            text.lines()
                .any(|line| line.contains("Skills") && line.contains("⚠ 1")),
            "{text}"
        );

        let mut open_panel = SidePanel::default();
        open_panel.set_open(Section::Skills, true);
        for narrow_width in [5, 6] {
            let mut narrow_rows = PanelRows::new(Palette::default());
            inventory::inventory_section(
                &mut narrow_rows,
                &state,
                &open_panel,
                narrow_width,
                Palette::default(),
            );
            assert!(narrow_rows.lines.is_empty(), "width={narrow_width}");
            assert!(narrow_rows.actions.is_empty(), "width={narrow_width}");
        }
    }

    #[test]
    fn changed_files_show_distinct_wire_status_badges_and_grapheme_safe_tail_clipping() {
        let mut state = running();
        state.git_diff.snapshot = Some(changes(vec![
            file("new.rs", "added", "", "a\n"),
            file("old.rs", "deleted", "a\n", ""),
            file("notes.md", "untracked", "", "b\n"),
            file("long/dir/re\u{0301}sume.rs", "modified", "x\n", "y\n"),
        ]));
        let text = panel_text(&screen(&state, &mut SidePanel::default(), 200), 200);
        assert!(text.contains("A new.rs"), "{text}");
        assert!(text.contains("D old.rs"), "{text}");
        assert!(text.contains("? notes.md"), "{text}");

        // Narrow clip that runs out of budget right before a decomposed `e\u{0301}` cluster
        // never emits an orphaned combining mark attached to the ellipsis (`…\u{0301}...`).
        let clipped = reading::clip_path_tail("long/re\u{0301}sume.rs", 8);
        assert!(!clipped.starts_with("…\u{0301}"), "{clipped:?}");
        assert!(unicode_width::UnicodeWidthStr::width(clipped.as_str()) <= 8);
    }

    #[test]
    fn streaming_plain_text_turn_reports_running_in_turns() {
        let mut state = UiState::new("fake".into(), None, None);
        state.transcript.append_prompt("streaming question".into());
        let _ = state.transcript.start_message(1);
        let _ = state.transcript.append_message_delta(1, "partial answer");

        let text = panel_text(&screen(&state, &mut SidePanel::default(), 200), 200);
        assert!(
            text.lines()
                .any(|line| line.contains("Recent turns") && line.ends_with('1')),
            "{text}"
        );
        assert!(text.contains("#1 streaming question"), "{text}");
        assert!(text.contains("running"), "{text}");
    }

    #[test]
    fn tall_viewport_expands_peek_well() {
        let mut state = running();
        backend(
            &mut state,
            crate::reducer::BackendEvent::from_projection_value(&serde_json::json!({
                "type": "rpc.state", "command_id": "get_state-1",
                "timestamp": "2026-11-15T09:00:00Z",
                "state": {
                    "provider": "fake", "auto_compaction_enabled": true,
                    "steering_mode": "one_at_a_time", "follow_up_mode": "one_at_a_time",
                    "pending_steering_count": 0, "pending_follow_up_count": 0,
                    "background_processes": [
                        {"process_id": "server", "command": "cargo watch -x test", "started_at_ms": 0}
                    ]
                }
            }))
            .unwrap(),
        );
        let effects = crate::reducer::reduce(
            &mut state,
            crate::reducer::UiAction::PeekProcess(Some("server".into())),
            &mut Ids,
        )
        .unwrap();
        let command_id = effects
            .into_iter()
            .find_map(|effect| match effect {
                crate::reducer::UiEffect::SendCommand(command) => {
                    let value = serde_json::to_value(&command).ok()?;
                    value["id"].as_str().map(str::to_owned)
                }
                _ => None,
            })
            .expect("get_process_output command");
        let output: String = (0..18).map(|i| format!("output-row-{i:02}\n")).collect();
        backend(
            &mut state,
            crate::reducer::BackendEvent::from_projection_value(&serde_json::json!({
                "type": "rpc.process_output", "command_id": command_id,
                "timestamp": "2026-11-15T09:00:01Z",
                "process": {
                    "process_id": "server", "command": "cargo watch -x test",
                    "state": "running", "exit_code": null,
                    "started_at_ms": 0, "ended_at_ms": null,
                    "stopped_by_user": false, "notify": false
                },
                "chunks": [{"stream": "stdout", "text": output}],
                "omitted_bytes": 0
            }))
            .unwrap(),
        );

        let mut panel = SidePanel::default();
        panel.observe_width(200);
        panel.set_verbosity(Verbosity::Medium);
        panel.peek_change(&state);
        assert_eq!(panel.peek.as_deref(), Some("server"));
        let short = panel_text(&screen_of_height(&state, &mut panel, 200, 16), 200);
        let tall = panel_text(&screen_of_height(&state, &mut panel, 200, 50), 200);
        let short_count = (0..18)
            .filter(|i| short.contains(&format!("output-row-{i:02}")))
            .count();
        let tall_count = (0..18)
            .filter(|i| tall.contains(&format!("output-row-{i:02}")))
            .count();
        assert_eq!(short_count, usize::from(peek::MIN_PEEK_LINES), "{short}");
        assert_eq!(tall_count, usize::from(peek::MAX_PEEK_LINES), "{tall}");
        assert!(tall.contains("↗ Expand output"), "{tall}");
        // Recessed peek well uses palette.background instead of palette.surface.
        assert_eq!(
            row_background(&panel, &state, 200, "output-row-17"),
            Some(Palette::default().background)
        );
    }

    #[test]
    fn file_rows_stay_stable() {
        let mut state = with_split(running());
        state.current_command = Some(crate::reducer::ActiveCommand {
            id: "prompt-1".into(),
            command_type: crate::reducer::ActiveCommandType::Prompt,
        });
        state.git_diff.snapshot = Some(changes(vec![
            file("a.rs", "modified", "1\n", "2\n"),
            file("b.rs", "modified", "1\n", "2\n"),
            file("c.rs", "modified", "1\n", "2\n"),
            file("d.rs", "modified", "1\n", "2\n"),
        ]));
        backend(
            &mut state,
            crate::reducer::BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.call",
                "call_id": "sub-1",
                "name": "spawn_agent",
                "arguments": {"task": "audit side panel"}
            }))
            .unwrap(),
        );
        assert!(state.transcript.observe_script_call(
            &crate::tool_cards::bounded_identity("sub-1"),
            |script| {
                let mut changed =
                    script.call_started("nested-1", "read", serde_json::json!({"path": "a.rs"}));
                changed |= script.call_ended(crate::script_card::ScriptCall {
                    call_id: "nested-1".into(),
                    tool: "read".into(),
                    arguments: serde_json::json!({"path": "a.rs"}),
                    state: crate::script_card::ScriptCallState::Done,
                    failure_code: None,
                    auto_approved: false,
                    approval_note: None,
                    error: None,
                    duration_ms: Some(400),
                });
                changed |= script.call_started(
                    "nested-2",
                    "grep",
                    serde_json::json!({"pattern": "PEEK_LINES"}),
                );
                changed
            }
        ));

        let active = panel_text(&screen(&state, &mut SidePanel::default(), 200), 200);
        assert!(active.contains("2 calls"), "{active}");
        assert!(!active.contains("Read a.rs"), "{active}");
        assert!(
            !active.contains("Searching text for “PEEK_LINES”"),
            "{active}"
        );
        assert!(!active.contains("■ messages"), "{active}");
        assert!(active.contains("c.rs"), "{active}");
        assert!(active.contains("d.rs"), "{active}");
        assert!(!active.contains("+1 more · /diff"), "{active}");

        // Completion leaves manual disclosures and the file limit unchanged.
        backend(
            &mut state,
            crate::reducer::BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.result",
                "call_id": "sub-1",
                "name": "spawn_agent",
                "output": "done",
                "is_error": false
            }))
            .unwrap(),
        );
        let idle = panel_text(&screen(&state, &mut SidePanel::default(), 200), 200);
        assert!(!idle.contains("■ messages"), "{idle}");
        assert!(idle.contains("d.rs"), "{idle}");
    }

    #[test]
    fn rocket_uses_secondary_color() {
        let mut state = running();
        state
            .transcript
            .observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: "sub-1".into(),
                name: "spawn_agent".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: serde_json::json!({"task": "check accent dot"}),
            });
        let palette = Palette::default();
        let mut panel = SidePanel::default();
        panel.observe_width(200);
        let mut terminal = Terminal::new(TestBackend::new(200, 40)).unwrap();
        terminal
            .draw(|frame| {
                let area = panel.split(frame.area()).1;
                render(frame, area, &state, &panel, &Bindings::default(), palette);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let y = (0..40)
            .find(|&y| {
                (0..200)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .contains("check accent dot")
            })
            .expect("subagent row");
        let rocket_x = (0..200)
            .find(|&x| buffer[(x, y)].symbol() == "")
            .expect("subagent rocket");
        assert_eq!(buffer[(rocket_x, y)].fg, palette.secondary);
        assert_ne!(palette.accent, palette.secondary);
    }

    #[test]
    fn slide_transition_keeps_transcript_unwrapped_and_completes() {
        let state = session();
        let start = Instant::now();
        let mut panel = SidePanel::default();
        panel.observe_width(200);
        let full_width = panel.current_docked_width();
        panel.toggle();
        panel.start_slide(SlideDirection::Closing, full_width, start);
        assert!(panel.slide_active());
        assert!(!panel.visible());

        // Mid-slide at half duration: visible width shrinks, border `│` appears, and
        // the settled transcript on the left keeps its cells intact.
        assert!(panel.advance_slide(start + SLIDE_DURATION / 2));
        let (_, _, visible_width) = panel.slide_geometry(200).expect("mid-slide geometry");
        assert!(visible_width > 0 && visible_width < full_width);

        let mut terminal = Terminal::new(TestBackend::new(200, 30)).unwrap();
        terminal
            .draw(|frame| {
                let area = frame.area();
                let buf = frame.buffer_mut();
                for x in 0..area.width {
                    buf[(x, 5)].set_symbol("T");
                }
                render_sliding_panel(
                    frame,
                    area,
                    full_width,
                    visible_width,
                    SlideDirection::Closing,
                    &state,
                    &panel,
                    &Bindings::default(),
                    Palette::default(),
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let seam_x = 200 - visible_width;
        assert_eq!(buffer[(seam_x - 1, 5)].symbol(), "T");
        assert_eq!(buffer[(seam_x, 5)].symbol(), "│");
        assert_eq!(buffer[(seam_x + 1, 5)].bg, Palette::default().surface);

        // Resizing cancels an active slide cleanly.
        panel.observe_width(180);
        assert!(!panel.slide_active());

        // Completing past SLIDE_DURATION clears the slide.
        panel.start_slide(SlideDirection::Closing, full_width, start);
        assert!(panel.advance_slide(start + SLIDE_DURATION));
        assert!(!panel.slide_active());
    }

    #[test]
    fn telemetry_adapts_to_width() {
        let mut state = session();
        {
            let stats = state.context.stats.as_mut().unwrap();
            stats.usage = SessionTokenUsage {
                input_tokens: 168_000,
                output_tokens: 4_000,
                total_tokens: 172_000,
                cache_read_input_tokens: Some(142_000),
                cache_write_input_tokens: Some(0),
            };
            stats.cache_summary = Some(wisp_protocol::events::SessionCacheSummary {
                cache_read_tokens: 142_000,
                non_cached_input_tokens: 26_000,
            });
        }
        let mut totals = crate::transcript::RunTotals::finished(2_000, 1);
        totals.output_tokens = Some(100);
        totals.model_ms = Some(2_000);
        state.transcript.attach_run_summary(totals);

        // Wide docked panel renders `Speed` and `Cache` on the same row band.
        let mut wide_panel = expanded_context();
        wide_panel.dragged_width = Some(70);
        let wide_rows = screen(&state, &mut wide_panel, 200);
        let wide = wide_rows
            .iter()
            .map(|row| row.chars().skip(130).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            wide.lines()
                .any(|line| line.contains("Speed") && line.contains("Cache")),
            "{wide}"
        );
        assert!(wide.contains("50.0 tok/s"), "{wide}");
        assert!(wide.contains("84.5% hit"), "{wide}");
        assert!(wide.contains("read 142K"), "{wide}");
        assert!(wide.contains("new 26K"), "{wide}");

        // Narrow overlay (< 40 inner cols) stacks `Speed` above `Cache` on separate lines.
        let mut narrow_panel = expanded_context();
        narrow_panel.observe_width(90);
        narrow_panel.toggle();
        narrow_panel.sync_files(&state.git_diff);
        let mut narrow_term = Terminal::new(TestBackend::new(90, 40)).unwrap();
        narrow_term
            .draw(|frame| {
                render(
                    frame,
                    overlay_area(frame.area()),
                    &state,
                    &narrow_panel,
                    &Bindings::default(),
                    Palette::default(),
                )
            })
            .unwrap();
        let narrow_buf = narrow_term.backend().buffer();
        let start = usize::from(90 - DETAIL_WIDTH);
        let narrow = (0..40)
            .map(|y| {
                (start..90)
                    .map(|x| narrow_buf[(x as u16, y as u16)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n");
        let speed_idx = narrow
            .lines()
            .position(|line| line.contains("Speed") && line.contains("50.0 tok/s"))
            .expect("stacked Speed row");
        let cache_idx = narrow
            .lines()
            .position(|line| line.contains("Cache") && line.contains("84.5% hit"))
            .expect("stacked Cache row");
        assert!(speed_idx < cache_idx, "{narrow}");
        assert!(!narrow.lines().nth(speed_idx).unwrap().contains("Cache"));

        // The expanded cards stay available during a run.
        state
            .transcript
            .observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: "sub-1".into(),
                name: "spawn_agent".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: serde_json::json!({"task": "check compact telemetry"}),
            });
        let running = panel_text(&screen(&state, &mut expanded_context(), 200), 200);
        assert!(
            running.contains("84.5% hit") && running.contains("50.0 tok/s"),
            "{running}"
        );
        assert!(running.contains("read 142K"), "{running}");
    }

    #[test]
    fn dragged_width_queues_persistence_only_on_release_and_reset() {
        const DRAG: MouseEventKind = MouseEventKind::Drag(crossterm::event::MouseButton::Left);
        const RELEASE: MouseEventKind = MouseEventKind::Up(crossterm::event::MouseButton::Left);

        let now = Instant::now();
        let mut panel = SidePanel::with_preferences(Some(60), Default::default());
        panel.observe_width(200);
        assert_eq!(panel.docked_width(200), 60);
        assert_eq!(panel.take_width_to_persist(), None);

        // Drag move updates layout immediately but waits until mouse release to persist.
        panel.press_border(now, 0);
        assert!(panel.continue_resize(DRAG, 130, now));
        assert_eq!(panel.docked_width(200), 70);
        assert_eq!(panel.take_width_to_persist(), None);
        assert!(panel.continue_resize(RELEASE, 130, now));
        assert_eq!(panel.take_width_to_persist(), Some(Some(70)));

        // Double-click reset clears dragged width and queues `Some(None)`.
        panel.press_border(now + Duration::from_secs(1), 0);
        panel.continue_resize(RELEASE, 130, now + Duration::from_secs(1));
        assert_eq!(panel.take_width_to_persist(), None);
        panel.press_border(now + Duration::from_secs(1) + Duration::from_millis(100), 0);
        assert_eq!(panel.docked_width(200), PANEL_WIDTH);
        assert_eq!(panel.take_width_to_persist(), Some(None));
    }
}
