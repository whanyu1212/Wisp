//! Bounded styled projection and viewport navigation for transcripts.

mod action;
mod activity;
use activity::ActivityCounts;
mod diagnostics;
mod groups;
mod summary;
mod turns;
pub(crate) use action::{ActionFamily, ActionMark};
pub(crate) use groups::{CardGroup, CardGroups};

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque, hash_map::Entry};
use std::sync::Arc;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::markdown::{
    IncrementalMarkdownState, MarkdownDocument, MarkdownWork, SourceAffinity, TranscriptSpan,
    TranscriptSpanStyle,
};
use crate::tool_cards::{ActionKind, ProcessDisplayState, ToolStatus};
use crate::tool_detail::{
    DetailAvailability, DetailPresentationKind, DetailRow, DetailRowKind, ToolDetailPresentation,
};
use crate::transcript::{
    Transcript, TranscriptEntry, TranscriptEntryId, TranscriptEntryKind, TranscriptEntryState,
    TranscriptRole,
};

const CACHE_MAX_ROWS: usize = 4_096;
const CACHE_MAX_BYTES: usize = 2 * 1024 * 1024;
const MARKDOWN_CACHE_MAX_ENTRIES: usize = 128;
const MARKDOWN_CACHE_MAX_BYTES: usize = 2 * 1024 * 1024;
const CARD_CACHE_MAX_ENTRIES: usize = 128;
const CARD_CACHE_MAX_BYTES: usize = 1024 * 1024;
const MARKDOWN_SOURCE_MAX_BYTES: usize = 64 * 1024;
#[cfg(test)]
const ENTRY_PRESENTATION_CHUNK_BYTES: usize = 4 * 1024;
const OVERSCAN_ROWS: usize = 8;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum RowPosition {
    /// Completed activity above the first visible child, independent of its own folds.
    TurnActivity,
    Header,
    /// Exploration beginning at the same card as its enclosing activity.
    Subgroup,
    /// The speaker row when thoughts or web searches occupy the entry's `Header`.
    ReplyLabel,
    ThoughtContent(usize),
    /// The tool row of the reply's web search at this index into
    /// `TranscriptEntry::searches`. It sits after any thought and before the reply text.
    Evidence(usize),
    Content(usize),
    Markdown(MarkdownPosition),
    Card(CardPosition),
    /// Row `row` of image thumbnail `index` rendered beneath the entry's text or card.
    Image {
        index: u8,
        row: u16,
    },
    Spacer,
    /// Separation before the next prompt. Its own `Header` supplies the top padding.
    UserLeadIn,
    /// A plain gap below a prompt's highlighted surface, before the reply or card that follows.
    /// The prompt owns it, after its `Spacer`, which is the surface's bottom padding.
    UserLeadOut,
    /// The run's totals. The turn's last entry owns it, after its
    /// body and before its `Spacer`.
    RunSummary,
    /// The divider for a move to another folder after this entry, after its `RunSummary`
    /// and before its `Spacer`.
    DirectoryChange,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum CardSection {
    Action,
    Metadata,
    Detail,
    Omission,
    /// A closing note after the detail, such as a shell's exit status.
    Footer,
    /// The primary diagnostic of a collapsed command that failed.
    ErrorPeek,
    /// Additional retained context, indexed from the primary diagnostic.
    ErrorContext(usize),
    /// How many more lines that command printed, and how to show them.
    ErrorPeekHint,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct CardPosition {
    pub section: CardSection,
    pub absolute_byte_offset: usize,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct MarkdownPosition {
    pub source_offset: usize,
    pub output_offset: usize,
    /// Offset in a synthetic gap after the block ending at `source_offset`.
    /// Gap rows have no source byte, so source affinity alone cannot restore them.
    pub block_gap_offset: Option<u8>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct RowAnchor {
    pub entry_id: TranscriptEntryId,
    pub position: RowPosition,
}

/// Groups and their first member share an entry ID but have independent controls;
/// messages, their code blocks, and turn change summaries are addressed independently too.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum BrowseTarget {
    Turn(TranscriptEntryId),
    Entry(TranscriptEntryId),
    Group(TranscriptEntryId),
    Subgroup(TranscriptEntryId),
    Output(TranscriptEntryId),
    Message(TranscriptEntryId),
    CodeBlock {
        entry_id: TranscriptEntryId,
        source_start: usize,
    },
    RunSummary(TranscriptEntryId),
}

impl BrowseTarget {
    pub fn entry_id(self) -> TranscriptEntryId {
        match self {
            Self::Entry(id)
            | Self::Turn(id)
            | Self::Group(id)
            | Self::Subgroup(id)
            | Self::Output(id)
            | Self::Message(id)
            | Self::CodeBlock { entry_id: id, .. }
            | Self::RunSummary(id) => id,
        }
    }

    pub fn for_row(row: &TranscriptRow) -> Self {
        if row.anchor.position == RowPosition::TurnActivity {
            Self::Turn(row.anchor.entry_id)
        } else if row.kind == TranscriptRowKind::CardGroup && row.group_gutter != RowGutter::None {
            Self::Subgroup(row.anchor.entry_id)
        } else if row.kind == TranscriptRowKind::CardGroup {
            Self::Group(row.anchor.entry_id)
        } else if row.kind == TranscriptRowKind::CardOmission && row.fold_arrow.is_some() {
            Self::Output(row.anchor.entry_id)
        } else {
            Self::Entry(row.anchor.entry_id)
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TranscriptRowKind {
    Header,
    Content,
    Placeholder,
    Thought,
    /// A web search the reply's provider ran, drawn like a tool's action row above the
    /// reply text. It does not fold.
    Evidence,
    CardAction,
    CardGroup,
    CardDetail,
    CardOmission,
    /// One row of an image thumbnail (or the 1-row separator between thumbnails).
    Image,
    Spacer,
    /// The muted totals that end a finished turn.
    RunSummary,
    /// The muted divider naming the folder the session moved to.
    DirectoryChange,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum TranscriptRowTone {
    Default,
    User,
    Assistant,
    Muted,
    Action(ActionFamily, ActionMark),
    Success,
    Warning,
    Error,
    DiffAddition,
    DiffDeletion,
    DiffMore,
    /// A row of a framed block, such as a diff preview's unchanged line or shell
    /// output, on the block's surface.
    Surface,
    /// A framed block's muted note, such as a diff's "more changed lines" row or a
    /// shell's `exit 0`, on the same surface.
    SurfaceNote,
}

/// The result connector that opens the first row under a card's action line.
pub(crate) const RESULT_CONNECTOR: &str = "└ ";
/// What later rows under a card start with, so they align under the connector.
pub(crate) const RESULT_INDENT: &str = "  ";
/// How much of a thought's first line its summary reads: more than any row shows.
const THOUGHT_SUMMARY_MAX_CHARS: usize = 512;
/// The action columns a card must keep before its row also reserves a fold hint.
const ACTION_COLUMNS_BESIDE_HINT: usize = 24;

/// Columns kept clear between a row's text and its right-aligned trailing text.
const TRAILING_GAP: usize = 2;

/// What the selected row says Right or Left, or a click, would do. Browse marks its
/// selection only with this hint, so the row otherwise looks like any other.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FoldHint {
    #[default]
    None,
    /// Right shows hidden rows or the full action line.
    Expand,
    /// Short hints leave room for a command and its exit code.
    More,
    ClickMore,
    /// Left folds the row back.
    Collapse,
    /// `Expand`, worded for a terminal where a click also folds rows.
    ClickExpand,
    /// `Collapse`, worded for a terminal where a click also folds rows.
    ClickCollapse,
    /// Enter opens `/diff` filtered to this turn's edits.
    TurnDiff,
    /// `TurnDiff`, worded for a terminal where a click also opens the turn's diff.
    ClickTurnDiff,
}

impl FoldHint {
    pub fn text(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Expand => Some(" (→ to expand)"),
            Self::More => Some(" →"),
            Self::ClickMore => Some(" (click)"),
            Self::Collapse => Some(" (← to collapse)"),
            Self::ClickExpand => Some(" (click to expand)"),
            Self::ClickCollapse => Some(" (click to collapse)"),
            Self::TurnDiff => Some(" (Enter for diff)"),
            Self::ClickTurnDiff => Some(" (click for diff)"),
        }
    }

    fn width(self) -> usize {
        self.text().map_or(0, UnicodeWidthStr::width)
    }
}

/// A muted gutter the renderer paints before a card's detail or omission row.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RowGutter {
    #[default]
    None,
    /// `RESULT_CONNECTOR`, on the first row under the action line.
    Connector,
    /// `RESULT_INDENT`, on every later detail or omission row.
    Indent,
    NestedConnector,
    NestedIndent,
    Disclosure {
        expanded: bool,
    },
}

impl RowGutter {
    fn remaining_width(self, width: usize) -> usize {
        match self {
            Self::None => width,
            Self::Connector | Self::Indent | Self::Disclosure { .. } => result_width(width),
            Self::NestedConnector | Self::NestedIndent => result_width(result_width(width)),
        }
    }
}

/// Metadata describing one row slice of an image thumbnail for post-overlay rendering.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImageRowSpec {
    pub(crate) key: crate::terminal_images::ImageCacheKey,
    pub index: u8,
    pub image_row: u16,
    pub total_rows: u16,
    pub cols: u16,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TranscriptRow {
    pub anchor: RowAnchor,
    pub role: TranscriptRole,
    pub kind: TranscriptRowKind,
    pub tone: TranscriptRowTone,
    pub spans: Vec<TranscriptSpan>,
    /// The projection reserves the gutter's and the hint's columns when it wraps the
    /// row, so `spans` and anchors still address only source text.
    pub gutter: RowGutter,
    /// Hangs a member of an open group under the group's line: `└ ` on the first
    /// member's action row, an indent on every other row of a member. It sits before
    /// `gutter`, and the projection reserves its columns the same way.
    pub group_gutter: RowGutter,
    /// What Right or Left would do to this row. A card's action row reserves the
    /// hint's columns whether or not it is selected, so moving the selection never
    /// rewraps a row; the renderer shows the hint only on the selected row.
    pub fold_hint: FoldHint,
    /// A foldable thought or output row's `▸`/`▾`, drawn over a blank column so copied
    /// text keeps a plain space and source offsets stay put. Tool and group lines have
    /// none: their verb gap is a single space.
    pub fold_arrow: Option<FoldArrow>,
    /// Muted text after the row's own, such as how long a call ran. The projection
    /// reserves its columns beside `spans`; it is not part of the copied text.
    pub trailing: Option<String>,
    /// A call still in progress keeps the trailing columns for a live timer, which
    /// the renderer paints each frame so the cached row never goes stale.
    pub live_timer: bool,
    /// Image slice rendered on this row (`None` for text, gap, and non-image rows).
    pub image: Option<ImageRowSpec>,
}

/// Columns a live timer keeps, enough for `59m 59s`.
pub(crate) const LIVE_TIMER_COLUMNS: usize = 7;

/// Where a foldable row draws its arrow, in columns from the start of its text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FoldArrow {
    pub column: u16,
    pub expanded: bool,
}

impl FoldArrow {
    pub fn symbol(self) -> &'static str {
        if self.expanded { "▾" } else { "▸" }
    }
}

/// Separates a thought row's label from its summary. The middle column holds its fold
/// arrow, so the summary starts in the same column whether or not the row folds.
pub(crate) const LABEL_GAP: &str = "   ";

/// Separates an action row's verb from what it acted on, as in `Ran cargo test`.
const ACTION_GAP: &str = " ";

/// The word that opens a background process's action line.
const PROCESS_LABEL: &str = "Background";

impl TranscriptRow {
    pub(crate) fn plain_text(&self) -> String {
        self.spans.iter().map(|span| span.text.as_str()).collect()
    }

    fn retained_bytes(&self) -> usize {
        self.spans
            .iter()
            .map(|span| span.text.len())
            .sum::<usize>()
            .saturating_add(
                self.spans
                    .len()
                    .saturating_mul(std::mem::size_of::<TranscriptSpan>()),
            )
            .saturating_add(self.trailing.as_ref().map_or(0, String::len))
            .saturating_add(self.image.as_ref().map_or(0, |spec| {
                std::mem::size_of::<ImageRowSpec>().saturating_add(spec.key.0.len())
            }))
    }

    /// Splits `lead` off the start of a single-span row into a span of its own, which it
    /// returns so the caller can style it apart from the rest. Returns `None`, leaving the
    /// row alone, when the row does not start with `lead`.
    fn split_lead(&mut self, lead: &str) -> Option<&mut TranscriptSpan> {
        let first = self
            .spans
            .first_mut()
            .filter(|first| first.text.starts_with(lead))?;
        let rest = first.text.split_off(lead.len());
        if !rest.is_empty() {
            let mut tail = first.clone();
            tail.text = rest;
            tail.affinity.source_offset = first.affinity.source_offset + lead.len();
            first.affinity.source_end = tail.affinity.source_offset;
            self.spans.insert(1, tail);
        }
        self.spans.first_mut()
    }

    /// The prompt header is its top padding. Keep its anchor for navigation and pinning.
    pub(crate) fn speaker(anchor: RowAnchor, role: TranscriptRole) -> Self {
        let label = match role {
            TranscriptRole::User => "",
            TranscriptRole::Assistant => "✦ Wisp",
            TranscriptRole::Tool => unreachable!("cards use card action rows"),
        };
        Self::plain(anchor, role, TranscriptRowKind::Header, label.into(), 0)
    }

    fn plain(
        anchor: RowAnchor,
        role: TranscriptRole,
        kind: TranscriptRowKind,
        text: String,
        source_offset: usize,
    ) -> Self {
        let spans = if text.is_empty() {
            Vec::new()
        } else {
            let source_end = source_offset.saturating_add(text.len());
            vec![TranscriptSpan {
                link: None,
                text,
                style: TranscriptSpanStyle::default(),
                affinity: SourceAffinity {
                    source_offset,
                    source_end,
                    output_offset: 0,
                },
            }]
        };
        Self {
            anchor,
            role,
            kind,
            tone: default_row_tone(role, kind),
            spans,
            gutter: RowGutter::None,
            group_gutter: RowGutter::None,
            fold_hint: FoldHint::None,
            fold_arrow: None,
            trailing: None,
            live_timer: false,
            image: None,
        }
    }
}

fn default_row_tone(role: TranscriptRole, kind: TranscriptRowKind) -> TranscriptRowTone {
    match kind {
        TranscriptRowKind::Placeholder
        | TranscriptRowKind::Thought
        | TranscriptRowKind::RunSummary
        | TranscriptRowKind::DirectoryChange => TranscriptRowTone::Muted,
        TranscriptRowKind::Header if role == TranscriptRole::User => TranscriptRowTone::User,
        TranscriptRowKind::Header if role == TranscriptRole::Assistant => {
            TranscriptRowTone::Assistant
        }
        TranscriptRowKind::Content if role == TranscriptRole::Assistant => {
            TranscriptRowTone::Assistant
        }
        _ => TranscriptRowTone::Default,
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[cfg_attr(feature = "transcript-benchmark", derive(serde::Serialize))]
pub struct LayoutWork {
    pub bytes_scanned: usize,
    pub graphemes_scanned: usize,
    pub rows_built: usize,
    pub cache_hits: usize,
    pub markdown_source_bytes_parsed: usize,
    pub markdown_source_bytes_reused: usize,
    pub markdown_blocks_built: usize,
    pub markdown_full_reparses: usize,
    pub markdown_incremental_builds: usize,
    pub markdown_fragments_emitted: usize,
    pub syntax_fences_considered: usize,
    pub syntax_fences_highlighted: usize,
    pub syntax_fallbacks: usize,
    pub syntax_source_bytes: usize,
    pub syntax_lines: usize,
    pub syntax_fragments: usize,
}

/// Transcript projection verbosity level (`low`, `medium`, `high`).
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum Verbosity {
    #[default]
    Low,
    Medium,
    High,
}

impl Verbosity {
    pub const ALL: [Self; 3] = [Self::Low, Self::Medium, Self::High];

    pub fn name(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    pub fn resolve(query: &str) -> Option<Self> {
        let trimmed = query.trim();
        Self::ALL
            .into_iter()
            .find(|level| level.name().eq_ignore_ascii_case(trimmed))
    }
}

type TranscriptFingerprint = (
    u64,
    usize,
    Option<(TranscriptEntryId, u64)>,
    Option<(TranscriptEntryId, u64)>,
);

#[derive(Clone, Debug, Default)]
struct CheckContextCache {
    fingerprint: Option<TranscriptFingerprint>,
    contexts: HashMap<TranscriptEntryId, CheckContext>,
}

#[derive(Clone, Debug, Default)]
pub struct FoldState {
    /// Keep only the newest retained edit of a live Low turn out of activity groups.
    active_edit: Option<TranscriptEntryId>,
    verbosity: Verbosity,
    expanded: HashSet<TranscriptEntryId>,
    collapsed: HashSet<TranscriptEntryId>,
    group_overrides: HashSet<BrowseTarget>,
    expanded_output: HashSet<TranscriptEntryId>,
    /// Whether a click folds rows, so fold hints say "click" instead of naming the arrow
    /// keys. It changes the hints' reserved width, so a change rewraps like a fold.
    click_hints: bool,
    generation: u64,
    /// Per-transcript-generation cache of turn check-resolution states.
    check_contexts: std::cell::RefCell<CheckContextCache>,
}

impl FoldState {
    pub(super) fn check_context(
        &self,
        transcript: &Transcript,
        entry: &TranscriptEntry,
    ) -> CheckContext {
        let entries = transcript.entries();
        let fingerprint: TranscriptFingerprint = (
            transcript.generation(),
            entries.len(),
            entries.first().map(|item| (item.id, item.revision())),
            entries.last().map(|item| (item.id, item.revision())),
        );
        let mut cache = self.check_contexts.borrow_mut();
        if cache.fingerprint != Some(fingerprint) {
            cache.contexts = compute_all_check_contexts(transcript);
            cache.fingerprint = Some(fingerprint);
        }
        cache
            .contexts
            .get(&entry.id)
            .copied()
            .unwrap_or(CheckContext::Normal)
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn verbosity(&self) -> Verbosity {
        self.verbosity
    }

    pub fn set_verbosity(&mut self, verbosity: Verbosity) {
        if self.verbosity != verbosity {
            self.verbosity = verbosity;
            self.active_edit = None;
            self.expanded.clear();
            self.collapsed.clear();
            self.group_overrides.clear();
            self.expanded_output.clear();
            self.bump();
        }
    }

    pub(crate) fn sync_active_edit(&mut self, active: &[TranscriptEntry]) -> bool {
        let latest = if self.verbosity == Verbosity::Low {
            active
                .iter()
                .rev()
                .find(|entry| {
                    entry
                        .tool_card()
                        .is_some_and(|card| card.status == ToolStatus::Done)
                        && retained_diff(entry).is_some()
                })
                .map(|entry| entry.id)
        } else {
            None
        };
        if self.active_edit == latest {
            return false;
        }
        self.active_edit = latest;
        self.bump();
        true
    }

    fn previews_edit(&self, id: TranscriptEntryId) -> bool {
        self.active_edit == Some(id)
            && !self.collapsed.contains(&id)
            && !self.expanded.contains(&id)
    }

    pub fn set_click_hints(&mut self, click_hints: bool) {
        if self.click_hints != click_hints {
            self.click_hints = click_hints;
            self.bump();
        }
    }

    fn expand_hint(&self) -> FoldHint {
        if self.click_hints {
            FoldHint::ClickExpand
        } else {
            FoldHint::Expand
        }
    }

    fn collapse_hint(&self) -> FoldHint {
        if self.click_hints {
            FoldHint::ClickCollapse
        } else {
            FoldHint::Collapse
        }
    }

    pub fn clear(&mut self) {
        if self.expanded.is_empty()
            && self.collapsed.is_empty()
            && self.group_overrides.is_empty()
            && self.expanded_output.is_empty()
        {
            return;
        }
        self.expanded.clear();
        self.collapsed.clear();
        self.group_overrides.clear();
        self.expanded_output.clear();
        self.bump();
    }

    #[cfg(test)]
    pub fn is_expanded(&self, id: TranscriptEntryId) -> bool {
        self.expanded.contains(&id)
    }

    pub fn is_thought_expanded(&self, id: TranscriptEntryId) -> bool {
        if self.expanded.contains(&id) {
            true
        } else if self.collapsed.contains(&id) {
            false
        } else {
            self.verbosity == Verbosity::High
        }
    }

    pub fn is_card_expanded(&self, entry: &TranscriptEntry) -> bool {
        if self.expanded.contains(&entry.id) {
            true
        } else if self.collapsed.contains(&entry.id) {
            false
        } else {
            self.verbosity == Verbosity::High
                && entry.tool_card().is_some_and(|card| {
                    card.name == "bash"
                        && (!card.retained_output.text.is_empty() || card.exit_code.is_some())
                })
        }
    }

    pub fn is_entry_expanded(&self, entry: &TranscriptEntry) -> bool {
        match &entry.kind {
            TranscriptEntryKind::Message => self.is_thought_expanded(entry.id),
            TranscriptEntryKind::Tool(_) | TranscriptEntryKind::Process(_) => {
                self.is_card_expanded(entry) || self.previews_edit(entry.id)
            }
        }
    }

    pub fn expand(&mut self, id: TranscriptEntryId) {
        let changed = self.collapsed.remove(&id) | self.expanded.insert(id);
        if changed {
            self.bump();
        }
    }

    pub fn collapse(&mut self, id: TranscriptEntryId) {
        self.collapse_output(id);
        let changed = self.expanded.remove(&id) | self.collapsed.insert(id);
        if changed {
            self.bump();
        }
    }

    pub fn is_output_expanded(&self, id: TranscriptEntryId) -> bool {
        self.expanded_output.contains(&id)
    }

    pub fn expand_output(&mut self, id: TranscriptEntryId) {
        if self.expanded_output.insert(id) {
            self.bump();
        }
    }

    pub fn collapse_output(&mut self, id: TranscriptEntryId) {
        if self.expanded_output.remove(&id) {
            self.bump();
        }
    }

    #[cfg(test)]
    pub fn is_group_expanded(&self, start: TranscriptEntryId) -> bool {
        self.is_run_expanded(&[start])
    }

    /// A completion may prepend calls to an open group. Preserve its expansion by
    /// recognizing the previous start anywhere in the current run.
    #[cfg(test)]
    pub fn is_run_expanded(&self, members: &[TranscriptEntryId]) -> bool {
        groups::CardGroup::outer(members).is_open(self)
    }

    #[cfg(test)]
    pub fn expand_group(&mut self, start: TranscriptEntryId) {
        groups::CardGroup::outer(&[start]).set_open(self, true);
    }

    #[cfg(test)]
    pub fn collapse_group(&mut self, members: &[TranscriptEntryId]) {
        groups::CardGroup::outer(members).set_open(self, false);
    }

    fn bump(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct RowKey {
    markdown: bool,
    entry_id: TranscriptEntryId,
    layout_epoch: u64,
    width: usize,
    position: RowPosition,
    fold_generation: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub(super) enum CheckContext {
    /// Not a verification check, or the latest unresolved check finding in this turn.
    #[default]
    Normal,
    /// An earlier failing check superseded by a newer failing check of the same family.
    Superseded,
    /// An earlier failing check resolved by a later passing check without intervening edits.
    Resolved,
    /// An earlier failing check resolved by a later passing check after intervening edits.
    ResolvedAfterEdit,
    /// A passing check that resolved `N` earlier failing checks in this turn.
    ResolvedEarlier(usize),
}

#[derive(Clone, Debug)]
pub(crate) struct CachedRow {
    pub row: TranscriptRow,
    pub next: Option<RowAnchor>,
    entry_revision: u64,
    content_len: usize,
    markdown_presentation_identity: Option<u64>,
    /// What a collapsed MCP group row showed when it was built; see `McpGroupHeader`.
    group_signature: Option<u64>,
    /// Same-turn check resolution state when the row was built.
    check_context: CheckContext,
}

struct ProjectedRow {
    row: TranscriptRow,
    next: Option<RowAnchor>,
}

#[derive(Debug)]
struct CardDetailTone {
    start: usize,
    end: usize,
    tone: TranscriptRowTone,
    /// Stable across changes in the amount of context and the wrap width.
    diff_key: Option<u64>,
}

/// How a card text row styles its source text: the action line's status, name,
/// argument and summary ranges, or the changed-word ranges of a diff preview.
#[derive(Clone, Copy)]
struct CardRowStyle<'a> {
    marker_end: usize,
    label_end: usize,
    argument_start: usize,
    argument_style: crate::markdown::InlineStyle,
    suffix_start: usize,
    approval_tag_start: Option<usize>,
    emphasis: &'a [std::ops::Range<usize>],
    syntax: &'a [crate::syntax::SyntaxToken],
    gutters: &'a [std::ops::Range<usize>],
    /// Where the argument links to, such as the file a read names.
    argument_link: Option<&'a std::sync::Arc<str>>,
}

impl CardRowStyle<'_> {
    /// The link a span styled `inline` carries: the argument's, on the argument.
    fn link_for(&self, inline: crate::markdown::InlineStyle) -> Option<std::sync::Arc<str>> {
        self.argument_link
            .filter(|_| {
                inline == self.argument_style && inline != crate::markdown::InlineStyle::Normal
            })
            .cloned()
    }

    const PLAIN: CardRowStyle<'static> = CardRowStyle {
        marker_end: 0,
        label_end: 0,
        argument_start: usize::MAX,
        argument_style: crate::markdown::InlineStyle::Normal,
        suffix_start: usize::MAX,
        approval_tag_start: None,
        emphasis: &[],
        syntax: &[],
        gutters: &[],
        argument_link: None,
    };

    /// The inline style of the grapheme of `len` bytes at `offset`.
    fn inline_at(
        &self,
        kind: TranscriptRowKind,
        offset: usize,
        len: usize,
    ) -> crate::markdown::InlineStyle {
        use crate::markdown::InlineStyle;
        if !matches!(
            kind,
            TranscriptRowKind::CardAction
                | TranscriptRowKind::CardGroup
                | TranscriptRowKind::Evidence
        ) {
            if let Some(range) = self.gutters.iter().find(|range| range.contains(&offset)) {
                // A gutter ends with its sign and one space; `−` is three bytes.
                return if offset + len + 1 >= range.end {
                    InlineStyle::DiffSign
                } else {
                    InlineStyle::DiffGutter
                };
            }
            return if self.emphasis.iter().any(|range| range.contains(&offset)) {
                InlineStyle::DiffChange
            } else {
                InlineStyle::Normal
            };
        }
        if offset < self.marker_end {
            InlineStyle::ToolStatus
        } else if offset < self.label_end {
            InlineStyle::ToolName
        } else if self
            .approval_tag_start
            .is_some_and(|start| (start..start + APPROVAL_TAG.len()).contains(&offset))
        {
            InlineStyle::ApprovalTag
        } else if offset >= self.suffix_start {
            InlineStyle::Normal
        } else if offset >= self.argument_start {
            self.argument_style
        } else {
            InlineStyle::Normal
        }
    }
}

#[derive(Debug)]
struct CardProjection {
    action: String,
    action_marker_end: usize,
    action_label_end: usize,
    action_argument_start: usize,
    action_argument_style: crate::markdown::InlineStyle,
    /// Where the action's argument links to: the file the call names.
    action_link: Option<std::sync::Arc<str>>,
    /// Syntax classes of a shell command on the action line, by byte range of `action`.
    action_syntax: Vec<crate::syntax::SyntaxToken>,
    metadata: String,
    detail: String,
    detail_base: usize,
    detail_tones: Vec<CardDetailTone>,
    /// Byte ranges of `detail` holding changed words in a diff preview.
    detail_emphasis: Vec<std::ops::Range<usize>>,
    detail_syntax: Vec<crate::syntax::SyntaxToken>,
    detail_gutters: Vec<std::ops::Range<usize>>,
    /// Where a status note or a diff's `+N -M` summary starts in `action`. It is
    /// styled like plain text and kept whole when the row is truncated.
    action_suffix_start: usize,
    approval_tag_start: Option<usize>,
    inline_detail: bool,
    omission: Option<String>,
    omission_before_detail: bool,
    /// The omission row expands the retained shell/process output independently.
    output_toggle: bool,
    /// Closes the detail, such as `exit 0` under shell output.
    footer: Option<String>,
    /// The omission, detail, and footer rows share a surface, like shell output.
    framed: bool,
    action_tone: TranscriptRowTone,
    /// What a failed command shows while collapsed.
    error_peek: Option<ErrorPeek>,
}

/// A bounded selection from a failed card's retained output.
#[derive(Clone, Debug, PartialEq)]
struct ErrorPeek {
    lines: Vec<String>,
    total_lines: u64,
    dropped_lines: u64,
}

impl ErrorPeek {
    /// Spacing checks run even on cache hits. Only rank and copy diagnostic
    /// lines when building a card, never just to decide if it has a preview.
    fn source(card: &crate::tool_cards::ToolCardSnapshot) -> Option<&str> {
        if card.status != ToolStatus::Error || card.empty_search() {
            return None;
        }
        let mut text = if card.retained_output.text.trim().is_empty() {
            card.detail.as_str()
        } else {
            card.retained_output.text.as_str()
        };
        // The action already names the exit code. Strip only its complete envelope.
        if card.name == "bash"
            && let Some(rest) = text.strip_prefix("Command exited with code ")
            && let Some(code) = card.exit_code
            && let Some(rest) = rest.strip_prefix(&code.to_string())
        {
            if rest.is_empty() {
                return None;
            }
            text = rest
                .strip_prefix('\n')
                .or_else(|| rest.strip_prefix("\r\n"))
                .or_else(|| rest.strip_prefix(": "))
                .unwrap_or(text);
        }
        (!text.trim().is_empty()).then_some(text)
    }

    fn of(card: &crate::tool_cards::ToolCardSnapshot) -> Option<Self> {
        let text = Self::source(card)?;
        let (lines, total) = if card.script.is_some() {
            // A script's marker already names its failure kind, and its calls
            // have their own rows when the user expands the card.
            let first = text.lines().find(|line| !line.trim().is_empty())?;
            let cause = first
                .strip_prefix("Script failed (")
                .and_then(|rest| rest.split_once("): "))
                .map_or(first, |(_, cause)| cause);
            (vec![cause.trim()], failure_rows(text).count())
        } else if card.name == "bash" {
            (diagnostics::diagnostic_lines(text), text.lines().count())
        } else {
            (
                vec![text.trim_start().lines().next()?.trim_end()],
                text.lines().count(),
            )
        };
        Some(Self {
            lines: lines.into_iter().map(str::to_owned).collect(),
            total_lines: total as u64,
            dropped_lines: card.retained_output.dropped_lines,
        })
    }
}

/// What a finished script gave back, as the model read it: everything it printed,
/// then its last expression, without the `[N tool calls: …]` line that ends its
/// output and the blank lines around it.
fn script_returned(output: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = output.lines().collect();
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    if lines.last().is_some_and(|line| {
        let line = line.trim();
        line.starts_with('[')
            && line.ends_with(']')
            && (line.contains(" tool call") || line == "[No tool calls.]")
    }) {
        lines.pop();
    }
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    let first = lines
        .iter()
        .position(|line| !line.trim().is_empty())
        .unwrap_or(lines.len());
    lines.split_off(first)
}

/// A failed script's message without its list of calls, which the card shows as rows.
fn failure_rows(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .filter(|line| !line.trim().is_empty() && !line.starts_with("Calls made before it failed"))
}

impl CardProjection {
    fn retained_bytes(&self) -> usize {
        self.action
            .len()
            .saturating_add(
                self.error_peek
                    .iter()
                    .flat_map(|peek| &peek.lines)
                    .map(String::len)
                    .sum::<usize>(),
            )
            .saturating_add(self.detail.len())
            .saturating_add(self.footer.as_ref().map_or(0, String::len))
            .saturating_add(self.metadata.len())
            .saturating_add(
                self.detail_tones
                    .len()
                    .saturating_mul(std::mem::size_of::<CardDetailTone>()),
            )
            .saturating_add(
                self.detail_emphasis
                    .len()
                    .saturating_mul(std::mem::size_of::<std::ops::Range<usize>>()),
            )
            .saturating_add(
                self.detail_syntax
                    .len()
                    .saturating_mul(std::mem::size_of::<crate::syntax::SyntaxToken>()),
            )
            .saturating_add(
                self.detail_gutters
                    .len()
                    .saturating_mul(std::mem::size_of::<std::ops::Range<usize>>()),
            )
            .saturating_add(self.omission.as_ref().map_or(0, String::len))
            .saturating_add(std::mem::size_of::<Self>())
    }

    /// Preserve the retained line and byte within it. When a change no longer
    /// fits, its review link is the closest available location.
    fn resized_diff_offset(&self, prior: &Self, offset: usize) -> usize {
        let Some(old) = prior
            .detail_tones
            .iter()
            .find(|line| (line.start..line.end).contains(&offset))
        else {
            return 0;
        };
        if let Some(line) = self
            .detail_tones
            .iter()
            .find(|line| line.diff_key == old.diff_key && line.tone == old.tone)
        {
            return (line.start + (offset - old.start)).min(line.end - 1);
        }
        if old.tone == TranscriptRowTone::Muted {
            return 0;
        }
        self.detail_tones.last().map_or(0, |line| line.start)
    }

    fn detail_tone(&self, absolute_offset: usize) -> TranscriptRowTone {
        let offset = absolute_offset.saturating_sub(self.detail_base);
        self.detail_tones
            .iter()
            .find(|range| range.start <= offset && offset < range.end)
            .map_or(TranscriptRowTone::Default, |range| range.tone)
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct MarkdownKey {
    entry_id: TranscriptEntryId,
    layout_epoch: u64,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct CardKey {
    entry_id: TranscriptEntryId,
    layout_epoch: u64,
    expanded_output: bool,
    diff: crate::diff_card::Preview,
}

#[derive(Clone, Debug, Default)]
struct MarkdownSnapshot {
    document: MarkdownDocument,
    block_starts: Vec<usize>,
    output_len: usize,
    stable_output_len: usize,
    presentation_identity: u64,
}

impl MarkdownSnapshot {
    /// The only gap whose size depends on the following block's type.
    fn heading_example(document: &MarkdownDocument, index: usize) -> bool {
        use crate::markdown::BlockStyle;
        index > 0
            && document
                .blocks
                .get(index)
                .and_then(|block| block.spans.first())
                .is_some_and(|span| span.style.block == BlockStyle::Code)
            && document.blocks[index - 1]
                .spans
                .last()
                .is_some_and(|span| matches!(span.style.block, BlockStyle::Heading(_)))
    }

    fn new(document: MarkdownDocument, stable_blocks: usize, presentation_identity: u64) -> Self {
        let mut block_starts = Vec::with_capacity(document.blocks.len());
        let mut output_len = 0_usize;
        for (index, block) in document.blocks.iter().enumerate() {
            if index > 0 {
                // Keep a heading with its example. Other blocks have a blank row
                // between them; fenced code already contributes a final newline.
                let previous = document.blocks[index - 1].spans.last();
                let single_break = Self::heading_example(&document, index)
                    || previous.is_some_and(|span| ends_with_line_break(&span.text));
                output_len = output_len.saturating_add(if single_break { 1 } else { 2 });
            }
            block_starts.push(output_len);
            output_len = output_len.saturating_add(
                block
                    .spans
                    .iter()
                    .map(|span| span.text.len())
                    .sum::<usize>(),
            );
        }
        let stable_output_len = if stable_blocks >= document.blocks.len() {
            output_len
        } else {
            block_starts.get(stable_blocks).copied().unwrap_or(0)
        };
        Self {
            document,
            block_starts,
            output_len,
            stable_output_len,
            presentation_identity,
        }
    }

    fn retained_bytes(&self) -> usize {
        self.document.retained_bytes()
    }

    fn ends_with_line_break(&self) -> bool {
        self.document
            .blocks
            .last()
            .and_then(|block| block.spans.last())
            .is_some_and(|span| ends_with_line_break(&span.text))
    }

    fn position_at(&self, offset: usize) -> MarkdownPosition {
        let output_offset = self.normalize_offset(offset);
        if output_offset == self.output_len {
            let source_offset = self
                .document
                .blocks
                .last()
                .map_or(0, |block| block.source.end);
            return MarkdownPosition {
                source_offset,
                output_offset,
                block_gap_offset: None,
            };
        }
        let block_index = self
            .block_starts
            .partition_point(|block_start| *block_start <= output_offset)
            .saturating_sub(1);
        let block = &self.document.blocks[block_index];
        let block_start = self.block_starts[block_index];
        let local = output_offset.saturating_sub(block_start);
        let mut span_start = 0_usize;
        for span in &block.spans {
            let span_end = span_start + span.text.len();
            if local < span_end {
                let output_within_span = local - span_start;
                let source_len = span
                    .affinity
                    .source_end
                    .saturating_sub(span.affinity.source_offset);
                return MarkdownPosition {
                    source_offset: span
                        .affinity
                        .source_offset
                        .saturating_add(output_within_span.min(source_len)),
                    output_offset,
                    block_gap_offset: None,
                };
            }
            span_start = span_end;
        }
        MarkdownPosition {
            source_offset: block.source.end,
            output_offset,
            block_gap_offset: Some(local.saturating_sub(span_start) as u8),
        }
    }

    fn output_for_position(&self, position: MarkdownPosition) -> usize {
        if let Some(gap_offset) = position.block_gap_offset {
            for (index, block) in self.document.blocks.iter().enumerate() {
                if block.source.end != position.source_offset {
                    continue;
                }
                if let Some(next_start) = self.block_starts.get(index + 1) {
                    let block_end = self.block_starts[index]
                        + block
                            .spans
                            .iter()
                            .map(|span| span.text.len())
                            .sum::<usize>();
                    return (block_end + usize::from(gap_offset)).min(next_start - 1);
                }
            }
        }
        self.output_for_source(position.source_offset, position.output_offset)
    }

    fn output_for_source(&self, source_offset: usize, fallback: usize) -> usize {
        let mut best = None::<(usize, usize)>;
        for (block_index, block) in self.document.blocks.iter().enumerate() {
            let mut span_start = self.block_starts[block_index];
            for span in &block.spans {
                let (distance, output) = if (span.affinity.source_offset..=span.affinity.source_end)
                    .contains(&source_offset)
                {
                    let source_within_span =
                        source_offset.saturating_sub(span.affinity.source_offset);
                    (
                        0,
                        span_start.saturating_add(source_within_span.min(span.text.len())),
                    )
                } else if source_offset < span.affinity.source_offset {
                    (span.affinity.source_offset - source_offset, span_start)
                } else {
                    // Past the span: its output end is the nearest position, so a
                    // shortened reply keeps the anchor on its last row.
                    (
                        source_offset - span.affinity.source_end,
                        span_start.saturating_add(span.text.len()),
                    )
                };
                if best.is_none_or(|(best_distance, _)| distance < best_distance) {
                    best = Some((distance, output));
                }
                span_start = span_start.saturating_add(span.text.len());
            }
        }
        best.map_or_else(|| self.normalize_offset(fallback), |(_, output)| output)
    }

    fn line_break_end_at(&self, offset: usize) -> Option<usize> {
        let offset = self.normalize_offset(offset);
        if offset >= self.output_len || self.document.blocks.is_empty() {
            return None;
        }
        let block_index = self
            .block_starts
            .partition_point(|block_start| *block_start <= offset)
            .saturating_sub(1);
        let block = &self.document.blocks[block_index];
        let block_start = self.block_starts[block_index];
        let local = offset.saturating_sub(block_start);
        let mut span_start = 0_usize;
        for span in &block.spans {
            let span_end = span_start + span.text.len();
            if local < span_end {
                let relative = local - span_start;
                let grapheme = span.text[relative..].graphemes(true).next()?;
                return is_line_break(grapheme).then(|| offset + grapheme.len());
            }
            span_start = span_end;
        }
        None
    }

    fn next_boundary(&self, offset: usize) -> usize {
        let offset = self.normalize_offset(offset);
        if offset >= self.output_len || self.document.blocks.is_empty() {
            return offset;
        }
        let block_index = self
            .block_starts
            .partition_point(|block_start| *block_start <= offset)
            .saturating_sub(1);
        let block = &self.document.blocks[block_index];
        let block_start = self.block_starts[block_index];
        let block_len = block
            .spans
            .iter()
            .map(|span| span.text.len())
            .sum::<usize>();
        if offset >= block_start + block_len {
            return offset.saturating_add(1).min(self.output_len);
        }
        let local = offset - block_start;
        let mut span_start = 0_usize;
        for span in &block.spans {
            let span_end = span_start + span.text.len();
            if local < span_end {
                let relative = local - span_start;
                let grapheme_len = span.text[relative..]
                    .graphemes(true)
                    .next()
                    .map_or(0, str::len);
                return offset.saturating_add(grapheme_len).min(self.output_len);
            }
            span_start = span_end;
        }
        offset
    }

    fn normalize_offset(&self, offset: usize) -> usize {
        let offset = offset.min(self.output_len);
        if offset == self.output_len || self.document.blocks.is_empty() {
            return offset;
        }
        let block_index = self
            .block_starts
            .partition_point(|block_start| *block_start <= offset)
            .saturating_sub(1);
        let block = &self.document.blocks[block_index];
        let block_start = self.block_starts[block_index];
        let block_len = block
            .spans
            .iter()
            .map(|span| span.text.len())
            .sum::<usize>();
        if offset >= block_start + block_len {
            return offset;
        }
        let local = offset - block_start;
        let mut span_start = 0_usize;
        for span in &block.spans {
            let span_end = span_start + span.text.len();
            if local <= span_end {
                let mut relative = local.saturating_sub(span_start).min(span.text.len());
                while relative > 0 && !span.text.is_char_boundary(relative) {
                    relative -= 1;
                }
                return block_start + span_start + relative;
            }
            span_start = span_end;
        }
        offset
    }
}

#[derive(Debug, Default)]
struct MarkdownCacheEntry {
    state: IncrementalMarkdownState,
    parsed_document: MarkdownDocument,
    stable_blocks: usize,
    layout_width: Option<usize>,
    snapshot: Arc<MarkdownSnapshot>,
    entry_revision: Option<u64>,
    state_presentation_epoch: Option<u64>,
    presentation_identity: u64,
    retained_bytes: usize,
}

#[derive(Debug, Default)]
pub struct TranscriptRowCache {
    turns: turns::TurnCache,
    rows: HashMap<RowKey, CachedRow>,
    predecessors: HashMap<RowKey, RowAnchor>,
    furthest_content: HashMap<(TranscriptEntryId, u64, bool, usize), RowAnchor>,
    insertion_order: VecDeque<RowKey>,
    retained_bytes: usize,
    markdown: HashMap<MarkdownKey, MarkdownCacheEntry>,
    markdown_order: VecDeque<MarkdownKey>,
    markdown_retained_bytes: usize,
    next_markdown_presentation_identity: u64,
    cards: HashMap<CardKey, Arc<CardProjection>>,
    card_order: VecDeque<CardKey>,
    card_retained_bytes: usize,
    work: LayoutWork,
    fold: FoldState,
    /// Decoded preview image metadata keyed by entry ID, pushed before layout.
    image_previews: HashMap<TranscriptEntryId, Vec<crate::terminal_images::ImagePreviewMeta>>,
    /// Cell pixel size used when converting preview dimensions into rows/columns.
    cell_size: crate::terminal_images::CellSize,
    /// The links the latest transcript paint drew, for the frame to apply once complete.
    pub(crate) painted_links: Vec<crate::hyperlink::PaintedLink>,
    /// Thumbnail screen regions recorded during the latest transcript paint.
    pub(crate) painted_images: Vec<crate::terminal_images::PaintedImage>,
}

impl TranscriptRowCache {
    #[cfg(test)]
    pub(crate) fn medium() -> Self {
        let mut cache = Self::default();
        cache.fold.set_verbosity(Verbosity::Medium);
        cache
    }

    /// Drop transcript-specific layout and disclosures, keeping the user's display settings.
    pub(crate) fn reset(&mut self) {
        self.fold.clear();
        *self = Self {
            fold: std::mem::take(&mut self.fold),
            ..Self::default()
        };
    }

    pub fn fold(&self) -> &FoldState {
        &self.fold
    }

    pub fn fold_mut(&mut self) -> &mut FoldState {
        &mut self.fold
    }

    /// Update the decoded image preview metadata and terminal cell aspect ratio,
    /// invalidating cached row projections if either changed.
    pub(crate) fn set_image_previews(
        &mut self,
        mut previews: HashMap<TranscriptEntryId, Vec<crate::terminal_images::ImagePreviewMeta>>,
        cell_size: crate::terminal_images::CellSize,
    ) {
        previews.retain(|_, items| !items.is_empty());
        if self.image_previews == previews && self.cell_size == cell_size {
            return;
        }
        self.image_previews = previews;
        self.cell_size = cell_size;
        self.rows.clear();
        self.predecessors.clear();
        self.furthest_content.clear();
        self.insertion_order.clear();
        self.retained_bytes = 0;
    }

    fn entry_images_enabled(&self, transcript: &Transcript, entry: &TranscriptEntry) -> bool {
        self.image_previews
            .get(&entry.id)
            .is_some_and(|items| !items.is_empty())
            && collapsed_group_start(&self.fold, transcript, entry.id).is_none()
    }

    fn image_layout(
        &self,
        entry: &TranscriptEntry,
        effective_width: usize,
    ) -> Vec<(crate::terminal_images::ImagePreviewMeta, u16, u16)> {
        let Some(metas) = self.image_previews.get(&entry.id) else {
            return Vec::new();
        };
        let content_width = if entry.role == TranscriptRole::Tool {
            result_width(effective_width)
        } else {
            effective_width
        };
        let max_cols = crate::terminal_images::THUMBNAIL_MAX_COLS
            .min(u16::try_from(content_width.max(1)).unwrap_or(u16::MAX));
        metas
            .iter()
            .take(crate::terminal_images::MAX_PREVIEW_IMAGES_PER_ENTRY)
            .filter_map(|meta| {
                let (cols, rows) = crate::terminal_images::thumbnail_cells(
                    meta.pixel_width,
                    meta.pixel_height,
                    self.cell_size,
                    max_cols,
                    crate::terminal_images::THUMBNAIL_MAX_ROWS,
                );
                (cols > 0 && rows > 0).then(|| (meta.clone(), cols, rows))
            })
            .collect()
    }

    fn after_entry_body(
        &self,
        transcript: &Transcript,
        entry: &TranscriptEntry,
    ) -> Option<RowAnchor> {
        if self.entry_images_enabled(transcript, entry) {
            return Some(RowAnchor {
                entry_id: entry.id,
                position: RowPosition::Image { index: 0, row: 0 },
            });
        }
        separator_after(&self.fold, &self.image_previews, transcript, entry)
    }

    fn row_key(&self, entry: &TranscriptEntry, width: usize, position: RowPosition) -> RowKey {
        RowKey {
            entry_id: entry.id,
            layout_epoch: entry.layout_epoch(),
            markdown: uses_markdown(entry),
            width: width.max(1),
            position,
            fold_generation: self.fold.generation(),
        }
    }

    #[cfg(any(test, feature = "transcript-benchmark"))]
    pub fn work(&self) -> LayoutWork {
        self.work
    }

    #[cfg(any(test, feature = "transcript-benchmark"))]
    pub fn reset_work(&mut self) {
        self.work = LayoutWork::default();
    }

    pub(crate) fn row_at(
        &mut self,
        transcript: &Transcript,
        anchor: RowAnchor,
        width: usize,
    ) -> Option<CachedRow> {
        let entry = transcript.entry(anchor.entry_id)?;
        if matches!(
            anchor.position,
            RowPosition::TurnActivity | RowPosition::UserLeadOut
        ) && let Some(row) = self.turn_row(transcript, anchor, width)
        {
            return Some(row);
        }
        let mut cached = self.layout_row(transcript, entry, anchor, width)?;
        // Preserve the ordinary spacer in the cache. A completion can add a
        // speaker and disclosure without changing the prompt's revision.
        if entry.role == TranscriptRole::User
            && anchor.position == RowPosition::Spacer
            && let Some(turn) = self.turn(transcript, entry.id)
        {
            cached.next = Some(turn.lead());
        }
        // A following call can change the emphasis of an entire cached reply. Keep
        // its layout and source anchors intact, including the row the label occupied.
        if cached.row.tone == TranscriptRowTone::Assistant
            && is_progress(transcript, entry, self.fold.verbosity())
        {
            if cached.row.kind == TranscriptRowKind::Header {
                cached.row.kind = TranscriptRowKind::Spacer;
                cached.row.spans.clear();
            }
            cached.row.tone = TranscriptRowTone::Muted;
        }
        Some(cached)
    }

    fn layout_row(
        &mut self,
        transcript: &Transcript,
        entry: &TranscriptEntry,
        anchor: RowAnchor,
        width: usize,
    ) -> Option<CachedRow> {
        let key = self.row_key(entry, width, anchor.position);
        let markdown_snapshot = uses_markdown(entry).then(|| self.markdown_snapshot(entry, width));
        if let Some(cached) = self.rows.get(&key).cloned() {
            if cached_row_valid(
                transcript,
                &self.fold,
                &self.image_previews,
                &cached,
                entry,
                markdown_snapshot.as_deref(),
            ) {
                self.work.cache_hits = self.work.cache_hits.saturating_add(1);
                return Some(cached);
            }
            self.retained_bytes = self
                .retained_bytes
                .saturating_sub(cached.row.retained_bytes());
            self.remove_indexes(key, &cached);
            self.rows.remove(&key);
            self.insertion_order.retain(|candidate| candidate != &key);
        }

        let cached = self.build_row(
            transcript,
            entry,
            anchor,
            width.max(1),
            markdown_snapshot
                .as_ref()
                .map(|snapshot| snapshot.presentation_identity),
        )?;
        self.work.rows_built = self.work.rows_built.saturating_add(1);
        self.insert(key, cached.clone());
        Some(cached)
    }

    fn build_row(
        &mut self,
        transcript: &Transcript,
        entry: &TranscriptEntry,
        anchor: RowAnchor,
        width: usize,
        markdown_presentation_identity: Option<u64>,
    ) -> Option<CachedRow> {
        let verbosity = self.fold.verbosity();
        let next_entry = || {
            shown_after_for(transcript, entry.id, verbosity).map(|next| RowAnchor {
                entry_id: next.id,
                position: RowPosition::Header,
            })
        };
        let groups = groups_for_row(&self.fold, transcript, entry, anchor);
        let group_gutter = groups
            .as_ref()
            .map_or(RowGutter::None, |groups| groups.gutter(&self.fold, anchor));
        let width = group_gutter.remaining_width(width);
        let header = groups.as_ref().and_then(|groups| groups.header(anchor));
        let mut projected = match anchor.position {
            RowPosition::Header | RowPosition::Subgroup if header.is_some() => {
                self.build_group_row(transcript, entry, groups.as_ref()?, header?, width)?
            }
            RowPosition::Header if !matches!(entry.kind, TranscriptEntryKind::Message) => {
                self.build_card_row(transcript, entry, anchor, CardSection::Action, 0, width)?
            }
            RowPosition::Header => self.build_message_header(transcript, entry, anchor, width),
            RowPosition::ReplyLabel if reply_label_anchor(entry, verbosity) == Some(anchor) => {
                self.build_speaker_row(transcript, entry, anchor, width)
            }
            RowPosition::ThoughtContent(start)
                if thought_shows(entry, verbosity)
                    && self.fold.is_thought_expanded(entry.id)
                    && start <= entry.thinking().len()
                    && entry.thinking().is_char_boundary(start) =>
            {
                self.build_thought_content_row(transcript, entry, anchor, start, width)
            }
            RowPosition::Evidence(index) if index < entry.searches().len() => {
                self.build_evidence_row(transcript, entry, anchor, index, width)
            }
            RowPosition::Content(start)
                if !uses_markdown(entry)
                    && start <= entry.display_content().len()
                    && entry.display_content().is_char_boundary(start) =>
            {
                self.build_content_row(transcript, entry, anchor, start, width)
            }
            RowPosition::Markdown(position) if uses_markdown(entry) => {
                self.build_markdown_row(transcript, entry, anchor, position.output_offset, width)
            }
            RowPosition::Card(position) if entry.role == TranscriptRole::Tool => self
                .build_card_row(
                    transcript,
                    entry,
                    anchor,
                    position.section,
                    position.absolute_byte_offset,
                    width,
                )?,
            RowPosition::Image { index, row } if self.entry_images_enabled(transcript, entry) => {
                self.build_image_row(transcript, entry, anchor, index, row, width)?
            }
            RowPosition::RunSummary => {
                let (spans, fold_hint) =
                    summary::project(transcript, entry, verbosity, width, self.fold.click_hints)?;
                let row = TranscriptRow {
                    anchor,
                    role: entry.role,
                    kind: TranscriptRowKind::RunSummary,
                    tone: TranscriptRowTone::Muted,
                    spans,
                    gutter: RowGutter::None,
                    group_gutter: RowGutter::None,
                    fold_hint,
                    fold_arrow: None,
                    trailing: None,
                    live_timer: false,
                    image: None,
                };
                ProjectedRow {
                    row,
                    next: after_run_summary(&self.fold, &self.image_previews, transcript, entry),
                }
            }
            RowPosition::DirectoryChange => {
                // The folder comes from the session file: keep terminal controls inert.
                let folder = entry
                    .moved_to()?
                    .graphemes(true)
                    .map(|grapheme| sanitize_grapheme(grapheme, 0))
                    .collect::<String>();
                let divider = self.clip_to_columns(&directory_divider(&folder), width);
                ProjectedRow {
                    row: TranscriptRow::plain(
                        anchor,
                        entry.role,
                        TranscriptRowKind::DirectoryChange,
                        divider,
                        entry.display_content().len(),
                    ),
                    next: spacer_after(transcript, entry, verbosity),
                }
            }
            // Cards that stack flush have no gap row between them.
            RowPosition::Spacer
                if next_entry().is_some()
                    && !stacks_flush(&self.fold, &self.image_previews, transcript, entry) =>
            {
                ProjectedRow {
                    row: TranscriptRow::plain(
                        anchor,
                        entry.role,
                        TranscriptRowKind::Spacer,
                        String::new(),
                        entry.display_content().len(),
                    ),
                    next: spacer_next(transcript, entry, verbosity),
                }
            }
            RowPosition::UserLeadIn
                if user_lead_in(transcript, entry, verbosity) == Some(anchor) =>
            {
                ProjectedRow {
                    row: TranscriptRow::plain(
                        anchor,
                        TranscriptRole::User,
                        TranscriptRowKind::Spacer,
                        String::new(),
                        entry.display_content().len(),
                    ),
                    next: next_entry(),
                }
            }
            RowPosition::UserLeadOut => {
                let next = shown_after_for(transcript, entry.id, verbosity)?;
                if user_lead_out(transcript, entry, verbosity) != Some(anchor) {
                    return None;
                }
                ProjectedRow {
                    row: TranscriptRow::plain(
                        anchor,
                        next.role,
                        TranscriptRowKind::Spacer,
                        String::new(),
                        entry.display_content().len(),
                    ),
                    next: next_entry(),
                }
            }
            _ => return None,
        };
        projected.row.group_gutter = group_gutter;
        let group_signature = header.and_then(|group| {
            card_group_signature(transcript, &self.fold, entry, group, verbosity)
        });
        let check_ctx = self.fold.check_context(transcript, entry);
        Some(CachedRow {
            row: projected.row,
            next: projected.next,
            entry_revision: if anchor.position == RowPosition::RunSummary {
                transcript.generation()
            } else {
                entry.revision()
            },
            content_len: entry.display_content().len(),
            markdown_presentation_identity,
            group_signature,
            check_context: check_ctx,
        })
    }

    fn position_for_offset(
        &mut self,
        entry: &TranscriptEntry,
        offset: usize,
        width: usize,
    ) -> RowPosition {
        if uses_markdown(entry) {
            RowPosition::Markdown(self.markdown_snapshot(entry, width).position_at(offset))
        } else {
            RowPosition::Content(offset)
        }
    }

    fn build_message_header(
        &mut self,
        transcript: &Transcript,
        entry: &TranscriptEntry,
        anchor: RowAnchor,
        width: usize,
    ) -> ProjectedRow {
        match reply_lead_for(entry, self.fold.verbosity()) {
            ReplyLead::Thought => self.build_thought_row(transcript, entry, anchor, width),
            ReplyLead::Evidence => self.build_evidence_row(transcript, entry, anchor, 0, width),
            ReplyLead::Working => self.build_content_row(transcript, entry, anchor, 0, width),
            ReplyLead::Label | ReplyLead::Hidden => {
                self.build_speaker_row(transcript, entry, anchor, width)
            }
        }
    }

    fn build_speaker_row(
        &mut self,
        transcript: &Transcript,
        entry: &TranscriptEntry,
        anchor: RowAnchor,
        width: usize,
    ) -> ProjectedRow {
        ProjectedRow {
            row: TranscriptRow::speaker(anchor, entry.role),
            next: self.message_body(transcript, entry, width),
        }
    }

    /// What follows a reply's thought: its searches, then its text, or the separator when
    /// a finished reply has neither, so a thought alone does not end on a blank row.
    fn after_thought(
        &mut self,
        transcript: &Transcript,
        entry: &TranscriptEntry,
        width: usize,
    ) -> Option<RowAnchor> {
        if !entry.searches().is_empty() {
            return Some(RowAnchor {
                entry_id: entry.id,
                position: RowPosition::Evidence(0),
            });
        }
        self.after_evidence(transcript, entry, width)
    }

    /// The speaker belongs directly above prose, after all the reply's activity.
    fn after_evidence(
        &mut self,
        transcript: &Transcript,
        entry: &TranscriptEntry,
        width: usize,
    ) -> Option<RowAnchor> {
        reply_label_anchor(entry, self.fold.verbosity())
            .or_else(|| self.message_body(transcript, entry, width))
    }

    fn message_body(
        &mut self,
        transcript: &Transcript,
        entry: &TranscriptEntry,
        width: usize,
    ) -> Option<RowAnchor> {
        if hides_body(entry) {
            return self.after_entry_body(transcript, entry);
        }
        Some(RowAnchor {
            entry_id: entry.id,
            position: self.position_for_offset(entry, 0, width),
        })
    }

    fn build_thought_row(
        &mut self,
        transcript: &Transcript,
        entry: &TranscriptEntry,
        anchor: RowAnchor,
        width: usize,
    ) -> ProjectedRow {
        let expanded = self.fold.is_thought_expanded(entry.id);
        let foldable = !entry.thinking().is_empty();
        let fold_hint = if !foldable {
            FoldHint::None
        } else if expanded {
            self.fold.collapse_hint()
        } else {
            self.fold.expand_hint()
        };
        let mut row_width = width;
        // Like a card's action row, the hint shows only where its columns are kept.
        let fold_hint = if width >= ACTION_COLUMNS_BESIDE_HINT + fold_hint.width() {
            row_width -= fold_hint.width();
            fold_hint
        } else {
            FoldHint::None
        };
        // `◆` and `Thought` fill the status marker and chip columns of the tool rows
        // around it. How long it took follows inline, and its first line summarizes it.
        let label = "◆ Thought";
        let mut text = label.to_owned();
        if let Some(milliseconds) = entry.thinking_ms() {
            text.push_str(" for ");
            text.push_str(&crate::tool_cards::format_duration(u64::from(milliseconds)));
        }
        let heading = text.clone();
        if let Some(summary) = entry
            .thinking()
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
        {
            let room = row_width.saturating_sub(heading.width() + LABEL_GAP.len());
            // Providers title a thought in Markdown, often a bold line; the summary shows
            // its text. A line that is only markup, such as a rule, stays as written.
            // Only what can fit a row is parsed, however long the line.
            let parsed = summary
                .char_indices()
                .nth(THOUGHT_SUMMARY_MAX_CHARS)
                .map_or(summary, |(end, _)| &summary[..end]);
            let text_only = crate::markdown::inline_text(parsed);
            let summary = if text_only.trim().is_empty() {
                summary
            } else {
                text_only.trim()
            };
            let summary = summary
                .graphemes(true)
                .map(|grapheme| sanitize_grapheme(grapheme, 0))
                .collect::<String>();
            let summary = self.clip_to_columns(&summary, room);
            if !summary.is_empty() {
                text.push_str(LABEL_GAP);
                text.push_str(&summary);
            }
        }
        let next = if expanded && !entry.thinking().is_empty() {
            Some(RowAnchor {
                entry_id: entry.id,
                position: RowPosition::ThoughtContent(0),
            })
        } else {
            self.after_thought(transcript, entry, width)
        };
        let mut row = TranscriptRow::plain(anchor, entry.role, TranscriptRowKind::Thought, text, 0);
        // The label is bold, apart from its time and summary.
        if let Some(lead) = row.split_lead(label) {
            lead.style.strong = true;
        }
        row.fold_hint = fold_hint;
        row.fold_arrow = foldable.then(|| self.fold_arrow_after(&heading, expanded));
        ProjectedRow { row, next }
    }

    fn build_thought_content_row(
        &mut self,
        transcript: &Transcript,
        entry: &TranscriptEntry,
        anchor: RowAnchor,
        start: usize,
        width: usize,
    ) -> ProjectedRow {
        let content = entry.thinking();
        if start >= content.len() {
            return ProjectedRow {
                row: TranscriptRow::plain(
                    anchor,
                    entry.role,
                    TranscriptRowKind::Thought,
                    String::new(),
                    start,
                ),
                next: self.after_thought(transcript, entry, width),
            };
        }
        let mut text = String::new();
        let mut column = 0_usize;
        let mut next_offset = None;
        let mut ended_with_break = false;
        for (relative_offset, grapheme) in content[start..].grapheme_indices(true) {
            self.work.graphemes_scanned = self.work.graphemes_scanned.saturating_add(1);
            self.work.bytes_scanned = self.work.bytes_scanned.saturating_add(grapheme.len());
            let absolute_offset = start + relative_offset;
            if is_line_break(grapheme) {
                next_offset = Some(absolute_offset + grapheme.len());
                ended_with_break = true;
                break;
            }
            let safe = sanitize_grapheme(grapheme, column);
            let grapheme_width = UnicodeWidthStr::width(safe.as_str());
            if !text.is_empty() && column.saturating_add(grapheme_width) > width {
                next_offset = Some(absolute_offset);
                break;
            }
            text.push_str(&safe);
            column = column.saturating_add(grapheme_width);
            if column >= width {
                next_offset = Some(absolute_offset + grapheme.len());
                break;
            }
        }
        let next = match next_offset {
            Some(offset) if offset < content.len() => Some(RowAnchor {
                entry_id: entry.id,
                position: RowPosition::ThoughtContent(offset),
            }),
            Some(offset) if ended_with_break && offset == content.len() => Some(RowAnchor {
                entry_id: entry.id,
                position: RowPosition::ThoughtContent(offset),
            }),
            _ => self.after_thought(transcript, entry, width),
        };
        ProjectedRow {
            row: TranscriptRow::plain(anchor, entry.role, TranscriptRowKind::Thought, text, start),
            next,
        }
    }

    /// A provider action row: its outcome, verb and subject, then any returned sites.
    /// Searches stay apart from the reply's text, so the reply's Markdown source and
    /// offsets never shift when a search arrives mid-reply.
    fn build_evidence_row(
        &mut self,
        transcript: &Transcript,
        entry: &TranscriptEntry,
        anchor: RowAnchor,
        index: usize,
        width: usize,
    ) -> ProjectedRow {
        let search = &entry.searches()[index];
        let mark = if search.failed {
            ActionMark::Failed
        } else {
            ActionMark::Done
        };
        let marker = mark.marker();
        let label = search.label;
        let mut source = format!("{marker}{label}");
        if !search.argument.is_empty() {
            source.push_str(ACTION_GAP);
            source.push_str(&search.argument);
        }
        if !search.failed {
            let budget = width.saturating_sub(self.action_columns(&source));
            source.push_str(&self.preview_list(&search.hosts, search.hosts.len(), budget));
        }
        let spans = self.single_action_row_spans(
            &source,
            width,
            CardRowStyle {
                marker_end: marker.len(),
                label_end: marker.len() + label.len(),
                argument_start: marker.len() + label.len() + ACTION_GAP.len(),
                argument_style: crate::markdown::InlineStyle::ToolArgument,
                ..CardRowStyle::PLAIN
            },
            TranscriptRowKind::Evidence,
        );
        let mut row = TranscriptRow::plain(
            anchor,
            entry.role,
            TranscriptRowKind::Evidence,
            String::new(),
            0,
        );
        row.spans = spans;
        row.tone = TranscriptRowTone::Action(ActionFamily::External, mark);
        let next = if index + 1 < entry.searches().len() {
            Some(RowAnchor {
                entry_id: entry.id,
                position: RowPosition::Evidence(index + 1),
            })
        } else {
            self.after_evidence(transcript, entry, width)
        };
        ProjectedRow { row, next }
    }

    fn build_group_row(
        &mut self,
        transcript: &Transcript,
        entry: &TranscriptEntry,
        groups: &CardGroups,
        group: groups::CardGroup<'_>,
        width: usize,
    ) -> Option<ProjectedRow> {
        let verbosity = self.fold.verbosity();
        let anchor = group.anchor;
        let members = group.members;
        let expanded = group.is_open(&self.fold);
        let last = transcript.entry(*members.last()?)?;
        let next = if expanded {
            Some(groups.first_child(group))
        } else {
            separator_after(&self.fold, &self.image_previews, transcript, last)
        };
        let hint = if expanded {
            self.fold.collapse_hint()
        } else {
            self.fold.expand_hint()
        };
        let kind = group.kind(transcript, &self.fold, entry, verbosity)?;
        if kind == CardGroupKey::Work {
            let mut row = TranscriptRow::plain(
                anchor,
                TranscriptRole::Tool,
                TranscriptRowKind::CardGroup,
                String::new(),
                0,
            );
            let (room, trailing) =
                group_span_trailing(transcript, members, width, ACTION_COLUMNS_BESIDE_HINT);
            row.spans = ActivityCounts::collect(transcript, members).spans(room);
            row.trailing = trailing;
            row.tone = TranscriptRowTone::Action(ActionFamily::Summary, ActionMark::Done);
            let used: usize = row.spans.iter().map(|span| span.text.width()).sum();
            // Keep the whole summary on narrow terminals. The disclosure lives in
            // the gutter, outside the selectable source text.
            if used + 2 <= room {
                row.gutter = RowGutter::Disclosure { expanded };
            }
            if used + hint.width() <= row.gutter.remaining_width(room) {
                row.fold_hint = hint;
            }
            return Some(ProjectedRow { row, next });
        }
        if !matches!(kind, CardGroupKey::Mcp(_, _)) {
            let outcomes = group_outcomes(transcript, members);
            let (family, mark) = group_action(transcript, &kind, members)?;
            let marker = mark.marker();
            let label = match &kind {
                CardGroupKey::Explore if outcomes.is_open() => "Exploring".to_owned(),
                CardGroupKey::Explore if outcomes.noteworthy() => "Explore".to_owned(),
                CardGroupKey::Explore => "Explored".to_owned(),
                CardGroupKey::Tool(_, _) => tool_group_verb(transcript, members)?,
                CardGroupKey::Process => PROCESS_LABEL.to_owned(),
                CardGroupKey::Work => unreachable!("activity has its own header"),
                CardGroupKey::Retry => {
                    let retries = members.len() - 1;
                    let passed = members
                        .last()
                        .copied()
                        .and_then(|id| transcript.entry(id)?.tool_card())?;
                    let exact_repeat = members.windows(2).all(|pair| {
                        let Some(left) = transcript.entry(pair[0]).and_then(|e| e.tool_card())
                        else {
                            return false;
                        };
                        let Some(right) = transcript.entry(pair[1]).and_then(|e| e.tool_card())
                        else {
                            return false;
                        };
                        right.repeats_command(left)
                    });
                    let command = passed.action_line_arguments();
                    if exact_repeat {
                        let noun = if retries == 1 { "retry" } else { "retries" };
                        let outcome = if mark == ActionMark::Verified {
                            "Passed"
                        } else {
                            "Exit 0"
                        };
                        let label = format!("{outcome} after {retries} {noun} ·");
                        if mark == ActionMark::Verified
                            && marker.width() + label.width() + ACTION_GAP.width() + command.width()
                                > width
                        {
                            format!("{retries} {noun} ·")
                        } else {
                            label
                        }
                    } else {
                        let noun = if retries == 1 { "check" } else { "checks" };
                        let label = format!("Passed · {retries} earlier {noun} resolved ·");
                        if marker.width() + label.width() + ACTION_GAP.width() + command.width()
                            > width
                        {
                            format!("{retries} {noun} resolved ·")
                        } else {
                            label
                        }
                    }
                }
                CardGroupKey::Mcp(_, _) => unreachable!("MCP has its own header"),
            };
            let mut source = format!("{marker}{label}{ACTION_GAP}");
            source.push_str(&group_counts(transcript, &kind, members));
            let count_end = source.len();
            let minimum = if kind == CardGroupKey::Retry {
                source.width()
            } else {
                ACTION_COLUMNS_BESIDE_HINT
            };
            let (row_width, fold_hint) = if width >= minimum + hint.width() {
                (width - hint.width(), hint)
            } else {
                (width, FoldHint::None)
            };
            let (row_width, trailing) =
                group_span_trailing(transcript, members, row_width, minimum);
            // Every member of a process group passed, so the header carries the note
            // each member's own row shows.
            let outcome_note = match kind {
                CardGroupKey::Process => entry.process_card()?.status_note().map(str::to_owned),
                CardGroupKey::Work | CardGroupKey::Retry => None,
                _ => outcomes.note(row_width.saturating_sub(16)),
            };
            let outcome_width = outcome_note.as_ref().map_or(0, |note| note.width() + 3);
            // Keep the outcome counts ahead of argument previews in the width budget.
            if !expanded && matches!(kind, CardGroupKey::Explore | CardGroupKey::Tool(..)) {
                let budget = row_width.saturating_sub(self.action_columns(&source) + outcome_width);
                source.push_str(&self.group_preview(transcript, members, budget));
            }
            let outcome_start = push_status_note(&mut source, outcome_note.as_deref());
            let spans = self.single_action_row_spans(
                &source,
                row_width,
                CardRowStyle {
                    marker_end: marker.len(),
                    label_end: marker.len() + label.len(),
                    argument_start: count_end,
                    argument_style: crate::markdown::InlineStyle::ToolArgument,
                    suffix_start: outcome_start,
                    ..CardRowStyle::PLAIN
                },
                TranscriptRowKind::CardGroup,
            );
            let mut row = TranscriptRow::plain(
                anchor,
                TranscriptRole::Tool,
                TranscriptRowKind::CardGroup,
                String::new(),
                0,
            );
            row.spans = spans;
            row.tone = TranscriptRowTone::Action(family, mark);
            row.fold_hint = fold_hint;
            row.trailing = trailing;
            return Some(ProjectedRow { row, next });
        }
        // A repeated MCP call reads like one card's action line, with a count after its
        // target, so it lines up with the verbs of the rows around it.
        let (row_width, fold_hint) = if width >= ACTION_COLUMNS_BESIDE_HINT + hint.width() {
            (width - hint.width(), hint)
        } else {
            (width, FoldHint::None)
        };
        let (row_width, trailing) =
            group_span_trailing(transcript, members, row_width, ACTION_COLUMNS_BESIDE_HINT);
        let mut header = McpGroupHeader::new(transcript, members, false)?;
        if self.action_columns(&header.source[..header.count_end]) > row_width {
            header = McpGroupHeader::new(transcript, members, true)?;
        }
        let spans = self.single_action_row_spans(
            &header.source,
            row_width,
            header.style(),
            TranscriptRowKind::CardGroup,
        );
        let text = spans.iter().map(|span| span.text.as_str()).collect();
        let mut row =
            TranscriptRow::plain(anchor, entry.role, TranscriptRowKind::CardGroup, text, 0);
        row.spans = spans;
        row.tone = header.tone;
        row.fold_hint = fold_hint;
        row.trailing = trailing;
        Some(ProjectedRow { row, next })
    }

    fn build_content_row(
        &mut self,
        transcript: &Transcript,
        entry: &TranscriptEntry,
        anchor: RowAnchor,
        start: usize,
        width: usize,
    ) -> ProjectedRow {
        let content = entry.display_content();
        if content.is_empty() {
            let pending = entry.state != TranscriptEntryState::Complete;
            return ProjectedRow {
                row: TranscriptRow::plain(
                    anchor,
                    entry.role,
                    if pending {
                        TranscriptRowKind::Placeholder
                    } else {
                        TranscriptRowKind::Content
                    },
                    if pending {
                        "working…".into()
                    } else {
                        String::new()
                    },
                    0,
                ),
                next: self.after_entry_body(transcript, entry),
            };
        }
        if start == content.len() {
            return ProjectedRow {
                row: TranscriptRow::plain(
                    anchor,
                    entry.role,
                    TranscriptRowKind::Content,
                    String::new(),
                    start,
                ),
                next: self.after_entry_body(transcript, entry),
            };
        }

        let mut text = String::new();
        let mut column = 0_usize;
        let mut next_offset = None;
        let mut ended_with_break = false;
        let mut word_break = None::<(usize, usize)>;
        let mut previous_space = false;
        for (relative_offset, grapheme) in content[start..].grapheme_indices(true) {
            self.work.graphemes_scanned = self.work.graphemes_scanned.saturating_add(1);
            self.work.bytes_scanned = self.work.bytes_scanned.saturating_add(grapheme.len());
            let absolute_offset = start + relative_offset;
            if is_line_break(grapheme) {
                next_offset = Some(absolute_offset + grapheme.len());
                ended_with_break = true;
                break;
            }
            let safe = sanitize_grapheme(grapheme, column);
            let grapheme_width = UnicodeWidthStr::width(safe.as_str());
            let space = entry.role == TranscriptRole::User
                && grapheme != "\t"
                && grapheme.chars().all(char::is_whitespace);
            if space && column > 0 {
                if previous_space {
                    if let Some((offset, _)) = &mut word_break {
                        *offset = absolute_offset + grapheme.len();
                    }
                } else {
                    word_break = Some((absolute_offset + grapheme.len(), text.len()));
                }
            }
            previous_space = space;
            if !text.is_empty() && column.saturating_add(grapheme_width) > width {
                if let Some((offset, text_len)) = word_break {
                    text.truncate(text_len);
                    next_offset = Some(offset);
                } else {
                    next_offset = Some(absolute_offset);
                }
                break;
            }
            text.push_str(&safe);
            column = column.saturating_add(grapheme_width);
        }

        let next = match next_offset {
            Some(offset) if offset < content.len() => Some(RowAnchor {
                entry_id: entry.id,
                position: RowPosition::Content(offset),
            }),
            Some(offset) if ended_with_break && offset == content.len() => Some(RowAnchor {
                entry_id: entry.id,
                position: RowPosition::Content(offset),
            }),
            _ => self.after_entry_body(transcript, entry),
        };
        ProjectedRow {
            row: TranscriptRow::plain(anchor, entry.role, TranscriptRowKind::Content, text, start),
            next,
        }
    }

    fn card_snapshot(
        &mut self,
        entry: &TranscriptEntry,
        width: usize,
    ) -> Option<Arc<CardProjection>> {
        use crate::diff_card::Preview;
        let click_hints = self.fold.click_hints;
        // Only inline diffs change their source rows on resize. Reuse all other
        // projections, including the potentially large High and shell previews.
        let diff = match self.fold.verbosity {
            Verbosity::High => Preview::Full,
            verbosity
                if (verbosity == Verbosity::Medium || self.fold.previews_edit(entry.id))
                    && retained_diff(entry).is_some() =>
            {
                Preview::Inline {
                    width: result_width(width),
                    click_hints,
                    brief: verbosity == Verbosity::Low,
                }
            }
            _ => Preview::Bounded { click_hints },
        };
        let key = CardKey {
            entry_id: entry.id,
            layout_epoch: entry.layout_epoch(),
            expanded_output: self.fold.is_output_expanded(entry.id),
            diff,
        };
        if let Some(cached) = self.cards.get(&key) {
            let snapshot = Arc::clone(cached);
            self.card_order.retain(|candidate| candidate != &key);
            self.card_order.push_back(key);
            return Some(snapshot);
        }
        let snapshot = Arc::new(card_projection(entry, key.expanded_output, key.diff)?);
        self.card_retained_bytes = self
            .card_retained_bytes
            .saturating_add(snapshot.retained_bytes());
        self.cards.insert(key, Arc::clone(&snapshot));
        self.card_order.push_back(key);
        while self.cards.len() > CARD_CACHE_MAX_ENTRIES
            || self.card_retained_bytes > CARD_CACHE_MAX_BYTES
        {
            let Some(oldest) = self.card_order.pop_front() else {
                break;
            };
            if let Some(removed) = self.cards.remove(&oldest) {
                self.card_retained_bytes = self
                    .card_retained_bytes
                    .saturating_sub(removed.retained_bytes());
            }
        }
        Some(snapshot)
    }

    fn build_card_row(
        &mut self,
        transcript: &Transcript,
        entry: &TranscriptEntry,
        anchor: RowAnchor,
        section: CardSection,
        absolute_offset: usize,
        width: usize,
    ) -> Option<ProjectedRow> {
        let projection = self.card_snapshot(entry, width)?;
        match section {
            CardSection::Action => {
                let expanded = self.fold.is_card_expanded(entry);
                let in_retry_group = is_in_retry_group(transcript, &self.fold, entry);
                let check_ctx = self.fold.check_context(transcript, entry);
                let quiet_check = is_quiet_check_with(in_retry_group, check_ctx);
                let diff = retained_diff(entry);
                let folded_diff = !expanded && !projection.inline_detail && diff.is_some();
                let next = if expanded || projection.inline_detail {
                    card_position_after_action(entry, &projection)
                        .or_else(|| self.after_entry_body(transcript, entry))
                } else if projection.error_peek.is_some() && !quiet_check {
                    Some(card_anchor(entry.id, CardSection::ErrorPeek))
                } else {
                    self.after_entry_body(transcript, entry)
                };
                let action_tone = if quiet_check {
                    TranscriptRowTone::Action(
                        ActionFamily::Verification,
                        ActionMark::CheckSuperseded,
                    )
                } else {
                    projection.action_tone
                };
                let resolved_suffix = match check_ctx {
                    CheckContext::ResolvedEarlier(count) if !in_retry_group => {
                        let noun = if count == 1 { "check" } else { "checks" };
                        Some(format!(" · {count} earlier {noun} resolved"))
                    }
                    _ => None,
                };
                let full_action = resolved_suffix.as_deref().map_or_else(
                    || Cow::Borrowed(projection.action.as_str()),
                    |suffix| Cow::Owned(format!("{}{suffix}", projection.action)),
                );
                let mut style = CardRowStyle {
                    marker_end: projection.action_marker_end,
                    label_end: projection.action_label_end,
                    argument_start: projection.action_argument_start,
                    argument_style: projection.action_argument_style,
                    suffix_start: if resolved_suffix.is_some() {
                        projection.action_suffix_start.min(projection.action.len())
                    } else {
                        projection.action_suffix_start
                    },
                    approval_tag_start: projection.approval_tag_start,
                    emphasis: &[],
                    syntax: &projection.action_syntax,
                    gutters: &[],
                    argument_link: projection.action_link.as_ref(),
                };
                // A collapsed card keeps its action on one row; expanding it (Right in
                // browse) wraps the full command or path instead and shows any hidden
                // rows. Only a card that hides something offers to expand.
                let mut row_width = width;
                let mut fold_hint = FoldHint::None;
                let mut trailing = None;
                let mut live_timer = false;
                if absolute_offset == 0 {
                    // Reserve trailing metadata before fitting the action and browse hint.
                    // Inline changes already carry counts in the trailing column.
                    let duration = entry
                        .tool_card()
                        .filter(|_| diff.is_none() || expanded)
                        .and_then(|card| card.duration_label())
                        .or_else(|| entry.process_card()?.elapsed_label())
                        .map(|duration| {
                            let reserved = duration.width() + TRAILING_GAP;
                            (duration, reserved)
                        });
                    // A call still running keeps the same columns for its live timer.
                    let in_progress = duration.is_none()
                        && entry.tool_card().is_some_and(|card| {
                            matches!(card.status, ToolStatus::Requested | ToolStatus::Running)
                        });
                    let reserved = duration.as_ref().map_or(
                        if in_progress {
                            LIVE_TIMER_COLUMNS + TRAILING_GAP
                        } else {
                            0
                        },
                        |(_, reserved)| *reserved,
                    );
                    let text_width =
                        if reserved > 0 && width >= ACTION_COLUMNS_BESIDE_HINT + reserved {
                            width - reserved
                        } else {
                            width
                        };
                    let hint = if expanded
                        || (self.fold.click_hints && self.fold.previews_edit(entry.id))
                    {
                        self.fold.collapse_hint()
                    } else if (!projection.inline_detail
                        && card_position_after_action(entry, &projection).is_some())
                        || self.action_columns(&full_action) > text_width
                    {
                        self.fold.expand_hint()
                    } else {
                        FoldHint::None
                    };
                    let hint = if !expanded
                        && entry.tool_card().is_some_and(|card| card.name == "bash")
                        && hint != FoldHint::None
                        && self
                            .action_columns(&full_action)
                            .saturating_add(hint.width())
                            > text_width
                    {
                        if self.fold.click_hints {
                            FoldHint::ClickMore
                        } else {
                            FoldHint::More
                        }
                    } else {
                        hint
                    };
                    if hint != FoldHint::None && width >= ACTION_COLUMNS_BESIDE_HINT + hint.width()
                    {
                        row_width = width - hint.width();
                        fold_hint = hint;
                    }
                    if let Some((duration, reserved)) = duration {
                        if row_width >= ACTION_COLUMNS_BESIDE_HINT + reserved {
                            row_width -= reserved;
                            trailing = Some(duration);
                        }
                    } else if in_progress
                        && row_width
                            >= ACTION_COLUMNS_BESIDE_HINT + LIVE_TIMER_COLUMNS + TRAILING_GAP
                    {
                        row_width -= LIVE_TIMER_COLUMNS + TRAILING_GAP;
                        live_timer = true;
                    }
                }
                // The timer and fold hint have now reserved their columns.
                let compact = if !expanded && diff.is_some() {
                    compact_diff_action(&projection, row_width)
                } else {
                    None
                };
                let action_text = match (compact.as_deref(), resolved_suffix.as_deref()) {
                    (Some(base), Some(suffix)) => {
                        style.suffix_start = style.suffix_start.min(base.len());
                        Cow::Owned(format!("{base}{suffix}"))
                    }
                    (Some(base), None) => Cow::Borrowed(base),
                    (None, _) => full_action,
                };
                let action = action_text.as_ref();
                let truncated = if absolute_offset == 0 && !expanded {
                    self.build_truncated_action_row(
                        entry,
                        anchor,
                        action,
                        row_width,
                        action_tone,
                        style,
                        next,
                    )
                } else {
                    None
                };
                let mut projected = truncated.unwrap_or_else(|| {
                    self.build_card_text_row(
                        entry,
                        anchor,
                        section,
                        action,
                        0,
                        absolute_offset,
                        row_width,
                        TranscriptRowKind::CardAction,
                        action_tone,
                        style,
                        next,
                    )
                });
                if (projection.inline_detail || folded_diff)
                    && absolute_offset == 0
                    && projected.next == next
                    && let Some(detail) = diff
                {
                    align_diff_counts(&mut projected.row, row_width, detail);
                }
                projected.row.fold_hint = fold_hint;
                projected.row.trailing = trailing;
                projected.row.live_timer = live_timer;
                Some(projected)
            }
            CardSection::Metadata if !projection.metadata.is_empty() => {
                let next = card_position_after_metadata(entry, &projection)
                    .or_else(|| self.after_entry_body(transcript, entry));
                let mut projected = self.build_card_text_row(
                    entry,
                    anchor,
                    section,
                    &projection.metadata,
                    0,
                    absolute_offset,
                    result_width(width),
                    TranscriptRowKind::CardDetail,
                    TranscriptRowTone::Default,
                    CardRowStyle::PLAIN,
                    next,
                );
                projected.row.gutter = result_gutter(entry, &projection, anchor);
                Some(projected)
            }
            CardSection::Detail if !projection.detail.is_empty() => {
                let next = if projection.omission_before_detail {
                    card_footer_position(entry, &projection)
                        .or_else(|| self.after_entry_body(transcript, entry))
                } else {
                    projection
                        .omission
                        .as_ref()
                        .map(|_| RowAnchor {
                            entry_id: entry.id,
                            position: RowPosition::Card(CardPosition {
                                section: CardSection::Omission,
                                absolute_byte_offset: 0,
                            }),
                        })
                        .or_else(|| card_footer_position(entry, &projection))
                        .or_else(|| self.after_entry_body(transcript, entry))
                };
                let tone = projection.detail_tone(absolute_offset);
                let mut projected = self.build_card_text_row(
                    entry,
                    anchor,
                    section,
                    &projection.detail,
                    projection.detail_base,
                    absolute_offset,
                    result_width(width),
                    TranscriptRowKind::CardDetail,
                    tone,
                    CardRowStyle {
                        emphasis: &projection.detail_emphasis,
                        syntax: &projection.detail_syntax,
                        gutters: &projection.detail_gutters,
                        ..CardRowStyle::PLAIN
                    },
                    next,
                );
                projected.row.gutter = result_gutter(entry, &projection, anchor);
                Some(projected)
            }
            CardSection::Omission => {
                let omission = projection.omission.as_deref()?;
                let next = if projection.omission_before_detail && !projection.detail.is_empty() {
                    Some(RowAnchor {
                        entry_id: entry.id,
                        position: RowPosition::Card(CardPosition {
                            section: CardSection::Detail,
                            absolute_byte_offset: projection.detail_base,
                        }),
                    })
                } else {
                    card_footer_position(entry, &projection)
                        .or_else(|| self.after_entry_body(transcript, entry))
                };
                let mut projected = self.build_card_text_row(
                    entry,
                    anchor,
                    section,
                    omission,
                    0,
                    absolute_offset,
                    result_width(width),
                    TranscriptRowKind::CardOmission,
                    if projection.framed {
                        TranscriptRowTone::SurfaceNote
                    } else {
                        TranscriptRowTone::Warning
                    },
                    CardRowStyle::PLAIN,
                    next,
                );
                projected.row.gutter = result_gutter(entry, &projection, anchor);
                if projection.output_toggle && absolute_offset == 0 {
                    let expanded = self.fold.is_output_expanded(entry.id);
                    projected.row.fold_arrow = Some(FoldArrow {
                        column: 0,
                        expanded,
                    });
                    projected.row.fold_hint = if expanded {
                        self.fold.collapse_hint()
                    } else {
                        self.fold.expand_hint()
                    };
                }
                Some(projected)
            }
            CardSection::Footer => {
                let footer = projection.footer.as_deref()?;
                let mut projected = self.build_card_text_row(
                    entry,
                    anchor,
                    section,
                    footer,
                    0,
                    absolute_offset,
                    result_width(width),
                    TranscriptRowKind::CardOmission,
                    TranscriptRowTone::SurfaceNote,
                    CardRowStyle::PLAIN,
                    self.after_entry_body(transcript, entry),
                );
                projected.row.gutter = result_gutter(entry, &projection, anchor);
                Some(projected)
            }
            CardSection::ErrorPeek | CardSection::ErrorContext(_) | CardSection::ErrorPeekHint => {
                self.build_error_peek_row(transcript, entry, anchor, &projection, section, width)
            }
            CardSection::Detail | CardSection::Metadata => None,
        }
    }

    /// Keep the cause visible in Low and add locations or supporting lines in Medium.
    fn build_error_peek_row(
        &mut self,
        transcript: &Transcript,
        entry: &TranscriptEntry,
        anchor: RowAnchor,
        projection: &CardProjection,
        section: CardSection,
        width: usize,
    ) -> Option<ProjectedRow> {
        let peek = projection.error_peek.as_ref()?;
        if self.fold.is_card_expanded(entry) {
            return None;
        }
        let count = if self.fold.verbosity == Verbosity::Low {
            1
        } else {
            peek.lines.len()
        };
        let hidden = peek.total_lines.saturating_sub(count as u64);
        let (text, gutter, tone, next) = if section == CardSection::ErrorPeekHint {
            if hidden == 0 && peek.dropped_lines == 0 {
                return None;
            }
            let mut hint = match hidden {
                0 => String::new(),
                1 => "+ 1 more line".to_owned(),
                n => format!("+ {n} more lines"),
            };
            if peek.dropped_lines > 0 {
                if hidden > 0 {
                    hint.push_str(" · ");
                }
                hint.push_str(&format!("{} omitted", peek.dropped_lines));
            }
            (
                hint,
                RowGutter::Indent,
                TranscriptRowTone::Muted,
                self.after_entry_body(transcript, entry),
            )
        } else {
            let index = match section {
                CardSection::ErrorContext(i) if i > 0 && i < count => i,
                CardSection::ErrorPeek => 0,
                _ => return None,
            };
            let line = peek
                .lines
                .get(index)?
                .graphemes(true)
                .map(|grapheme| sanitize_grapheme(grapheme, 0))
                .collect::<String>();
            let next = if index + 1 < count {
                Some(card_anchor(entry.id, CardSection::ErrorContext(index + 1)))
            } else if hidden > 0 || peek.dropped_lines > 0 {
                Some(card_anchor(entry.id, CardSection::ErrorPeekHint))
            } else {
                self.after_entry_body(transcript, entry)
            };
            if index == 0 {
                let first_tone = if matches!(
                    projection.action_tone,
                    TranscriptRowTone::Action(
                        _,
                        ActionMark::CheckFailed | ActionMark::CheckSuperseded
                    )
                ) {
                    TranscriptRowTone::Muted
                } else {
                    TranscriptRowTone::Error
                };
                (line, RowGutter::Connector, first_tone, next)
            } else {
                (line, RowGutter::Indent, TranscriptRowTone::Muted, next)
            }
        };
        let text = self.clip_to_columns(&text, result_width(width));
        let mut row =
            TranscriptRow::plain(anchor, entry.role, TranscriptRowKind::CardDetail, text, 0);
        row.gutter = gutter;
        row.tone = tone;
        Some(ProjectedRow { row, next })
    }

    /// The display columns of an action line, or `usize::MAX` when it holds a line
    /// break and so can never fit one row.
    /// The arrow for a foldable row whose label ends `label`: the middle column of
    /// the gap after it.
    fn fold_arrow_after(&mut self, label: &str, expanded: bool) -> FoldArrow {
        FoldArrow {
            column: u16::try_from(self.action_columns(label).saturating_add(1)).unwrap_or(u16::MAX),
            expanded,
        }
    }

    fn action_columns(&mut self, text: &str) -> usize {
        let mut column = 0_usize;
        for grapheme in text.graphemes(true) {
            self.work.graphemes_scanned = self.work.graphemes_scanned.saturating_add(1);
            self.work.bytes_scanned = self.work.bytes_scanned.saturating_add(grapheme.len());
            if is_line_break(grapheme) {
                return usize::MAX;
            }
            column += UnicodeWidthStr::width(sanitize_grapheme(grapheme, column).as_str());
        }
        column
    }

    /// Fit an action line into one row ending in `…`, or return `None` when it
    /// already fits. A diff's change-count suffix is kept whole and the text before
    /// it is cut, at a `/` or space when that keeps at least half the room.
    #[allow(clippy::too_many_arguments)]
    fn build_truncated_action_row(
        &mut self,
        entry: &TranscriptEntry,
        anchor: RowAnchor,
        source: &str,
        width: usize,
        tone: TranscriptRowTone,
        style: CardRowStyle<'_>,
        next: Option<RowAnchor>,
    ) -> Option<ProjectedRow> {
        if self.action_columns(source) <= width {
            return None;
        }
        let spans =
            self.single_action_row_spans(source, width, style, TranscriptRowKind::CardAction);
        let text = spans.iter().map(|span| span.text.as_str()).collect();
        let mut row =
            TranscriptRow::plain(anchor, entry.role, TranscriptRowKind::CardAction, text, 0);
        row.tone = tone;
        row.spans = spans;
        Some(ProjectedRow { row, next })
    }

    /// What a closed group ran, in order, as `" · first, second +2"`, fitted to
    /// `budget` columns. Members that do not fit are counted rather than cut, and the
    /// preview is left out when not even one member fits.
    fn group_preview(
        &mut self,
        transcript: &Transcript,
        members: &[TranscriptEntryId],
        budget: usize,
    ) -> String {
        let items = group_preview_items(transcript, members);
        // Members whose arguments are unknown are still counted in `+N`, so the
        // preview always agrees with the header's count.
        self.preview_list(&items, members.len(), budget)
    }

    /// ` · first, second +N`: as many of `items` as fit `budget` columns, each clipped,
    /// with `+N` counting the rest of `total`. Empty when not even one fits.
    fn preview_list(&mut self, items: &[String], total: usize, budget: usize) -> String {
        let mut preview = String::new();
        let mut shown = 0;
        for (index, item) in items.iter().enumerate() {
            let separator = if index == 0 { " · " } else { ", " };
            let item = self.clip_to_columns(item, GROUP_PREVIEW_ITEM_COLUMNS);
            let candidate = format!("{preview}{separator}{item}");
            let hidden = total - index - 1;
            let more = if hidden == 0 {
                String::new()
            } else {
                format!(" +{hidden}")
            };
            if self.action_columns(&candidate) + self.action_columns(&more) > budget {
                break;
            }
            preview = candidate;
            shown += 1;
        }
        if shown > 0 && shown < total {
            preview.push_str(&format!(" +{}", total - shown));
        }
        preview
    }

    /// Shorten `text` to at most `columns` display columns, ending in `…` when cut.
    fn clip_to_columns(&mut self, text: &str, columns: usize) -> String {
        if self.action_columns(text) <= columns {
            return text.to_owned();
        }
        let mut clipped = String::new();
        let mut used = 0;
        for grapheme in text.graphemes(true) {
            let width = UnicodeWidthStr::width(sanitize_grapheme(grapheme, used).as_str());
            if used + width + 1 > columns {
                break;
            }
            clipped.push_str(grapheme);
            used += width;
        }
        clipped.push('…');
        clipped
    }

    /// Style an action line as one row of at most `width` columns. A line that does not
    /// fit is cut before the suffix, at a path or word break when one is near, and an
    /// ellipsis stands for what was dropped; the suffix stays whole.
    fn single_action_row_spans(
        &mut self,
        source: &str,
        width: usize,
        style: CardRowStyle<'_>,
        kind: TranscriptRowKind,
    ) -> Vec<TranscriptSpan> {
        let fits = self.action_columns(source) <= width;
        let split = if fits {
            source.len()
        } else {
            style.suffix_start.min(source.len())
        };
        let (head, mut tail) = source.split_at(split);
        let mut kept = head.len();
        if !fits {
            let mut tail_width = self.action_columns(tail);
            if tail_width.saturating_add(2) > width {
                tail = "";
                tail_width = 0;
            }
            let budget = width.saturating_sub(tail_width + 1);

            kept = 0;
            let mut column = 0;
            let mut separator = None;
            for (offset, grapheme) in head.grapheme_indices(true) {
                let grapheme_width =
                    UnicodeWidthStr::width(sanitize_grapheme(grapheme, column).as_str());
                if is_line_break(grapheme) || column + grapheme_width > budget {
                    break;
                }
                column += grapheme_width;
                kept = offset + grapheme.len();
                if offset >= style.argument_start && matches!(grapheme, "/" | " ") {
                    separator = Some((kept, column));
                }
            }
            if let Some((end, separator_column)) = separator {
                if separator_column * 2 >= budget && end < kept {
                    kept = end;
                }
            }
        }
        let mut spans: Vec<TranscriptSpan> = Vec::new();
        let syntax_at = |offset: usize| {
            style
                .syntax
                .iter()
                .find(|token| token.range.contains(&offset))
                .map_or(crate::syntax::SyntaxClass::Plain, |token| token.class)
        };
        let mut push = |text: &str, inline, start: usize, end: usize| {
            let syntax = syntax_at(start);
            if let Some(last) = spans
                .last_mut()
                .filter(|last| last.style.inline == inline && last.style.syntax == syntax)
            {
                last.text.push_str(text);
                last.affinity.source_end = end;
                return;
            }
            spans.push(TranscriptSpan {
                text: text.to_owned(),
                style: TranscriptSpanStyle {
                    inline,
                    syntax,
                    ..TranscriptSpanStyle::default()
                },
                affinity: SourceAffinity {
                    source_offset: start,
                    source_end: end,
                    output_offset: 0,
                },
                link: style.link_for(inline),
            });
        };
        let mut column = 0;
        for (offset, grapheme) in head[..kept].grapheme_indices(true) {
            let safe = sanitize_grapheme(grapheme, column);
            column += UnicodeWidthStr::width(safe.as_str());
            push(
                &safe,
                style.inline_at(kind, offset, grapheme.len()),
                offset,
                offset + grapheme.len(),
            );
        }
        // The ellipsis stands for the omitted source, so the row's spans stay contiguous.
        if !fits {
            push("…", crate::markdown::InlineStyle::Normal, kept, split);
        }
        for (offset, grapheme) in tail.grapheme_indices(true) {
            let safe = sanitize_grapheme(grapheme, column);
            column += UnicodeWidthStr::width(safe.as_str());
            push(
                &safe,
                style.inline_at(kind, split + offset, grapheme.len()),
                split + offset,
                split + offset + grapheme.len(),
            );
        }
        spans
    }

    #[allow(clippy::too_many_arguments)]
    fn build_card_text_row(
        &mut self,
        entry: &TranscriptEntry,
        anchor: RowAnchor,
        section: CardSection,
        source: &str,
        base_offset: usize,
        absolute_start: usize,
        width: usize,
        kind: TranscriptRowKind,
        tone: TranscriptRowTone,
        style: CardRowStyle<'_>,
        after_section: Option<RowAnchor>,
    ) -> ProjectedRow {
        let relative_start = absolute_start.saturating_sub(base_offset).min(source.len());
        let mut relative_start = relative_start;
        while relative_start > 0 && !source.is_char_boundary(relative_start) {
            relative_start -= 1;
        }
        if relative_start == source.len() {
            let mut row =
                TranscriptRow::plain(anchor, entry.role, kind, String::new(), absolute_start);
            row.tone = tone;
            return ProjectedRow {
                row,
                next: after_section,
            };
        }

        let mut text = String::new();
        let mut action_spans: Vec<TranscriptSpan> = Vec::new();
        let logical_start = source[..relative_start]
            .rfind('\n')
            .map_or(0, |index| index + 1);
        let indent = if relative_start > logical_start {
            style
                .gutters
                .iter()
                .find(|range| range.start == logical_start)
                // Columns, not bytes: the removed-line sign `−` is one column wide.
                .and_then(|range| source.get(range.clone()))
                .map_or(0, UnicodeWidthStr::width)
        } else {
            0
        };
        let indent = continuation_indent(width, indent);
        let mut column = indent;
        if indent > 0 {
            // The arrow takes the sign's columns, and its style, so a changed line's band
            // starts at the same column on every row it wraps to.
            let blank = " ".repeat(indent.saturating_sub(2));
            for (prefix, inline) in [
                (blank, crate::markdown::InlineStyle::DiffGutter),
                ("↳ ".to_owned(), crate::markdown::InlineStyle::DiffSign),
            ] {
                if prefix.is_empty() {
                    continue;
                }
                text.push_str(&prefix);
                action_spans.push(TranscriptSpan {
                    link: None,
                    text: prefix,
                    style: TranscriptSpanStyle {
                        inline,
                        ..TranscriptSpanStyle::default()
                    },
                    affinity: SourceAffinity {
                        source_offset: relative_start,
                        source_end: relative_start,
                        output_offset: 0,
                    },
                });
            }
        }
        let mut next_offset = None;
        let mut preserve_terminal_break = false;
        for (offset, grapheme) in source[relative_start..].grapheme_indices(true) {
            self.work.graphemes_scanned = self.work.graphemes_scanned.saturating_add(1);
            self.work.bytes_scanned = self.work.bytes_scanned.saturating_add(grapheme.len());
            let relative = relative_start + offset;
            if is_line_break(grapheme) {
                next_offset = Some(relative + grapheme.len());
                preserve_terminal_break = true;
                break;
            }
            let safe = sanitize_grapheme(grapheme, column);
            let grapheme_width = UnicodeWidthStr::width(safe.as_str());
            if !text.is_empty() && column.saturating_add(grapheme_width) > width {
                next_offset = Some(relative);
                break;
            }
            if kind == TranscriptRowKind::CardAction
                || !style.emphasis.is_empty()
                || !style.syntax.is_empty()
                || !style.gutters.is_empty()
            {
                let inline = style.inline_at(kind, relative, grapheme.len());
                let syntax = style
                    .syntax
                    .iter()
                    .find(|token| token.range.contains(&relative))
                    .map_or(crate::syntax::SyntaxClass::Plain, |token| token.class);
                if let Some(last) = action_spans
                    .last_mut()
                    .filter(|last| last.style.inline == inline && last.style.syntax == syntax)
                {
                    last.text.push_str(&safe);
                    last.affinity.source_end = relative + grapheme.len();
                } else {
                    action_spans.push(TranscriptSpan {
                        text: safe.clone(),
                        style: TranscriptSpanStyle {
                            inline,
                            syntax,
                            ..TranscriptSpanStyle::default()
                        },
                        affinity: SourceAffinity {
                            source_offset: relative,
                            source_end: relative + grapheme.len(),
                            output_offset: 0,
                        },
                        link: style.link_for(inline),
                    });
                }
            }
            text.push_str(&safe);
            column = column.saturating_add(grapheme_width);
            if column >= width {
                let mut boundary = relative + grapheme.len();
                if let Some(line_break) = line_break_prefix_len(&source[boundary..]) {
                    boundary = boundary.saturating_add(line_break);
                }
                next_offset = Some(boundary);
                break;
            }
        }
        let consumed_end = next_offset.unwrap_or(source.len());
        let next = match next_offset {
            Some(offset) if offset < source.len() => Some(RowAnchor {
                entry_id: entry.id,
                position: RowPosition::Card(CardPosition {
                    section,
                    absolute_byte_offset: base_offset.saturating_add(offset),
                }),
            }),
            Some(offset) if preserve_terminal_break && offset == source.len() => Some(RowAnchor {
                entry_id: entry.id,
                position: RowPosition::Card(CardPosition {
                    section,
                    absolute_byte_offset: base_offset.saturating_add(offset),
                }),
            }),
            _ => after_section,
        };
        let mut row = TranscriptRow::plain(anchor, entry.role, kind, text, absolute_start);
        if let Some(span) = row.spans.first_mut() {
            span.affinity.source_end = base_offset.saturating_add(consumed_end);
        }
        row.tone = tone;
        if !action_spans.is_empty() {
            row.spans = action_spans;
        }
        ProjectedRow { row, next }
    }

    fn markdown_snapshot(
        &mut self,
        entry: &TranscriptEntry,
        width: usize,
    ) -> Arc<MarkdownSnapshot> {
        let start = 0;
        let key = MarkdownKey {
            entry_id: entry.id,
            layout_epoch: entry.layout_epoch(),
        };
        if let Some(cached) = self.markdown.get(&key) {
            if cached.entry_revision == Some(entry.revision()) && cached.layout_width == Some(width)
            {
                let snapshot = Arc::clone(&cached.snapshot);
                self.markdown_order.retain(|candidate| candidate != &key);
                self.markdown_order.push_back(key);
                return snapshot;
            }
        }
        if let Entry::Vacant(vacant) = self.markdown.entry(key) {
            let presentation_identity = self.next_markdown_presentation_identity;
            self.next_markdown_presentation_identity = self
                .next_markdown_presentation_identity
                .checked_add(1)
                .expect("Markdown presentation identity exhausted");
            vacant.insert(MarkdownCacheEntry {
                presentation_identity,
                ..MarkdownCacheEntry::default()
            });
        }
        let (old_bytes, build, presentation_changed, gap_changed) = {
            let cached = self
                .markdown
                .get_mut(&key)
                .expect("Markdown cache entry must exist");
            let old_bytes = cached.retained_bytes;
            let build = (cached.entry_revision != Some(entry.revision())).then(|| {
                cached.state.build(
                    &entry.content[start..],
                    start,
                    entry.layout_epoch(),
                    entry.state == TranscriptEntryState::Complete,
                )
            });
            let presentation_changed = build.as_ref().is_some_and(|build| {
                cached
                    .state_presentation_epoch
                    .is_some_and(|epoch| epoch != build.presentation_epoch)
            }) || (cached
                .layout_width
                .is_some_and(|previous| previous != width)
                && cached.parsed_document.has_width_dependent_layout());
            if let Some(build) = &build {
                cached.state_presentation_epoch = Some(build.presentation_epoch);
            }
            // The first mutable block can turn into a fence in one delta. Its
            // preceding heading was stable, but its cached successor no longer is.
            let gap_changed = build.as_ref().is_some_and(|build| {
                MarkdownSnapshot::heading_example(&cached.parsed_document, cached.stable_blocks)
                    != MarkdownSnapshot::heading_example(&build.document, cached.stable_blocks)
            });
            (old_bytes, build, presentation_changed, gap_changed)
        };
        if gap_changed {
            self.predecessors.retain(|key, _| key.entry_id != entry.id);
            self.furthest_content.retain(|key, _| key.0 != entry.id);
        }
        if presentation_changed || gap_changed {
            let presentation_identity = self.allocate_markdown_presentation_identity();
            self.markdown
                .get_mut(&key)
                .expect("Markdown cache entry must exist")
                .presentation_identity = presentation_identity;
        }
        let (snapshot, new_bytes, work) = {
            let cached = self
                .markdown
                .get_mut(&key)
                .expect("Markdown cache entry must exist");
            let work = build
                .as_ref()
                .map_or(MarkdownWork::default(), |build| build.work);
            let parsed = build
                .as_ref()
                .map_or(&cached.parsed_document, |build| &build.document);
            let document = crate::markdown::layout_document(
                parsed,
                width,
                (cached.layout_width == Some(width))
                    .then_some((&cached.parsed_document, &cached.snapshot.document)),
            );
            if let Some(build) = build {
                cached.parsed_document = build.document;
                cached.stable_blocks = build.stable_blocks;
            }
            cached.snapshot = Arc::new(MarkdownSnapshot::new(
                document,
                cached.stable_blocks,
                cached.presentation_identity,
            ));
            cached.layout_width = Some(width);
            cached.entry_revision = Some(entry.revision());
            cached.retained_bytes = cached
                .snapshot
                .retained_bytes()
                .saturating_add(cached.parsed_document.retained_bytes());
            (Arc::clone(&cached.snapshot), cached.retained_bytes, work)
        };
        self.markdown_retained_bytes = self
            .markdown_retained_bytes
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);
        self.record_markdown_work(work);
        self.markdown_order.retain(|candidate| candidate != &key);
        self.markdown_order.push_back(key);
        self.evict_markdown(key);
        snapshot
    }

    fn allocate_markdown_presentation_identity(&mut self) -> u64 {
        let identity = self.next_markdown_presentation_identity;
        self.next_markdown_presentation_identity = self
            .next_markdown_presentation_identity
            .checked_add(1)
            .expect("Markdown presentation identity exhausted");
        identity
    }

    fn record_markdown_work(&mut self, work: MarkdownWork) {
        self.work.markdown_source_bytes_parsed = self
            .work
            .markdown_source_bytes_parsed
            .saturating_add(work.source_bytes_parsed);
        self.work.markdown_source_bytes_reused = self
            .work
            .markdown_source_bytes_reused
            .saturating_add(work.source_bytes_reused);
        self.work.markdown_blocks_built = self
            .work
            .markdown_blocks_built
            .saturating_add(work.blocks_built);
        self.work.markdown_full_reparses = self
            .work
            .markdown_full_reparses
            .saturating_add(work.full_reparses);
        self.work.markdown_incremental_builds = self
            .work
            .markdown_incremental_builds
            .saturating_add(work.incremental_builds);
        self.work.markdown_fragments_emitted = self
            .work
            .markdown_fragments_emitted
            .saturating_add(work.fragments_emitted);
        self.work.syntax_fences_considered = self
            .work
            .syntax_fences_considered
            .saturating_add(work.syntax_fences_considered);
        self.work.syntax_fences_highlighted = self
            .work
            .syntax_fences_highlighted
            .saturating_add(work.syntax_fences_highlighted);
        self.work.syntax_fallbacks = self
            .work
            .syntax_fallbacks
            .saturating_add(work.syntax_fallbacks);
        self.work.syntax_source_bytes = self
            .work
            .syntax_source_bytes
            .saturating_add(work.syntax_source_bytes);
        self.work.syntax_lines = self.work.syntax_lines.saturating_add(work.syntax_lines);
        self.work.syntax_fragments = self
            .work
            .syntax_fragments
            .saturating_add(work.syntax_fragments);
    }

    fn evict_markdown(&mut self, protected: MarkdownKey) {
        if self
            .markdown
            .get(&protected)
            .is_some_and(|entry| entry.retained_bytes > MARKDOWN_CACHE_MAX_BYTES)
        {
            if let Some(removed) = self.markdown.remove(&protected) {
                self.markdown_retained_bytes = self
                    .markdown_retained_bytes
                    .saturating_sub(removed.retained_bytes);
            }
            self.markdown_order
                .retain(|candidate| candidate != &protected);
            return;
        }
        while self.markdown.len() > MARKDOWN_CACHE_MAX_ENTRIES
            || self.markdown_retained_bytes > MARKDOWN_CACHE_MAX_BYTES
        {
            let Some(oldest) = self.markdown_order.pop_front() else {
                break;
            };
            if oldest == protected {
                self.markdown_order.push_back(oldest);
                break;
            }
            if let Some(removed) = self.markdown.remove(&oldest) {
                self.markdown_retained_bytes = self
                    .markdown_retained_bytes
                    .saturating_sub(removed.retained_bytes);
            }
        }
    }

    fn build_markdown_row(
        &mut self,
        transcript: &Transcript,
        entry: &TranscriptEntry,
        anchor: RowAnchor,
        start: usize,
        width: usize,
    ) -> ProjectedRow {
        let snapshot = self.markdown_snapshot(entry, width);
        let start = snapshot.normalize_offset(start);
        if start >= snapshot.output_len {
            return ProjectedRow {
                row: TranscriptRow::plain(
                    anchor,
                    entry.role,
                    TranscriptRowKind::Content,
                    String::new(),
                    entry.content.len(),
                ),
                next: self.after_entry_body(transcript, entry),
            };
        }

        let mut spans = Vec::new();
        let mut column = 0_usize;
        let mut next_offset = None;
        let mut ended_with_break = false;
        let mut cursor = start;
        let mut word_break = None::<(usize, usize, usize)>;
        let mut previous_space = false;
        let mut row_full_width = false;
        let mut needs_indent = true;
        let mut consumed_text = false;
        while cursor < snapshot.output_len {
            let block_index = snapshot
                .block_starts
                .partition_point(|block_start| *block_start <= cursor)
                .saturating_sub(1);
            let block = &snapshot.document.blocks[block_index];
            let block_start = snapshot.block_starts[block_index];
            let block_len = block
                .spans
                .iter()
                .map(|span| span.text.len())
                .sum::<usize>();
            let block_end = block_start + block_len;
            if cursor >= block_end && block_index + 1 < snapshot.document.blocks.len() {
                next_offset = Some(if spans.is_empty() {
                    snapshot.block_starts[block_index + 1]
                } else {
                    cursor + 1
                });
                ended_with_break = true;
                break;
            }

            let local = cursor.saturating_sub(block_start);
            let mut span_start = 0_usize;
            let mut advanced = false;
            for (span_index, span) in block.spans.iter().enumerate() {
                let span_end = span_start + span.text.len();
                if local >= span_end {
                    span_start = span_end;
                    continue;
                }
                let relative_start = local.saturating_sub(span_start);
                // Code and tables keep the full width from where they start in a row,
                // even after a list or quote marker; prose wraps at the measure. The
                // span decides this once, not per grapheme.
                let span_full_width = keeps_full_width(block, span_index, span);
                for (relative_offset, grapheme) in
                    span.text[relative_start..].grapheme_indices(true)
                {
                    self.work.graphemes_scanned = self.work.graphemes_scanned.saturating_add(1);
                    self.work.bytes_scanned =
                        self.work.bytes_scanned.saturating_add(grapheme.len());
                    let absolute_offset =
                        block_start + span_start + relative_start + relative_offset;
                    if is_line_break(grapheme) {
                        // An empty fenced-code line still owns a painted code surface.
                        if spans.is_empty() && span.style.block == crate::markdown::BlockStyle::Code
                        {
                            spans.push(TranscriptSpan {
                                text: String::new(),
                                style: span.style,
                                affinity: span.affinity,
                                link: None,
                            });
                        }
                        cursor = absolute_offset + grapheme.len();
                        next_offset = Some(cursor);
                        ended_with_break = true;
                        break;
                    }
                    if needs_indent
                        && span.style.inline != crate::markdown::InlineStyle::QuoteMarker
                    {
                        needs_indent = false;
                        if span.style.inline != crate::markdown::InlineStyle::ListMarker
                            && !block.span_in_table(span_index)
                        {
                            // Padding is presentation-only: it shares the following
                            // source boundary and never advances the Markdown cursor.
                            // Leave room for a wide grapheme even on tiny terminals.
                            let indent =
                                usize::from(span.style.hanging_indent).min(width.saturating_sub(2));
                            let padding = indent.saturating_sub(column);
                            if padding > 0 {
                                spans.push(TranscriptSpan {
                                    link: None,
                                    text: " ".repeat(padding),
                                    style: crate::markdown::TranscriptSpanStyle {
                                        inline: crate::markdown::InlineStyle::ListMarker,
                                        ..span.style
                                    },
                                    affinity: SourceAffinity {
                                        source_offset: span.affinity.source_offset,
                                        source_end: span.affinity.source_offset,
                                        output_offset: u32::try_from(absolute_offset)
                                            .unwrap_or(u32::MAX),
                                    },
                                });
                                column += padding;
                            }
                        }
                    }
                    let safe = sanitize_grapheme(grapheme, column);
                    let grapheme_width = UnicodeWidthStr::width(safe.as_str());
                    let space = span.style.block != crate::markdown::BlockStyle::Code
                        && !matches!(
                            span.style.inline,
                            crate::markdown::InlineStyle::ListMarker
                                | crate::markdown::InlineStyle::TableBorder
                        )
                        && grapheme.chars().all(char::is_whitespace);
                    if space && column > 0 {
                        if previous_space {
                            if let Some((offset, _, _)) = &mut word_break {
                                *offset = absolute_offset + grapheme.len();
                            }
                        } else {
                            word_break = Some((
                                absolute_offset + grapheme.len(),
                                spans.len(),
                                spans
                                    .last()
                                    .map_or(0, |span: &TranscriptSpan| span.text.len()),
                            ));
                        }
                    }
                    previous_space = space;
                    row_full_width |= span_full_width;
                    let wrap_width = if row_full_width {
                        width
                    } else {
                        width.min(PROSE_COLUMNS)
                    };
                    if consumed_text && column.saturating_add(grapheme_width) > wrap_width {
                        if let Some((offset, count, last_len)) = word_break {
                            spans.truncate(count);
                            if let Some(last) = spans.last_mut() {
                                last.text.truncate(last_len);
                            }
                            next_offset = Some(offset);
                        } else {
                            next_offset = Some(absolute_offset);
                        }
                        break;
                    }
                    push_styled_span(
                        &mut spans,
                        safe,
                        span.style,
                        SourceAffinity {
                            source_offset: span.affinity.source_offset,
                            source_end: span.affinity.source_end,
                            output_offset: u32::try_from(absolute_offset).unwrap_or(u32::MAX),
                        },
                        span.link.as_ref(),
                    );
                    column = column.saturating_add(grapheme_width);
                    consumed_text = true;
                    cursor = absolute_offset + grapheme.len();
                    advanced = true;
                    if column >= width && span.style.block == crate::markdown::BlockStyle::Code {
                        if let Some(after_break) = snapshot.line_break_end_at(cursor) {
                            cursor = after_break;
                            ended_with_break = true;
                        }
                        next_offset = Some(cursor);
                        break;
                    }
                }
                if next_offset.is_some() {
                    break;
                }
                span_start = span_end;
            }
            if next_offset.is_some() {
                break;
            }
            if cursor < block_end && !advanced {
                cursor = block_end;
            }
            if cursor >= block_end {
                if block_index + 1 < snapshot.document.blocks.len() {
                    next_offset = Some(block_end + 1);
                    ended_with_break = true;
                }
                break;
            }
        }

        let next = match next_offset {
            Some(offset) if offset < snapshot.output_len => Some(RowAnchor {
                entry_id: entry.id,
                position: RowPosition::Markdown(snapshot.position_at(offset)),
            }),
            Some(offset) if ended_with_break && offset == snapshot.output_len => Some(RowAnchor {
                entry_id: entry.id,
                position: RowPosition::Markdown(snapshot.position_at(offset)),
            }),
            _ => self.after_entry_body(transcript, entry),
        };
        ProjectedRow {
            row: TranscriptRow {
                anchor,
                role: entry.role,
                kind: TranscriptRowKind::Content,
                tone: TranscriptRowTone::Assistant,
                spans,
                gutter: RowGutter::None,
                group_gutter: RowGutter::None,
                fold_hint: FoldHint::None,
                fold_arrow: None,
                trailing: None,
                live_timer: false,
                image: None,
            },
            next,
        }
    }

    fn build_image_row(
        &mut self,
        transcript: &Transcript,
        entry: &TranscriptEntry,
        anchor: RowAnchor,
        index: u8,
        row_in_image: u16,
        effective_width: usize,
    ) -> Option<ProjectedRow> {
        let layout = self.image_layout(entry, effective_width);
        let idx = usize::from(index);
        let (meta, cols, height) = layout.get(idx)?;
        let has_gap_below = idx + 1 < layout.len();
        let span_rows = height.saturating_add(u16::from(has_gap_below));
        if row_in_image >= span_rows {
            return None;
        }
        let is_gap = row_in_image == *height;
        let mut row = TranscriptRow::plain(
            anchor,
            entry.role,
            TranscriptRowKind::Image,
            String::new(),
            entry.display_content().len(),
        );
        if !is_gap {
            row.image = Some(ImageRowSpec {
                key: meta.key.clone(),
                index,
                image_row: row_in_image,
                total_rows: *height,
                cols: *cols,
            });
        }
        if entry.role == TranscriptRole::Tool {
            let has_prior_detail =
                self.card_snapshot(entry, effective_width)
                    .is_some_and(|projection| {
                        if self.fold.is_card_expanded(entry) || projection.inline_detail {
                            card_position_after_action(entry, &projection).is_some()
                        } else {
                            projection.error_peek.is_some()
                        }
                    });
            row.gutter = if index == 0 && row_in_image == 0 && !has_prior_detail {
                RowGutter::Connector
            } else {
                RowGutter::Indent
            };
        }
        let next = if row_in_image + 1 < span_rows {
            Some(RowAnchor {
                entry_id: entry.id,
                position: RowPosition::Image {
                    index,
                    row: row_in_image + 1,
                },
            })
        } else if idx + 1 < layout.len() {
            Some(RowAnchor {
                entry_id: entry.id,
                position: RowPosition::Image {
                    index: index + 1,
                    row: 0,
                },
            })
        } else {
            separator_after(&self.fold, &self.image_previews, transcript, entry)
        };
        Some(ProjectedRow { row, next })
    }

    fn previous_anchor(
        &mut self,
        transcript: &Transcript,
        anchor: RowAnchor,
        width: usize,
    ) -> Option<RowAnchor> {
        let verbosity = self.fold.verbosity();
        let entry = transcript.entry(anchor.entry_id)?;
        if verbosity == Verbosity::Low
            && matches!(
                anchor.position,
                RowPosition::Header | RowPosition::TurnActivity
            )
            && let Some(previous) = self.turn_predecessor(transcript, entry, anchor)
        {
            return Some(previous);
        }
        match anchor.position {
            RowPosition::TurnActivity => None,
            RowPosition::Subgroup => Some(RowAnchor {
                entry_id: entry.id,
                position: RowPosition::Header,
            }),
            RowPosition::ReplyLabel => Some(self.before_label_anchor(transcript, entry, width)),
            RowPosition::Header => {
                let previous = shown_before_for(transcript, entry.id, verbosity)?;
                if stacks_flush(&self.fold, &self.image_previews, transcript, previous) {
                    if matches!(previous.kind, TranscriptEntryKind::Message) {
                        return Some(self.last_anchor(transcript, previous, width));
                    }
                    // A flush card follows the previous card's last row directly: walk that
                    // card's rows, from its closed group's line when it has one.
                    if let Some(group) = collapsed_group_start(&self.fold, transcript, previous.id)
                    {
                        return Some(group);
                    }
                    return self.card_anchor_before(transcript, previous, anchor, width);
                }
                Some(
                    if let Some(lead_in) = user_lead_in(transcript, previous, verbosity) {
                        lead_in
                    } else if let Some(lead_out) = user_lead_out(transcript, previous, verbosity) {
                        lead_out
                    } else {
                        // A collapsed group's gap belongs to its last member; walking back from
                        // that gap reaches the group's row.
                        RowAnchor {
                            entry_id: previous.id,
                            position: RowPosition::Spacer,
                        }
                    },
                )
            }
            RowPosition::ThoughtContent(offset) => {
                Some(self.last_thought_row(transcript, entry, width, Some(offset)))
            }
            RowPosition::Evidence(0) => Some(self.last_thought_row(transcript, entry, width, None)),
            RowPosition::Evidence(index) => Some(evidence_anchor(entry, verbosity, index - 1)),
            RowPosition::Content(offset) => {
                let start = 0;
                if offset <= start {
                    return Some(self.before_body_anchor(transcript, entry, width));
                }
                self.content_anchor_before(transcript, entry, offset, width)
            }
            RowPosition::Markdown(position) => {
                if position.output_offset == 0 {
                    return Some(self.before_body_anchor(transcript, entry, width));
                }
                self.content_anchor_before(transcript, entry, position.output_offset, width)
            }
            RowPosition::Card(_) => self.card_anchor_before(transcript, entry, anchor, width),
            RowPosition::Image { index, row } => {
                if row > 0 {
                    return Some(RowAnchor {
                        entry_id: entry.id,
                        position: RowPosition::Image {
                            index,
                            row: row - 1,
                        },
                    });
                }
                if index > 0 {
                    let effective_width = groups_for_row(&self.fold, transcript, entry, anchor)
                        .map_or(width, |groups| {
                            groups.gutter(&self.fold, anchor).remaining_width(width)
                        });
                    let layout = self.image_layout(entry, effective_width);
                    let prev_idx = index - 1;
                    let (_, _, prev_height) = layout.get(usize::from(prev_idx))?;
                    return Some(RowAnchor {
                        entry_id: entry.id,
                        position: RowPosition::Image {
                            index: prev_idx,
                            row: *prev_height,
                        },
                    });
                }
                if !matches!(entry.kind, TranscriptEntryKind::Message) {
                    self.card_anchor_before(transcript, entry, anchor, width)
                } else {
                    Some(self.last_body_anchor(transcript, entry, width))
                }
            }
            RowPosition::UserLeadIn | RowPosition::UserLeadOut => Some(RowAnchor {
                entry_id: entry.id,
                position: RowPosition::Spacer,
            }),
            RowPosition::Spacer if entry.moved_to().is_some() => Some(RowAnchor {
                entry_id: entry.id,
                position: RowPosition::DirectoryChange,
            }),
            RowPosition::Spacer | RowPosition::DirectoryChange if entry.run_summary().is_some() => {
                Some(RowAnchor {
                    entry_id: entry.id,
                    position: RowPosition::RunSummary,
                })
            }
            RowPosition::Spacer | RowPosition::RunSummary | RowPosition::DirectoryChange => {
                Some(self.last_anchor(transcript, entry, width))
            }
        }
    }

    /// An entry's final row: the divider of a move after it, else its run summary when it
    /// closes a turn, else its body's last row.
    fn end_anchor(
        &mut self,
        transcript: &Transcript,
        entry: &TranscriptEntry,
        width: usize,
    ) -> RowAnchor {
        if entry.moved_to().is_some() {
            return RowAnchor {
                entry_id: entry.id,
                position: RowPosition::DirectoryChange,
            };
        }
        if entry.run_summary().is_some() {
            return RowAnchor {
                entry_id: entry.id,
                position: RowPosition::RunSummary,
            };
        }
        self.last_anchor(transcript, entry, width)
    }

    /// Whether `entry` is a card showing result rows, expanded or as an inline diff preview.
    /// Its last row is then a result row, which links on to a spacer rather than the next card.
    fn content_anchor_before(
        &mut self,
        transcript: &Transcript,
        entry: &TranscriptEntry,
        target: usize,
        width: usize,
    ) -> Option<RowAnchor> {
        let content_start = 0;
        let width = width.max(1);
        let target_position = self.position_for_offset(entry, target, width);
        let target_key = self.row_key(entry, width, target_position);
        if let Some(previous) = self.predecessors.get(&target_key).copied() {
            return Some(previous);
        }
        let furthest_key = (entry.id, entry.layout_epoch(), uses_markdown(entry), width);
        let candidate_start = self
            .furthest_content
            .get(&furthest_key)
            .and_then(|anchor| {
                if matches!(anchor.position, RowPosition::Markdown(_)) != uses_markdown(entry) {
                    return None;
                }
                let offset = row_position_offset(anchor.position)?;
                (content_start..target).contains(&offset).then_some(offset)
            })
            .unwrap_or(content_start);
        let mut anchor = RowAnchor {
            entry_id: entry.id,
            position: self.position_for_offset(entry, candidate_start, width),
        };
        let mut previous = anchor;
        loop {
            let cached = self.row_at(transcript, anchor, width)?;
            let Some(next) = cached.next else {
                return Some(previous);
            };
            match row_position_offset(next.position) {
                Some(offset) if offset < target => {
                    previous = next;
                    anchor = next;
                }
                Some(offset) if offset == target => return Some(anchor),
                Some(_) => return Some(anchor),
                None if matches!(
                    next.position,
                    RowPosition::Image { .. }
                        | RowPosition::Spacer
                        | RowPosition::RunSummary
                        | RowPosition::DirectoryChange
                ) =>
                {
                    return Some(anchor);
                }
                None => return Some(previous),
            }
        }
    }

    fn card_anchor_before(
        &mut self,
        transcript: &Transcript,
        entry: &TranscriptEntry,
        target: RowAnchor,
        width: usize,
    ) -> Option<RowAnchor> {
        let target_key = self.row_key(entry, width, target.position);
        if let Some(previous) = self.predecessors.get(&target_key).copied()
            && self
                .row_at(transcript, previous, width)
                .is_some_and(|cached| cached.next == Some(target))
        {
            return Some(previous);
        }
        let mut current = RowAnchor {
            entry_id: entry.id,
            position: RowPosition::Header,
        };
        loop {
            let cached = self.row_at(transcript, current, width)?;
            let next = cached.next?;
            if next == target {
                return Some(current);
            }
            if next.entry_id != entry.id
                || matches!(
                    next.position,
                    RowPosition::Spacer | RowPosition::RunSummary | RowPosition::DirectoryChange
                )
            {
                return Some(current);
            }
            current = next;
        }
    }

    /// Prose follows the speaker row. A working note follows activity directly.
    fn before_body_anchor(
        &mut self,
        transcript: &Transcript,
        entry: &TranscriptEntry,
        width: usize,
    ) -> RowAnchor {
        reply_label_anchor(entry, self.fold.verbosity())
            .unwrap_or_else(|| self.before_label_anchor(transcript, entry, width))
    }

    fn before_label_anchor(
        &mut self,
        transcript: &Transcript,
        entry: &TranscriptEntry,
        width: usize,
    ) -> RowAnchor {
        match entry.searches().len() {
            0 => self.last_thought_row(transcript, entry, width, None),
            searches => evidence_anchor(entry, self.fold.verbosity(), searches - 1),
        }
    }

    /// Walk the expanded thought up to the requested offset or the end. A
    /// collapsed or absent thought leaves only the entry's leading row.
    fn last_thought_row(
        &mut self,
        transcript: &Transcript,
        entry: &TranscriptEntry,
        width: usize,
        before: Option<usize>,
    ) -> RowAnchor {
        let verbosity = self.fold.verbosity();
        let mut current = RowAnchor {
            entry_id: entry.id,
            position: RowPosition::Header,
        };
        if !thought_shows(entry, verbosity) || !self.fold.is_thought_expanded(entry.id) {
            return current;
        }
        while let Some(next) = self
            .row_at(transcript, current, width)
            .and_then(|row| row.next)
            && let RowPosition::ThoughtContent(offset) = next.position
            && before.is_none_or(|limit| offset < limit)
        {
            current = next;
        }
        current
    }

    fn last_anchor(
        &mut self,
        transcript: &Transcript,
        entry: &TranscriptEntry,
        width: usize,
    ) -> RowAnchor {
        if !matches!(entry.kind, TranscriptEntryKind::Message) {
            if let Some(start) = collapsed_group_start(&self.fold, transcript, entry.id) {
                return start;
            }
            let mut current = RowAnchor {
                entry_id: entry.id,
                position: RowPosition::Header,
            };
            loop {
                let Some(cached) = self.row_at(transcript, current, width) else {
                    return current;
                };
                let Some(next) = cached.next else {
                    return current;
                };
                if next.entry_id != entry.id
                    || matches!(
                        next.position,
                        RowPosition::Spacer
                            | RowPosition::RunSummary
                            | RowPosition::DirectoryChange
                    )
                {
                    return current;
                }
                current = next;
            }
        }
        if self.entry_images_enabled(transcript, entry) {
            let layout = self.image_layout(entry, width);
            if let Some((_, _, height)) = layout.last() {
                return RowAnchor {
                    entry_id: entry.id,
                    position: RowPosition::Image {
                        index: u8::try_from(layout.len() - 1).unwrap_or(0),
                        row: height.saturating_sub(1),
                    },
                };
            }
        }
        self.last_body_anchor(transcript, entry, width)
    }

    fn last_body_anchor(
        &mut self,
        transcript: &Transcript,
        entry: &TranscriptEntry,
        width: usize,
    ) -> RowAnchor {
        if reply_lead_for(entry, self.fold.verbosity()) == ReplyLead::Working {
            return RowAnchor {
                entry_id: entry.id,
                position: RowPosition::Header,
            };
        }
        if hides_body(entry) {
            return self.before_body_anchor(transcript, entry, width);
        }
        let (target, ends_with_break) = if uses_markdown(entry) {
            let snapshot = self.markdown_snapshot(entry, width);
            (snapshot.output_len, snapshot.ends_with_line_break())
        } else {
            let content = entry.display_content();
            (content.len(), ends_with_line_break(content))
        };
        if target == 0 || ends_with_break {
            return RowAnchor {
                entry_id: entry.id,
                position: self.position_for_offset(entry, target, width),
            };
        }
        self.content_anchor_before(transcript, entry, target, width)
            .unwrap_or(RowAnchor {
                entry_id: entry.id,
                position: self.position_for_offset(entry, 0, width),
            })
    }

    fn insert(&mut self, key: RowKey, value: CachedRow) {
        if self.rows.contains_key(&key) {
            return;
        }

        self.retained_bytes = self
            .retained_bytes
            .saturating_add(value.row.retained_bytes());
        if let Some(offset) = row_position_offset(value.row.anchor.position) {
            let furthest_key = (key.entry_id, key.layout_epoch, key.markdown, key.width);
            let should_replace = self
                .furthest_content
                .get(&furthest_key)
                .is_none_or(|anchor| {
                    row_position_offset(anchor.position).is_some_and(|current| offset > current)
                });
            if should_replace {
                self.furthest_content.insert(furthest_key, value.row.anchor);
            }
        }
        if let Some(next) = value.next.filter(|next| next.entry_id == key.entry_id) {
            self.predecessors.insert(
                RowKey {
                    position: next.position,
                    ..key
                },
                value.row.anchor,
            );
        }
        self.insertion_order.push_back(key);
        self.rows.insert(key, value);
        while self.rows.len() > CACHE_MAX_ROWS || self.retained_bytes > CACHE_MAX_BYTES {
            let Some(oldest) = self.insertion_order.pop_front() else {
                break;
            };
            if let Some(removed) = self.rows.remove(&oldest) {
                self.retained_bytes = self
                    .retained_bytes
                    .saturating_sub(removed.row.retained_bytes());
                self.remove_indexes(oldest, &removed);
            }
        }
    }

    /// Keep surviving entry interiors while rebuilding links across history boundaries.
    ///
    /// A history page splices into the transcript and leaves surviving entries with their
    /// identifiers intact, so their interior rows, markdown snapshots, and card projections stay
    /// valid. Terminal rows and separators depend on neighboring entries, whose identities can
    /// change without revising the surviving entry.
    /// Rebuilding the whole cache on every page instead re-laid out the viewport at exactly the
    /// moment a paging round trip had already stalled scrolling.
    pub(crate) fn retain_entries(&mut self, transcript: &Transcript) {
        self.turns.retain_entries(transcript);
        let live = |entry_id| transcript.entry(entry_id).is_some();
        self.rows.retain(|key, cached| {
            live(key.entry_id)
                && cached.next.is_some_and(|next| {
                    next.entry_id == key.entry_id
                        && !matches!(
                            next.position,
                            RowPosition::Spacer
                                | RowPosition::UserLeadIn
                                | RowPosition::UserLeadOut
                                | RowPosition::RunSummary
                                | RowPosition::DirectoryChange
                        )
                })
        });
        let rows = &self.rows;
        self.predecessors.retain(|key, previous| {
            rows.contains_key(&RowKey {
                position: previous.position,
                ..*key
            })
        });
        self.furthest_content.retain(|key, _| live(key.0));
        self.markdown.retain(|key, _| live(key.entry_id));
        self.cards.retain(|key, _| live(key.entry_id));
        let rows = &self.rows;
        self.insertion_order.retain(|key| rows.contains_key(key));
        let markdown = &self.markdown;
        self.markdown_order.retain(|key| markdown.contains_key(key));
        let cards = &self.cards;
        self.card_order.retain(|key| cards.contains_key(key));
        self.retained_bytes = self
            .rows
            .values()
            .map(|cached| cached.row.retained_bytes())
            .sum();
        self.markdown_retained_bytes = self
            .markdown
            .values()
            .map(|entry| entry.retained_bytes)
            .sum();
        self.card_retained_bytes = self.cards.values().map(|card| card.retained_bytes()).sum();
    }

    fn remove_indexes(&mut self, key: RowKey, cached: &CachedRow) {
        if let Some(next) = cached.next.filter(|next| next.entry_id == key.entry_id) {
            let predecessor_key = RowKey {
                position: next.position,
                ..key
            };
            if self.predecessors.get(&predecessor_key) == Some(&cached.row.anchor) {
                self.predecessors.remove(&predecessor_key);
            }
        }
        let furthest_key = (key.entry_id, key.layout_epoch, key.markdown, key.width);
        if self.furthest_content.get(&furthest_key) == Some(&cached.row.anchor) {
            self.furthest_content.remove(&furthest_key);
        }
    }
}

fn action_tone(card: &crate::tool_cards::ToolCardSnapshot) -> TranscriptRowTone {
    TranscriptRowTone::Action(card.action_kind().into(), ActionMark::for_card(card))
}

fn approval_note(card: &crate::tool_cards::ToolCardSnapshot) -> Option<&str> {
    card.approval_note.as_deref().or_else(|| {
        card.auto_approved.then_some(if card.name == "bash" {
            "Auto-approved: command review"
        } else {
            "Auto-approved: workspace edit"
        })
    })
}

fn tool_action_projection(
    card: &crate::tool_cards::ToolCardSnapshot,
) -> (String, usize, usize, usize, crate::markdown::InlineStyle) {
    let marker = ActionMark::for_card(card).marker();
    let label = card.action_verb();
    let label_end = marker.len() + label.len();
    let argument_start = if card.action_label.is_some()
        || card.mcp_target().is_some()
        || (card.arguments_available && !card.action_arguments.is_empty())
    {
        label_end.saturating_add(ACTION_GAP.len())
    } else {
        usize::MAX
    };
    let argument_style = match card.name.as_str() {
        "bash" => crate::markdown::InlineStyle::ToolCommand,
        "read" | "ls" | "edit" | "write" => crate::markdown::InlineStyle::ToolPath,
        _ => crate::markdown::InlineStyle::ToolArgument,
    };
    let mut rest = if let Some(target) = card
        .mcp_target()
        .filter(|_| card.arguments_available && !card.has_friendly_action_label())
    {
        let subject = card.action_line_arguments();
        if subject.is_empty() {
            target
        } else {
            format!("{target} · {subject}")
        }
    } else if card.arguments_available {
        card.action_line_arguments()
    } else {
        // `action()` separates its parts with two spaces; the row uses the verb gap.
        let action = card.action();
        action
            .strip_prefix(card.chip_label().as_str())
            .map(|rest| rest.strip_prefix("  ").unwrap_or(rest).to_owned())
            .unwrap_or_default()
    };
    if let Some(note) = approval_note(card) {
        rest.push_str(" · ");
        rest.push_str(note);
    }
    (
        if rest.is_empty() {
            format!("{marker}{label}")
        } else {
            format!("{marker}{label}{ACTION_GAP}{rest}")
        },
        marker.len(),
        label_end,
        argument_start,
        argument_style,
    )
}

/// Script lines an opened script card shows before `+ N more lines`.
const SCRIPT_PREVIEW_LINES: usize = 4;
/// Call rows an opened script card shows before `… N more calls`.
const SCRIPT_CALL_ROWS: usize = 12;
/// Lines of what a script returned an opened card shows before `+ N more lines`.
const SCRIPT_RETURN_LINES: usize = 8;

/// A codemode script's card: `Ran codemode: <title> · 9 calls · read ×7, grep ×2` on its
/// action line, and when opened, the start of the script, one row per call it made
/// (a run of the same tool on one row), then what it returned or why it failed.
fn script_projection(card: &crate::tool_cards::ToolCardSnapshot) -> CardProjection {
    let script = card
        .script
        .as_deref()
        .expect("script projection is only built for script cards");
    let (mut action, action_marker_end, action_label_end, action_argument_start, _) =
        tool_action_projection(card);
    let tally = script.tally();
    let tally_start = push_status_note(&mut action, (!tally.is_empty()).then_some(tally.as_str()));
    let (status_start, approval_tag_start) = push_tool_state(&mut action, card);
    let suffix_start = tally_start.min(status_start);
    let mut detail = String::new();
    let mut detail_tones = Vec::new();
    let mut detail_syntax = Vec::new();
    let mut detail_gutters = Vec::new();
    match script.host {
        crate::script_card::NestedHost::Verification => {}
        crate::script_card::NestedHost::Script => push_script_preview(
            &mut detail,
            &mut detail_syntax,
            &mut detail_gutters,
            &script.code,
        ),
        crate::script_card::NestedHost::Subagent => push_task_preview(&mut detail, &script.code),
    }
    push_script_calls(&mut detail, &mut detail_tones, card, script);
    match card.status {
        ToolStatus::Requested | ToolStatus::Running if card.progress_sequence > 0 => {
            let lines: Vec<&str> = card.retained_output.text.lines().collect();
            let start = lines.len().saturating_sub(SCRIPT_RETURN_LINES);
            if start > 0 || card.retained_output.dropped_bytes > 0 {
                push_detail_row(&mut detail, "Earlier output omitted");
            }
            for (index, line) in lines[start..].iter().enumerate() {
                let label = if index == 0 { "Output   " } else { "         " };
                push_detail_row(&mut detail, &format!("{label}{}", line.trim_end()));
            }
        }
        ToolStatus::Done => {
            // Its first lines under `Returned`, aligned after the label; the rest
            // counted, since the card keeps only the start of a long result.
            let returned = script_returned(&card.retained_output.text);
            for (index, line) in returned.iter().take(SCRIPT_RETURN_LINES).enumerate() {
                let label = match (index, script.host) {
                    (0, crate::script_card::NestedHost::Verification) => "Results  ",
                    (0, crate::script_card::NestedHost::Script) => "Returned ",
                    (0, crate::script_card::NestedHost::Subagent) => "Reported ",
                    _ => "         ",
                };
                push_detail_row(&mut detail, &format!("{label}{}", line.trim_end()));
            }
            let more = returned.len().saturating_sub(SCRIPT_RETURN_LINES);
            if more > 0 {
                let noun = if more == 1 { "line" } else { "lines" };
                push_detail_row(&mut detail, &format!("         + {more} more {noun}"));
            }
        }
        ToolStatus::Error => {
            let start = detail.len();
            for line in failure_rows(&card.retained_output.text) {
                push_detail_row(&mut detail, line);
            }
            if detail.len() > start {
                detail_tones.push(CardDetailTone {
                    start,
                    end: detail.len(),
                    tone: TranscriptRowTone::Error,
                    diff_key: None,
                });
            }
        }
        _ => {}
    }
    CardProjection {
        action,
        action_marker_end,
        action_label_end,
        action_argument_start,
        action_argument_style: crate::markdown::InlineStyle::ToolArgument,
        action_link: None,
        action_syntax: Vec::new(),
        // A script that never ran, or failed without output, says why on its own row.
        metadata: if card.retained_output.text.trim().is_empty() {
            card.detail.clone()
        } else {
            String::new()
        },
        detail,
        detail_base: 0,
        detail_tones,
        detail_emphasis: Vec::new(),
        detail_syntax,
        detail_gutters,
        action_suffix_start: suffix_start,
        approval_tag_start,
        inline_detail: false,
        omission: None,
        omission_before_detail: false,
        output_toggle: false,
        footer: None,
        framed: false,
        action_tone: action_tone(card),
        error_peek: ErrorPeek::of(card),
    }
}

/// Append one row to an opened card's detail.
fn push_detail_row(detail: &mut String, row: &str) {
    if !detail.is_empty() {
        detail.push('\n');
    }
    detail.push_str(row);
}

/// The first lines of a subagent's task, as written, then how many more there are.
fn push_task_preview(detail: &mut String, task: &str) {
    let lines: Vec<&str> = task.lines().collect();
    for line in lines.iter().take(SCRIPT_PREVIEW_LINES) {
        push_detail_row(detail, line.trim_end());
    }
    let more = lines.len().saturating_sub(SCRIPT_PREVIEW_LINES);
    if more > 0 {
        let noun = if more == 1 { "line" } else { "lines" };
        push_detail_row(detail, &format!("+ {more} more {noun}"));
    }
}

/// The script's first lines, numbered and highlighted as Python, then how many
/// more there are.
fn push_script_preview(
    detail: &mut String,
    syntax: &mut Vec<crate::syntax::SyntaxToken>,
    gutters: &mut Vec<std::ops::Range<usize>>,
    code: &str,
) {
    let lines: Vec<&str> = code.lines().collect();
    if lines.is_empty() {
        return;
    }
    let shown = &lines[..lines.len().min(SCRIPT_PREVIEW_LINES)];
    let width = lines.len().to_string().len();
    let source = shown.join("\n");
    let tokens = crate::syntax::highlight_fence("python", &source)
        .map(|highlight| highlight.tokens)
        .unwrap_or_default();
    let mut source_start = 0;
    for (index, line) in shown.iter().enumerate() {
        let prefix = format!("{:>width$} ", index + 1);
        push_detail_row(detail, &prefix);
        let gutter_end = detail.len();
        gutters.push(gutter_end - prefix.len()..gutter_end);
        detail.push_str(line);
        // The highlighter saw the shown lines joined; move each token onto its row.
        let source_end = source_start + line.len();
        for token in &tokens {
            let start = token.range.start.max(source_start);
            let end = token.range.end.min(source_end);
            if start < end {
                syntax.push(crate::syntax::SyntaxToken {
                    range: gutter_end + (start - source_start)..gutter_end + (end - source_start),
                    class: token.class,
                });
            }
        }
        source_start = source_end + 1;
    }
    let more = lines.len() - shown.len();
    if more > 0 {
        let noun = if more == 1 { "line" } else { "lines" };
        push_detail_row(detail, &format!("+ {more} more {noun}"));
    }
}

/// One row per call the script made, or per run of calls to the same tool that
/// ended the same way; a failed call keeps its own row and says why.
fn push_script_calls(
    detail: &mut String,
    tones: &mut Vec<CardDetailTone>,
    card: &crate::tool_cards::ToolCardSnapshot,
    script: &crate::script_card::ScriptCard,
) {
    use crate::script_card::ScriptCallState;
    let mut rows = 0;
    let mut index = 0;
    let calls = &script.calls;
    while index < calls.len() {
        let call = &calls[index];
        let call_verb = script_call_verb(call);
        let mut run = 1;
        if !matches!(
            call.state,
            ScriptCallState::Failed | ScriptCallState::Denied
        ) {
            while calls.get(index + run).is_some_and(|next| {
                next.tool == call.tool
                    && next.state == call.state
                    && script_call_verb(next) == call_verb
            }) {
                run += 1;
            }
        }
        if rows == SCRIPT_CALL_ROWS {
            let rest = calls.len() - index + usize::try_from(script.omitted).unwrap_or(usize::MAX);
            push_detail_row(detail, &format!("… {rest} more calls"));
            return;
        }
        let start = detail.len() + usize::from(!detail.is_empty());
        let mut row = script_call_action(card, call);
        if run > 1 {
            row.push_str(&format!(" · +{} more {}", run - 1, call_noun(&call.tool)));
        }
        match call.state {
            ScriptCallState::Failed | ScriptCallState::Denied => {
                if let Some(error) = &call.error {
                    row.push_str(" · ");
                    row.push_str(error);
                }
            }
            ScriptCallState::Unfinished => {
                row.push_str(" · ");
                row.push_str(script.host.ended_first_note());
            }
            ScriptCallState::Running | ScriptCallState::Done => {}
        }
        if let Some(duration) = call.duration_ms.filter(|_| run == 1) {
            row.push(' ');
            row.push_str(&crate::tool_cards::format_duration(u64::from(duration)));
        }
        push_detail_row(detail, &row);
        let tone = match call.state {
            ScriptCallState::Failed => Some(TranscriptRowTone::Error),
            ScriptCallState::Denied => Some(TranscriptRowTone::Warning),
            ScriptCallState::Unfinished => Some(TranscriptRowTone::Muted),
            ScriptCallState::Running | ScriptCallState::Done => None,
        };
        if let Some(tone) = tone {
            tones.push(CardDetailTone {
                start,
                end: detail.len(),
                tone,
                diff_key: None,
            });
        }
        rows += 1;
        index += run;
    }
    if script.omitted > 0 {
        push_detail_row(detail, &format!("… {} more calls", script.omitted));
    }
}

fn script_call_verb(call: &crate::script_card::ScriptCall) -> Option<crate::tool_cards::Verb> {
    if !call.arguments.is_object() {
        return None;
    }
    let input = crate::tool_cards::ToolCallInput {
        call_id: call.call_id.clone(),
        name: call.tool.clone(),
        arguments: call.arguments.clone(),
        detail_source: crate::tool_detail::ToolDetailSource::None,
    };
    crate::tool_cards::ToolCardSnapshot::requested(&input, ToolStatus::Done).verb()
}

/// A call's row as a direct call of the same tool would read: its mark, verb and
/// what it acted on, relative to the script's own folder.
pub(crate) fn script_call_action(
    card: &crate::tool_cards::ToolCardSnapshot,
    call: &crate::script_card::ScriptCall,
) -> String {
    use crate::script_card::ScriptCallState;
    let status = match call.state {
        ScriptCallState::Running => ToolStatus::Running,
        ScriptCallState::Done => ToolStatus::Done,
        ScriptCallState::Failed => ToolStatus::Error,
        ScriptCallState::Denied => ToolStatus::Denied,
        ScriptCallState::Unfinished => ToolStatus::Cancelled,
    };
    let input = crate::tool_cards::ToolCallInput {
        call_id: call.call_id.clone(),
        name: call.tool.clone(),
        arguments: if call.arguments.is_object() {
            call.arguments.clone()
        } else {
            serde_json::Value::Object(serde_json::Map::new())
        },
        detail_source: crate::tool_detail::ToolDetailSource::None,
    };
    let mut row_card = crate::tool_cards::ToolCardSnapshot::requested(&input, status);
    row_card.display_base.clone_from(&card.display_base);
    row_card.auto_approved = call.auto_approved;
    row_card.approval_note.clone_from(&call.approval_note);
    if !call.arguments.is_object() {
        row_card.arguments_available = false;
        row_card.action_label = None;
    }
    let mut action = if !call.arguments.is_object() {
        // Its arguments were too large to keep: name the tool alone.
        let target = row_card.mcp_target().map(|target| format!(" {target}"));
        format!(
            "{}{}{}{}",
            ActionMark::from(status).marker(),
            row_card.action_verb(),
            target.unwrap_or_default(),
            approval_note(&row_card)
                .map(|note| format!(" · {note}"))
                .unwrap_or_default(),
        )
    } else {
        tool_action_projection(&row_card).0
    };
    if status == ToolStatus::Denied {
        push_status_note(&mut action, Some("denied"));
    } else if status == ToolStatus::Error && call.failure_code.is_some() {
        let reason = crate::tool_presentation::inline_failure_reason(
            &call.tool,
            None,
            call.failure_code.as_deref(),
            None,
        );
        push_status_note(&mut action, reason.as_deref());
    }
    action
}

/// What `+N more` counts for a run of calls to one tool.
fn call_noun(tool: &str) -> &'static str {
    match tool {
        "read" => "reads",
        "grep" | "find" => "searches",
        "ls" => "listings",
        _ => "calls",
    }
}

/// Syntax classes for a shell command on its action line, which starts at
/// `argument_start`, offset into `action`. Other tools, and commands the highlighter
/// declines, get none.
fn shell_action_syntax(
    card: &crate::tool_cards::ToolCardSnapshot,
    action: &str,
    argument_start: usize,
) -> Vec<crate::syntax::SyntaxToken> {
    if card.name != "bash" {
        return Vec::new();
    }
    let Some(command) = action.get(argument_start..) else {
        return Vec::new();
    };
    crate::syntax::highlight_fence("bash", command).map_or_else(
        |_| Vec::new(),
        |highlight| {
            highlight
                .tokens
                .into_iter()
                .map(|mut token| {
                    token.range =
                        argument_start + token.range.start..argument_start + token.range.end;
                    token
                })
                .collect()
        },
    )
}

const APPROVAL_TAG: &str = " awaiting approval ";

/// Protect the whole suffix when clipping, but colour only the padded words.
fn push_approval_tag(action: &mut String) -> usize {
    action.push_str("  ");
    let start = action.len();
    action.push_str(APPROVAL_TAG);
    start
}

fn push_tool_state(
    action: &mut String,
    card: &crate::tool_cards::ToolCardSnapshot,
) -> (usize, Option<usize>) {
    if card.status == ToolStatus::AwaitingApproval {
        (action.len(), Some(push_approval_tag(action)))
    } else {
        (
            push_status_note(action, card.status_note().or(card.live_line())),
            None,
        )
    }
}

/// Close an action line with its status note, such as ` · denied`. Returns where the
/// note starts, so a truncated row keeps it whole, or `usize::MAX` without one.
fn push_status_note(action: &mut String, note: Option<&str>) -> usize {
    let Some(note) = note else {
        return usize::MAX;
    };
    let start = action.len();
    action.push_str(" · ");
    action.push_str(note);
    start
}

/// Name the images a tool returned at the end of its action line, such as
/// `[image 640×480 png]`, or how many there are when it returned several. Returns
/// where the note starts, like [`push_status_note`], or `usize::MAX` without images.
fn push_image_note(action: &mut String, images: &[String]) -> usize {
    let start = action.len();
    match images {
        [] => return usize::MAX,
        [image] => {
            action.push_str("  ");
            action.push_str(image);
        }
        images => action.push_str(&format!("  [{} images]", images.len())),
    }
    start
}

fn expanded_action_metadata(card: &crate::tool_cards::ToolCardSnapshot) -> Option<String> {
    if card.has_friendly_action_label()
        && let Some(target) = card.mcp_target()
    {
        return Some(if card.action_arguments.is_empty() {
            target
        } else {
            format!("{target} · {}", card.action_arguments)
        });
    }
    (!card.action_arguments.is_empty() && card.action_line_arguments() != card.action_arguments)
        .then(|| card.action_arguments.clone())
}

fn retained_diff(entry: &TranscriptEntry) -> Option<&ToolDetailPresentation> {
    let DetailAvailability::LiveRetained(detail) = &entry.tool_card()?.structured_detail else {
        return None;
    };
    crate::diff_review::is_diff(detail).then_some(detail)
}

fn card_projection(
    entry: &TranscriptEntry,
    expanded_output: bool,
    diff_preview: crate::diff_card::Preview,
) -> Option<CardProjection> {
    match &entry.kind {
        TranscriptEntryKind::Message => None,
        TranscriptEntryKind::Tool(card) if card.script.is_some() => Some(script_projection(card)),
        TranscriptEntryKind::Tool(card) => {
            let (
                mut action,
                action_marker_end,
                action_label_end,
                action_argument_start,
                action_argument_style,
            ) = tool_action_projection(card);
            let action_link = card_file_link(card);
            let action_syntax = shell_action_syntax(card, &action, action_argument_start);
            let (status_start, approval_tag_start) = push_tool_state(&mut action, card);
            let note_start = status_start.min(push_image_note(&mut action, &card.images));
            if let DetailAvailability::LiveRetained(detail) = &card.structured_detail {
                let diff = crate::diff_review::is_diff(detail);
                let inline_detail =
                    diff && !matches!(diff_preview, crate::diff_card::Preview::Bounded { .. });
                let mut action_suffix_start = note_start;
                let (preview, detail_tones, detail_emphasis, detail_syntax, detail_gutters) =
                    if diff {
                        // The action line already names the file; carry the change counts
                        // there instead of a separate `M path +N -M` heading row.
                        action_suffix_start = action_suffix_start.min(action.len());
                        push_diff_summary(&mut action, detail, diff_preview);
                        let preview = crate::diff_card::preview(detail, diff_preview);
                        let tones = preview
                            .tones
                            .into_iter()
                            .map(|(range, tone, diff_key)| CardDetailTone {
                                start: range.start,
                                end: range.end,
                                tone,
                                diff_key,
                            })
                            .collect();
                        (
                            preview.text,
                            tones,
                            preview.emphasis,
                            preview.syntax,
                            preview.gutters,
                        )
                    } else {
                        let (preview, tones) = structured_card_preview(detail);
                        (preview, tones, Vec::new(), Vec::new(), Vec::new())
                    };
                return Some(CardProjection {
                    action,
                    action_marker_end,
                    action_label_end,
                    action_argument_start,
                    action_argument_style,
                    action_link,
                    metadata: String::new(),
                    detail: preview,
                    detail_base: 0,
                    detail_tones,
                    detail_emphasis,
                    detail_syntax,
                    detail_gutters,
                    action_suffix_start,
                    approval_tag_start,
                    inline_detail,
                    omission: None,
                    omission_before_detail: false,
                    output_toggle: false,
                    footer: None,
                    framed: false,
                    action_tone: action_tone(card),
                    action_syntax: action_syntax.clone(),
                    error_peek: ErrorPeek::of(card),
                });
            }
            let tail_preview = card.status == ToolStatus::Error
                || (matches!(card.status, ToolStatus::Done | ToolStatus::Running)
                    && card.name == "bash")
                || (card.user_shell
                    && card.status == ToolStatus::Cancelled
                    && !card.retained_output.text.is_empty());
            let mut retained_preview = if tail_preview {
                card.retained_output.preview_tail()
            } else {
                card.retained_output.preview_head()
            };
            let mut metadata = if card.detail == retained_preview.text {
                String::new()
            } else {
                card.detail.clone()
            };
            if let Some(action_meta) = expanded_action_metadata(card) {
                metadata = if metadata.is_empty() {
                    action_meta
                } else {
                    format!("{action_meta}\n{metadata}")
                };
            }
            let shown_output_bytes = retained_preview.text.len() as u64;
            let omitted = card
                .retained_output
                .source_bytes
                .saturating_sub(shown_output_bytes);
            // Shell output reads as a framed block: what scrolled away above, the
            // tail, and the exit status below once it finishes. While the command
            // runs, the note says the tail is still moving.
            let framed = tail_preview && card.name == "bash";
            let (omission, output_toggle) = if framed {
                output_omission(
                    &card.retained_output,
                    &retained_preview,
                    card.backend_truncated,
                    card.status == ToolStatus::Running,
                    expanded_output,
                )
            } else {
                (
                    card_omission(omitted, card.backend_truncated, tail_preview),
                    false,
                )
            };
            if output_toggle && expanded_output {
                retained_preview = card.retained_output.clone();
            }
            let mut detail = retained_preview.text.clone();
            let mut detail_base = if tail_preview {
                usize::try_from(retained_preview.base_offset).unwrap_or(usize::MAX)
            } else {
                0
            };
            let footer = if card.user_shell && card.status.terminal() {
                if card.exit_code.is_some() || !card.retained_output.text.is_empty() {
                    let tag = if card.attached_to_prompt {
                        "attached to next prompt"
                    } else {
                        "local · Alt+S to attach"
                    };
                    Some(match card.exit_code {
                        Some(code) => format!("exit {code} · {tag}"),
                        None => tag.to_owned(),
                    })
                } else {
                    None
                }
            } else {
                card.exit_code
                    .filter(|_| framed)
                    .map(|code| format!("exit {code}"))
            };
            if let Some(code) = card
                .exit_code
                .filter(|_| framed && retained_preview.base_offset == 0)
            {
                // The footer names the exit status, so the envelope opening the
                // output is dropped; offsets stay those of the retained output.
                let status = format!("Command exited with code {code}");
                if let Some(rest) = detail.strip_prefix(&status) {
                    let sep_len = if rest.starts_with('\n') {
                        1
                    } else if rest.starts_with(": ") {
                        2
                    } else {
                        0
                    };
                    let stripped = status.len() + sep_len;
                    detail = detail[stripped..].to_owned();
                    detail_base += stripped;
                }
            }
            let detail_tones = if framed && !detail.is_empty() {
                vec![CardDetailTone {
                    start: 0,
                    end: detail.len(),
                    tone: TranscriptRowTone::Surface,
                    diff_key: None,
                }]
            } else {
                Vec::new()
            };
            Some(CardProjection {
                action_link,
                action,
                action_marker_end,
                action_label_end,
                action_argument_start,
                action_argument_style,
                metadata,
                detail,
                detail_base,
                detail_tones,
                detail_emphasis: Vec::new(),
                detail_syntax: Vec::new(),
                detail_gutters: Vec::new(),
                action_suffix_start: note_start,
                approval_tag_start,
                inline_detail: card.user_shell,
                omission,
                omission_before_detail: tail_preview,
                output_toggle,
                footer,
                framed,
                action_tone: action_tone(card),
                action_syntax: action_syntax.clone(),
                error_peek: ErrorPeek::of(card),
            })
        }
        TranscriptEntryKind::Process(card) => {
            let mut preview = card.preview();
            let (omission, output_toggle) = output_omission(
                &card.retained_output,
                &preview,
                card.backend_truncated || card.backend_dropped_bytes > 0,
                matches!(
                    card.display_state,
                    ProcessDisplayState::Running | ProcessDisplayState::Polling
                ),
                expanded_output,
            );
            if output_toggle && expanded_output {
                preview = card.retained_output.clone();
            }
            let mark = if card.empty_search() {
                ActionMark::Done
            } else {
                ActionMark::from(card.display_state.status())
            };
            let marker = mark.marker();
            let mut action = format!(
                "{marker}{PROCESS_LABEL}{ACTION_GAP}{}",
                card.task_label.as_deref().unwrap_or("command")
            );
            let (note_start, approval_tag_start) = match card.display_state {
                ProcessDisplayState::PollAwaitingApproval
                | ProcessDisplayState::CancelAwaitingApproval => {
                    let operation =
                        if card.display_state == ProcessDisplayState::PollAwaitingApproval {
                            "poll"
                        } else {
                            "cancel"
                        };
                    let start = push_status_note(&mut action, Some(operation));
                    (start, Some(push_approval_tag(&mut action)))
                }
                _ => (push_status_note(&mut action, card.status_note()), None),
            };
            // Background output has no completion line, so the row names the exit code.
            let exit = card
                .exit_code
                .filter(|code| *code != 0 || card.masked_exit())
                .map(|code| format!("exit {code}"));
            let exit_start = push_status_note(&mut action, exit.as_deref());
            let mut metadata = card.action();
            if let Some(code) = card.exit_code {
                metadata.push_str(&format!(" · exit {code}"));
            }
            let detail_tones = vec![CardDetailTone {
                start: 0,
                end: preview.text.len(),
                tone: TranscriptRowTone::Surface,
                diff_key: None,
            }];
            Some(CardProjection {
                action_link: None,
                action,
                action_marker_end: marker.len(),
                action_label_end: marker.len() + PROCESS_LABEL.len(),
                action_argument_start: usize::MAX,
                action_argument_style: crate::markdown::InlineStyle::Normal,
                metadata,
                detail: preview.text,
                detail_base: usize::try_from(preview.base_offset).unwrap_or(usize::MAX),
                detail_tones,
                detail_emphasis: Vec::new(),
                detail_syntax: Vec::new(),
                detail_gutters: Vec::new(),
                action_suffix_start: note_start.min(exit_start),
                approval_tag_start,
                inline_detail: false,
                omission,
                omission_before_detail: true,
                output_toggle,
                footer: None,
                framed: true,
                action_tone: TranscriptRowTone::Action(ActionFamily::Execution, mark),
                action_syntax: Vec::new(),
                error_peek: None,
            })
        }
    }
}

/// Keep counts last for inline cards so they can align at the right edge.
fn push_diff_summary(
    action: &mut String,
    detail: &ToolDetailPresentation,
    preview: crate::diff_card::Preview,
) {
    use crate::diff_card::Preview;
    if matches!(preview, Preview::Bounded { .. }) {
        if !detail.summary.is_empty() {
            action.push_str("  ");
            action.push_str(&detail.summary);
        }
        return;
    }
    if detail.kind == DetailPresentationKind::DiffCreate {
        action.push_str("  new file");
    }
    let counts = format!("+{} -{}", detail.additions, detail.deletions);
    let note = detail.summary.strip_prefix(&counts).unwrap_or_default();
    action.push_str(note);
    action.push_str("  ");
    action.push_str(&counts);
}

/// Shorten the generated annotation before it displaces the path or counts.
fn compact_diff_action(card: &CardProjection, width: usize) -> Option<Cow<'_, str>> {
    // Fragment numbering only matters when the code is visible. Low puts
    // the annotation after the counts, so dropping it preserves path offsets.
    if !card.inline_detail {
        return card
            .action
            .strip_suffix(" · fragment lines")
            .map(Cow::Borrowed);
    }
    let suffix = card.action.get(card.action_suffix_start..)?;
    if ACTION_COLUMNS_BESIDE_HINT + suffix.width() <= width {
        return None;
    }
    let counts = suffix.strip_prefix(" · fragment lines")?;
    let head = &card.action[..card.action_suffix_start];
    Some(Cow::Owned(format!("{head} · frag{counts}")))
}

/// Align only the generated count suffix. Paths keep their original source
/// ranges and click targets, even when the path ends in an ellipsis.
fn align_diff_counts(row: &mut TranscriptRow, width: usize, detail: &ToolDetailPresentation) {
    let used: usize = row.spans.iter().map(|s| s.text.width()).sum();
    let Some(last) = row.spans.last_mut() else {
        return;
    };
    let added = format!("+{}", detail.additions);
    let removed = format!("-{}", detail.deletions);
    if !last.text.ends_with(&format!("  {added} {removed}")) {
        return;
    }
    let counts_len = added.len() + 1 + removed.len();
    let start = last.affinity.source_end - counts_len;
    last.text.truncate(last.text.len() - counts_len);
    last.text
        .extend(std::iter::repeat_n(' ', width.saturating_sub(used)));
    last.affinity.source_end = start;
    let mut offset = start;
    for (text, tone) in [
        (added, Some(TranscriptRowTone::Success)),
        (" ".into(), None),
        (removed, Some(TranscriptRowTone::Error)),
    ] {
        let end = offset + text.len();
        row.spans.push(TranscriptSpan {
            text,
            style: TranscriptSpanStyle {
                tone,
                ..TranscriptSpanStyle::default()
            },
            affinity: SourceAffinity {
                source_offset: offset,
                source_end: end,
                output_offset: 0,
            },
            link: None,
        });
        offset = end;
    }
}

fn structured_card_preview(detail: &ToolDetailPresentation) -> (String, Vec<CardDetailTone>) {
    fn push_line(
        preview: &mut String,
        tones: &mut Vec<CardDetailTone>,
        line: &str,
        tone: TranscriptRowTone,
    ) {
        if !preview.is_empty() {
            preview.push('\n');
        }
        let start = preview.len();
        preview.push_str(line);
        let end = preview.len();
        if tone != TranscriptRowTone::Default && start < end {
            tones.push(CardDetailTone {
                start,
                end,
                tone,
                diff_key: None,
            });
        }
    }

    // Diff presentations use `diff_card::preview` instead.
    let mut preview = String::new();
    let mut tones = Vec::new();
    let heading = if detail.summary.is_empty() {
        detail.title.clone()
    } else {
        format!("{}  {}", detail.title, detail.summary)
    };
    push_line(
        &mut preview,
        &mut tones,
        &heading,
        TranscriptRowTone::Default,
    );
    for row in detail.visible_rows(false) {
        push_line(
            &mut preview,
            &mut tones,
            &format_structured_detail_row(&row),
            TranscriptRowTone::Default,
        );
    }
    if detail.truncated {
        push_line(
            &mut preview,
            &mut tones,
            "⋯ retained detail is incomplete",
            TranscriptRowTone::Warning,
        );
    }
    (preview, tones)
}

pub(crate) fn format_structured_detail_row(row: &DetailRow) -> String {
    match row.kind {
        DetailRowKind::Addition => format!(
            "{:>4} + {}",
            row.new_line.map_or(String::new(), |line| line.to_string()),
            row.text
        ),
        DetailRowKind::Deletion => format!(
            "{:>4} - {}",
            row.old_line.map_or(String::new(), |line| line.to_string()),
            row.text
        ),
        DetailRowKind::Context => format!(
            "{:>4}   {}",
            row.new_line
                .or(row.old_line)
                .map_or(String::new(), |line| line.to_string()),
            row.text
        ),
        DetailRowKind::ReadLine => format!(
            "{:>4} │ {}",
            row.old_line.map_or(String::new(), |line| line.to_string()),
            row.text
        ),
        DetailRowKind::GrepMatch => format!(
            "{:>4} │ {}",
            row.old_line.map_or(String::new(), |line| line.to_string()),
            row.text
        ),
        DetailRowKind::FindPath => format!("  {}", row.text),
        DetailRowKind::Hunk | DetailRowKind::Header | DetailRowKind::Note => row.text.clone(),
        DetailRowKind::Omission => format!("⋯ {}", row.text.trim_matches('…').trim()),
    }
}

/// Distinguish output hidden by the preview from output no longer retained.
fn output_omission(
    retained: &crate::tool_cards::BoundedText,
    preview: &crate::tool_cards::BoundedText,
    backend_truncated: bool,
    live: bool,
    expanded: bool,
) -> (Option<String>, bool) {
    let hidden_bytes = retained.text.len().saturating_sub(preview.text.len());
    let expandable = hidden_bytes > 0;
    let incomplete = retained.dropped_bytes > 0 || backend_truncated;
    if !expandable && !incomplete {
        return (None, false);
    }
    let hidden_lines = preview.dropped_lines.saturating_sub(retained.dropped_lines);
    let mut note = if expandable && hidden_lines > 0 {
        format!(
            "{} earlier line{}",
            hidden_lines,
            if hidden_lines == 1 { "" } else { "s" }
        )
    } else if expandable {
        format!("{hidden_bytes} earlier bytes")
    } else {
        String::new()
    };
    if expandable {
        note.insert_str(0, "  "); // The fold arrow occupies the first blank column.
        if expanded {
            note.push_str(" · showing retained output");
        }
    }
    if incomplete {
        if expandable {
            note.push_str(" · ");
        }
        if retained.dropped_lines > 0 {
            note.push_str(&format!(
                "{} earlier line{} unavailable",
                retained.dropped_lines,
                if retained.dropped_lines == 1 { "" } else { "s" }
            ));
        } else {
            note.push_str("earlier output unavailable");
        }
        if backend_truncated {
            note.push_str(" · tool reported truncation");
        }
    }
    if live {
        note.push_str(" · live");
    }
    (Some(note), expandable)
}

fn card_omission(
    omitted_bytes: u64,
    backend_truncated: bool,
    before_preview: bool,
) -> Option<String> {
    match (omitted_bytes, backend_truncated) {
        (0, false) => None,
        (0, true) => Some("⋯ tool reported truncated output".into()),
        (bytes, false) => Some(format!(
            "⋯ {bytes} input or presentation bytes omitted {} this preview",
            if before_preview { "before" } else { "after" }
        )),
        (bytes, true) => Some(format!(
            "⋯ {bytes} input or presentation bytes omitted {} this preview; tool also reported truncation",
            if before_preview { "before" } else { "after" }
        )),
    }
}

/// The wrap width left for a detail or omission row once its gutter is reserved.
fn result_width(width: usize) -> usize {
    width
        .saturating_sub(UnicodeWidthStr::width(RESULT_CONNECTOR))
        .max(1)
}

/// The connector opens whichever row follows the action line; later rows indent.
fn result_gutter(
    entry: &TranscriptEntry,
    projection: &CardProjection,
    anchor: RowAnchor,
) -> RowGutter {
    if projection.inline_detail {
        return RowGutter::Indent;
    }
    if card_position_after_action(entry, projection) == Some(anchor) {
        RowGutter::Connector
    } else {
        RowGutter::Indent
    }
}

fn card_position_after_action(
    entry: &TranscriptEntry,
    projection: &CardProjection,
) -> Option<RowAnchor> {
    if !projection.metadata.is_empty() {
        return Some(RowAnchor {
            entry_id: entry.id,
            position: RowPosition::Card(CardPosition {
                section: CardSection::Metadata,
                absolute_byte_offset: 0,
            }),
        });
    }
    card_position_after_metadata(entry, projection)
}

fn card_position_after_metadata(
    entry: &TranscriptEntry,
    projection: &CardProjection,
) -> Option<RowAnchor> {
    if projection.omission_before_detail && projection.omission.is_some() {
        return Some(RowAnchor {
            entry_id: entry.id,
            position: RowPosition::Card(CardPosition {
                section: CardSection::Omission,
                absolute_byte_offset: 0,
            }),
        });
    }
    if !projection.detail.is_empty() {
        return Some(RowAnchor {
            entry_id: entry.id,
            position: RowPosition::Card(CardPosition {
                section: CardSection::Detail,
                absolute_byte_offset: projection.detail_base,
            }),
        });
    }
    projection
        .omission
        .as_ref()
        .map(|_| RowAnchor {
            entry_id: entry.id,
            position: RowPosition::Card(CardPosition {
                section: CardSection::Omission,
                absolute_byte_offset: 0,
            }),
        })
        .or_else(|| card_footer_position(entry, projection))
}

fn card_footer_position(entry: &TranscriptEntry, projection: &CardProjection) -> Option<RowAnchor> {
    projection.footer.as_ref().map(|_| RowAnchor {
        entry_id: entry.id,
        position: RowPosition::Card(CardPosition {
            section: CardSection::Footer,
            absolute_byte_offset: 0,
        }),
    })
}

/// The action line that stands for a collapsed run of calls to one MCP tool, such as
/// `• Called linear/get_issue · 8 calls`.
///
/// While a call is still open the line follows it instead: its marker and arguments, and
/// a note of how many calls have finished. A call awaiting approval takes precedence over
/// one that is running, so a stalled run says why. Once every call has finished, the
/// marker is the worst outcome; per-call subjects remain in the expanded group.
struct McpGroupHeader {
    source: String,
    /// Where the target, optional live subject, and count end.
    count_end: usize,
    marker_end: usize,
    label_end: usize,
    suffix_start: usize,
    tone: TranscriptRowTone,
}

impl McpGroupHeader {
    /// A compact header omits the live subject. Count and status remain a protected
    /// suffix, so narrow rows shorten the target before losing the group's outcome.
    fn new(transcript: &Transcript, members: &[TranscriptEntryId], compact: bool) -> Option<Self> {
        let cards = members
            .iter()
            .filter_map(|id| transcript.entry(*id)?.tool_card())
            .collect::<Vec<_>>();
        let first = *cards.first()?;
        let open = |status: &[ToolStatus]| {
            cards
                .iter()
                .rev()
                .find(|card| status.contains(&card.status))
                .copied()
        };
        let live = open(&[ToolStatus::AwaitingApproval])
            .or_else(|| open(&[ToolStatus::Requested, ToolStatus::Running]));
        let shown = live.unwrap_or_else(|| {
            cards
                .iter()
                .copied()
                .max_by_key(|card| ActionMark::from(card.status).priority())
                .unwrap_or(first)
        });

        let marker = ActionMark::from(shown.status).marker();
        // Never let the first terminal member speak for a mixed group.
        let mixed = live.is_none() && cards.iter().any(|card| card.status != first.status);
        let verb = if mixed {
            "Calls to".to_owned()
        } else {
            shown.action_verb()
        };
        let mut source = format!("{marker}{verb}");
        let label_end = source.len();
        source.push_str(ACTION_GAP);
        let target = first.mcp_target()?;
        if !mixed && first.has_friendly_action_label() {
            if let Some(card) = live.filter(|_| !compact) {
                source.push_str(&card.action_line_arguments());
            } else {
                source.push_str(first.mcp_group_label().unwrap_or(&target));
            }
        } else {
            source.push_str(&target);
            if let Some(card) = live.filter(|_| !compact) {
                let subject = card.display_arguments();
                if !subject.is_empty() {
                    source.push_str(" · ");
                    source.push_str(&subject);
                }
            }
        }
        let suffix_start = source.len();
        source.push_str(&format!(
            " · {} {}",
            cards.len(),
            if live.is_some() || mixed {
                "calls"
            } else {
                "times"
            }
        ));
        let mut outcomes = crate::tool_presentation::OutcomeCounts::default();
        for card in &cards {
            outcomes.record(card.status);
        }
        if let Some(note) = outcomes.note(if compact { 0 } else { usize::MAX }) {
            source.push_str(" · ");
            source.push_str(&note);
        }
        let count_end = source.len();
        Some(Self {
            source,
            count_end,
            marker_end: marker.len(),
            label_end,
            suffix_start,
            tone: action_tone(shown),
        })
    }

    fn style(&self) -> CardRowStyle<'static> {
        CardRowStyle {
            argument_link: None,
            marker_end: self.marker_end,
            label_end: self.label_end,
            argument_start: self.label_end + ACTION_GAP.len(),
            argument_style: crate::markdown::InlineStyle::ToolArgument,
            suffix_start: self.suffix_start,
            approval_tag_start: None,
            emphasis: &[],
            syntax: &[],
            gutters: &[],
        }
    }

    /// Identifies what the header shows, since it depends on members other than the
    /// first, whose revision alone keys the cached row.
    fn signature(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.source.hash(&mut hasher);
        self.tone.hash(&mut hasher);
        hasher.finish()
    }
}

/// Widest a single member may appear in a closed group's preview.
const GROUP_PREVIEW_ITEM_COLUMNS: usize = 40;

/// Medium keeps repeated invocations together. A group can contain both new and
/// existing files, or a mix of foreground commands and background starts.
fn tool_group_verb(transcript: &Transcript, members: &[TranscriptEntryId]) -> Option<String> {
    let mut cards = members
        .iter()
        .filter_map(|id| transcript.entry(*id)?.tool_card());
    let first = cards.next()?;
    let mixed_label = match first.name.as_str() {
        "write" => "Wrote",
        "bash" => "Bash",
        _ => return Some(first.action_verb()),
    };
    let verb = first.verb();
    if cards.any(|card| card.verb() != verb) {
        Some(mixed_label.into())
    } else {
        Some(first.action_verb())
    }
}

/// Each member's arguments for a closed group's preview, in order: the same text the
/// member's own row shows after its verb, so a closed group and its open members read
/// alike. The group's counts say what kind each is.
fn group_preview_items(transcript: &Transcript, members: &[TranscriptEntryId]) -> Vec<String> {
    members
        .iter()
        .filter_map(|id| transcript.entry(*id)?.tool_card())
        .filter_map(|card| {
            shown_arguments(card)?;
            Some(card.action_line_arguments())
        })
        .collect()
}

/// What a group's line says it covers, in the terms of what its calls touched:
/// `4 files, 1 search` for exploration, `2 files` for edits and writes, `3 commands` for
/// shell calls and background processes, and `3 times` for any other tool. Files and
/// folders count once however often a call names them.
fn group_counts(
    transcript: &Transcript,
    kind: &CardGroupKey,
    members: &[TranscriptEntryId],
) -> String {
    let cards = || {
        members
            .iter()
            .filter_map(|id| transcript.entry(*id)?.tool_card())
    };
    // A call whose target is unknown still counts, as a target of its own.
    let targets = |names: &[&str]| {
        let mut targets = activity::Targets::default();
        for card in cards().filter(|card| names.contains(&card.name.as_str())) {
            targets.record(card);
        }
        targets.count()
    };
    let counted = |count: usize, one: &str, many: &str| {
        (count > 0).then(|| format!("{count} {}", if count == 1 { one } else { many }))
    };
    match kind {
        CardGroupKey::Explore => {
            let searches = cards()
                .filter(|card| matches!(card.name.as_str(), "grep" | "find"))
                .count();
            [
                counted(targets(&["read"]), "file", "files"),
                counted(searches, "search", "searches"),
                counted(targets(&["ls"]), "folder", "folders"),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(", ")
        }
        CardGroupKey::Tool(name, _) if name == "bash" => format!("{} commands", members.len()),
        CardGroupKey::Process => format!("{} commands", members.len()),
        CardGroupKey::Retry => cards()
            .next_back()
            .expect("retry has a command")
            .action_line_arguments(),
        CardGroupKey::Tool(name, _) if matches!(name.as_str(), "edit" | "write") => {
            counted(targets(&[name.as_str()]), "file", "files").unwrap_or_default()
        }
        CardGroupKey::Work => unreachable!("activity has a styled summary"),
        CardGroupKey::Tool(_, _) | CardGroupKey::Mcp(_, _) => format!("{} times", members.len()),
    }
}

/// A card's arguments as its action line shows them, if it shows any.
fn shown_arguments(card: &crate::tool_cards::ToolCardSnapshot) -> Option<&str> {
    card.arguments_available
        .then_some(card.action_arguments.as_str())
        .filter(|arguments| !arguments.is_empty())
}

/// Identifies the content of a collapsed group independently of its clipped display.
fn card_group_signature(
    transcript: &Transcript,
    fold: &FoldState,
    entry: &TranscriptEntry,
    group: groups::CardGroup<'_>,
    verbosity: Verbosity,
) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let members = group.members;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let key = group.kind(transcript, fold, entry, verbosity)?;
    match key {
        CardGroupKey::Explore | CardGroupKey::Tool(_, _) | CardGroupKey::Process => {
            group_action(transcript, &key, members)?.hash(&mut hasher);
            if matches!(&key, CardGroupKey::Tool(name, _) if matches!(name.as_str(), "write" | "bash"))
            {
                tool_group_verb(transcript, members)?.hash(&mut hasher);
            }
            // A closed group counts and previews its members, so both key the row too.
            group_counts(transcript, &key, members).hash(&mut hasher);
            group_outcomes(transcript, members).hash(&mut hasher);
            group_preview_items(transcript, members).hash(&mut hasher);
        }
        CardGroupKey::Work => {
            ActivityCounts::collect(transcript, members).hash(&mut hasher);
        }
        CardGroupKey::Retry => {
            members.len().hash(&mut hasher);
            if let Some(last) = members
                .last()
                .copied()
                .and_then(|id| transcript.entry(id)?.tool_card())
            {
                ActionMark::for_card(last).hash(&mut hasher);
                last.action_line_arguments().hash(&mut hasher);
            }
        }
        CardGroupKey::Mcp(_, _) => {
            McpGroupHeader::new(transcript, members, false)?
                .signature()
                .hash(&mut hasher);
        }
    }
    // The header's span changes as members finish, apart from what the row shows.
    group_span_ms(transcript, members).hash(&mut hasher);
    Some(hasher.finish())
}

/// The wall-clock time a group's calls took together, from the first start to the
/// last end. Calls can run side by side, so this is not the sum of their durations.
/// `None` until every member has finished with a known start and duration, and always
/// `None` for a process group, whose cards record how long they ran but not when.
fn group_span_ms(transcript: &Transcript, members: &[TranscriptEntryId]) -> Option<u64> {
    let mut first_start = i64::MAX;
    let mut last_end = i64::MIN;
    for id in members {
        let card = transcript.entry(*id)?.tool_card()?;
        let start = card.started_at_ms?;
        let end = start.saturating_add(i64::from(card.duration_ms?));
        first_start = first_start.min(start);
        last_end = last_end.max(end);
    }
    u64::try_from(last_end.checked_sub(first_start)?).ok()
}

/// A group header's span in the trailing column, and the columns left for the rest
/// of the row. Like a single call's duration, a narrow row drops it first.
fn group_span_trailing(
    transcript: &Transcript,
    members: &[TranscriptEntryId],
    row_width: usize,
    minimum: usize,
) -> (usize, Option<String>) {
    let Some(span) = group_span_ms(transcript, members).map(crate::tool_cards::format_duration)
    else {
        return (row_width, None);
    };
    let reserved = span.width() + TRAILING_GAP;
    if row_width >= minimum + reserved {
        (row_width - reserved, Some(span))
    } else {
        (row_width, None)
    }
}

fn group_outcomes(
    transcript: &Transcript,
    members: &[TranscriptEntryId],
) -> crate::tool_presentation::OutcomeCounts {
    let mut outcomes = crate::tool_presentation::OutcomeCounts::default();
    for status in members
        .iter()
        .filter_map(|id| member_status(transcript, *id))
    {
        outcomes.record(status);
    }
    outcomes
}

/// The status a group member's marker shows, for a tool card or a process card.
fn member_status(transcript: &Transcript, id: TranscriptEntryId) -> Option<ToolStatus> {
    let entry = transcript.entry(id)?;
    entry
        .tool_card()
        .map(|card| card.status)
        .or_else(|| entry.process_card().map(|card| card.display_state.status()))
}

fn group_action(
    transcript: &Transcript,
    kind: &CardGroupKey,
    members: &[TranscriptEntryId],
) -> Option<(ActionFamily, ActionMark)> {
    match kind {
        CardGroupKey::Work => Some((ActionFamily::Summary, ActionMark::Done)),
        CardGroupKey::Retry => {
            let passed = transcript.entry(*members.last()?)?.tool_card()?;
            Some((passed.action_kind().into(), ActionMark::for_card(passed)))
        }
        CardGroupKey::Process => Some((ActionFamily::Execution, ActionMark::Done)),
        CardGroupKey::Explore => {
            let mark = members
                .iter()
                .filter_map(|id| member_status(transcript, *id))
                .map(ActionMark::from)
                .max_by_key(|mark| mark.priority())?;
            Some((ActionFamily::Summary, mark))
        }
        CardGroupKey::Tool(_, _) => {
            let mut cards = members
                .iter()
                .filter_map(|id| transcript.entry(*id)?.tool_card());
            let first = cards.next()?;
            let family = ActionFamily::from(first.action_kind());
            // Only successful calls share this header. Bash can mix checks,
            // builds and ordinary commands, even when every verb is `Ran`.
            if first.name != "bash" {
                return Some((family, ActionMark::Done));
            }
            let mut mark = ActionMark::for_card(first);
            for card in cards {
                if ActionFamily::from(card.action_kind()) != family {
                    return Some((ActionFamily::Execution, ActionMark::Done));
                }
                if card.exit_code != Some(0) {
                    mark = ActionMark::Done;
                }
            }
            Some((family, mark))
        }
        CardGroupKey::Mcp(_, _) => unreachable!("MCP has its own header"),
    }
}

/// Only card contents belong to groups. Gaps, turn totals and dividers stay outside.
fn groups_for_row(
    fold: &FoldState,
    transcript: &Transcript,
    entry: &TranscriptEntry,
    anchor: RowAnchor,
) -> Option<CardGroups> {
    if !matches!(
        anchor.position,
        RowPosition::Header
            | RowPosition::Subgroup
            | RowPosition::Card(_)
            | RowPosition::Image { .. }
    ) || matches!(entry.kind, TranscriptEntryKind::Message)
    {
        return None;
    }
    CardGroups::for_entry(transcript, entry.id, fold)
}

/// The first row of a card's `section`.
fn card_anchor(entry_id: TranscriptEntryId, section: CardSection) -> RowAnchor {
    RowAnchor {
        entry_id,
        position: RowPosition::Card(CardPosition {
            section,
            absolute_byte_offset: 0,
        }),
    }
}

fn card_action_anchor(entry_id: TranscriptEntryId) -> RowAnchor {
    RowAnchor {
        entry_id,
        position: RowPosition::Card(CardPosition {
            section: CardSection::Action,
            absolute_byte_offset: 0,
        }),
    }
}

fn card_header_cache_valid(
    transcript: &Transcript,
    fold: &FoldState,
    image_previews: &HashMap<TranscriptEntryId, Vec<crate::terminal_images::ImagePreviewMeta>>,
    entry: &TranscriptEntry,
    cached: &CachedRow,
    groups: Option<&CardGroups>,
) -> bool {
    if cached.entry_revision != entry.revision()
        || cached.check_context != fold.check_context(transcript, entry)
    {
        return false;
    }
    match cached.row.kind {
        TranscriptRowKind::CardGroup => {
            let verbosity = fold.verbosity();
            let Some(groups) = groups else {
                return false;
            };
            let Some(group) = groups.header(cached.row.anchor) else {
                return false;
            };
            let members = group.members;
            let Some(last) = members.last().copied().and_then(|id| transcript.entry(id)) else {
                return false;
            };
            let next = if group.is_open(fold) {
                Some(groups.first_child(group))
            } else {
                separator_after(fold, image_previews, transcript, last)
            };
            if cached.next != next {
                return false;
            }
            cached.group_signature.is_some()
                && cached.group_signature
                    == card_group_signature(transcript, fold, entry, group, verbosity)
        }
        TranscriptRowKind::CardAction => {
            cached.row.anchor.position != RowPosition::Header
                || groups.is_none_or(|groups| groups.header(cached.row.anchor).is_none())
        }
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TranscriptViewAction {
    ScrollLines(i32),
    PageUp,
    PageDown,
    Home,
    FollowTail,
    OutputChanged,
    /// A persisted page changed around existing semantic anchors, never live output.
    HistoryChanged,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct NavigationOutcome {
    pub requested_rows: usize,
    pub consumed_rows: usize,
    pub reader_generation: u64,
}

impl NavigationOutcome {
    pub fn remaining_rows(self) -> usize {
        self.requested_rows.saturating_sub(self.consumed_rows)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TranscriptViewport {
    top: Option<RowAnchor>,
    follow_tail: bool,
    unseen_output: bool,
    width: usize,
    height: usize,
    /// A pinned prompt shares the viewport with an expanded list. Scroll the
    /// list by the rows actually available to it, including when rejoining live output.
    group_height: Option<usize>,
    reader_generation: u64,
    // False until a paint gives the viewport its real size.
    sized: bool,
}

impl Default for TranscriptViewport {
    fn default() -> Self {
        Self {
            top: None,
            follow_tail: true,
            unseen_output: false,
            width: 1,
            height: 1,
            group_height: None,
            reader_generation: 0,
            sized: false,
        }
    }
}

impl TranscriptViewport {
    pub(crate) fn geometry(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    pub(crate) fn set_group_height(&mut self, height: Option<usize>) {
        self.group_height = height.map(|height| height.max(1));
    }

    fn scroll_height(&self) -> usize {
        self.group_height.unwrap_or(self.height)
    }

    pub(crate) fn reveal_group(&mut self, group: groups::CardGroup<'_>) {
        self.reveal_header(group.anchor);
    }

    pub(crate) fn reveal_header(&mut self, anchor: RowAnchor) {
        self.top = Some(anchor);
        self.follow_tail = false;
        self.reader_generation = self.reader_generation.wrapping_add(1);
    }

    pub(crate) fn reanchor_entry(&mut self, from: TranscriptEntryId, to: TranscriptEntryId) {
        if !self.follow_tail && self.top.is_some_and(|anchor| anchor.entry_id == from) {
            self.top = Some(RowAnchor {
                entry_id: to,
                position: RowPosition::Header,
            });
        }
    }

    /// Keep a run's header as the top row when an earlier call joins the run and the
    /// header moves to it; the old start's `Header` anchor now draws a member card.
    pub(crate) fn follow_moved_group_header(
        &mut self,
        transcript: &Transcript,
        fold: &FoldState,
        previous: BrowseTarget,
        selected: BrowseTarget,
    ) {
        if self.follow_tail || previous == selected {
            return;
        }
        let from = previous.entry_id();
        let Some(groups) = CardGroups::for_entry(transcript, from, fold) else {
            return;
        };
        // OutputChanged may already have normalized the old start onto a closed
        // exploration row inside the merged activity. Follow the selected level.
        if let Some(group) = groups.for_target(selected)
            && self.top.is_some_and(|top| {
                (top.entry_id == from
                    && matches!(top.position, RowPosition::Header | RowPosition::Subgroup))
                    || Some(top) == groups.collapsed(fold)
            })
        {
            self.top = Some(group.anchor);
        }
    }

    pub(crate) fn reveal_match(
        &mut self,
        transcript: &Transcript,
        cache: &mut TranscriptRowCache,
        anchor: RowAnchor,
    ) {
        let Some(entry) = transcript.entry(anchor.entry_id) else {
            return;
        };
        let mut anchor = anchor;
        if let RowPosition::Content(source_offset) = anchor.position
            && uses_markdown(entry)
        {
            anchor.position = RowPosition::Markdown(MarkdownPosition {
                source_offset,
                output_offset: 0,
                block_gap_offset: None,
            });
        }
        cache.reveal_turn(transcript, entry.id);
        if !matches!(entry.kind, TranscriptEntryKind::Message) {
            cache.fold_mut().reveal_groups(transcript, entry.id);
            cache.fold_mut().expand(anchor.entry_id);
            cache.fold_mut().expand_output(anchor.entry_id);
        }
        self.reveal_entry(anchor.entry_id);
        self.top = normalize_anchor(
            transcript,
            cache,
            anchor,
            self.width.max(1),
            AnchorNormalization::Content,
        )
        .or(self.top);
    }

    /// Scroll so an entry's first row is the top of the view, as a jump to a card does.
    pub(crate) fn reveal_entry(&mut self, entry_id: TranscriptEntryId) {
        self.top = Some(RowAnchor {
            entry_id,
            position: RowPosition::Header,
        });
        self.follow_tail = false;
        self.reader_generation = self.reader_generation.wrapping_add(1);
    }

    /// Keep the output control visible when a large expansion would otherwise
    /// recompute the view from the tail and move the selected row off-screen.
    pub(crate) fn reveal_output(&mut self, entry_id: TranscriptEntryId) {
        self.top = Some(RowAnchor {
            entry_id,
            position: RowPosition::Card(CardPosition {
                section: CardSection::Omission,
                absolute_byte_offset: 0,
            }),
        });
        self.follow_tail = false;
        self.reader_generation = self.reader_generation.wrapping_add(1);
    }

    pub fn follows_tail(&self) -> bool {
        self.follow_tail
    }

    /// The first row of a scrolled-back view, or `None` while following the tail.
    pub(crate) fn scrolled_top(&self) -> Option<RowAnchor> {
        self.top.filter(|_| !self.follow_tail)
    }

    pub fn has_unseen_output(&self) -> bool {
        self.unseen_output
    }

    pub fn reader_generation(&self) -> u64 {
        self.reader_generation
    }

    /// Whether a paint has given this viewport its size, so scrolling it is meaningful.
    pub fn is_sized(&self) -> bool {
        self.sized
    }

    /// Re-normalize a scrolled-back top anchor after a projection setting (like verbosity) changes.
    pub(crate) fn reanchor(&mut self, transcript: &Transcript, cache: &mut TranscriptRowCache) {
        if self.follow_tail {
            return;
        }
        self.reader_generation = self.reader_generation.wrapping_add(1);
        self.top = self.top.and_then(|anchor| {
            normalize_anchor(
                transcript,
                cache,
                anchor,
                self.width.max(1),
                AnchorNormalization::Content,
            )
        });
        if self.top.is_none() {
            self.top =
                first_shown_for(transcript, cache.fold().verbosity()).map(|entry| RowAnchor {
                    entry_id: entry.id,
                    position: RowPosition::Header,
                });
            self.follow_tail = self.top.is_none();
        }
    }

    pub fn set_geometry(
        &mut self,
        transcript: &Transcript,
        cache: &mut TranscriptRowCache,
        width: usize,
        height: usize,
    ) {
        let width = width.max(1);
        let height = height.max(1);
        self.sized = true;
        if self.width == width && self.height == height {
            return;
        }
        let previous_width = self.width;
        self.width = width;
        self.height = height;
        self.group_height = None;
        self.reader_generation = self.reader_generation.wrapping_add(1);
        if !self.follow_tail {
            self.top = self.top.and_then(|anchor| {
                normalize_anchor(
                    transcript,
                    cache,
                    anchor,
                    self.width,
                    AnchorNormalization::Geometry { previous_width },
                )
            });
            if self.top.is_none() {
                self.follow_tail = true;
            }
        }
    }

    pub fn reduce(
        &mut self,
        action: TranscriptViewAction,
        transcript: &Transcript,
        cache: &mut TranscriptRowCache,
    ) -> NavigationOutcome {
        self.reduce_with_newer_history(action, transcript, cache, false)
    }

    pub fn reduce_with_newer_history(
        &mut self,
        action: TranscriptViewAction,
        transcript: &Transcript,
        cache: &mut TranscriptRowCache,
        newer_history_available: bool,
    ) -> NavigationOutcome {
        let requested_rows = match action {
            TranscriptViewAction::PageUp | TranscriptViewAction::PageDown => {
                self.scroll_height().saturating_sub(1).max(1)
            }
            TranscriptViewAction::ScrollLines(lines) => lines.unsigned_abs() as usize,
            _ => 0,
        };
        if matches!(
            action,
            TranscriptViewAction::ScrollLines(_)
                | TranscriptViewAction::PageUp
                | TranscriptViewAction::PageDown
                | TranscriptViewAction::Home
                | TranscriptViewAction::FollowTail
        ) {
            self.reader_generation = self.reader_generation.wrapping_add(1);
        }
        let consumed_rows = match action {
            TranscriptViewAction::HistoryChanged => {
                if !self.follow_tail {
                    self.top = self.top.and_then(|anchor| {
                        normalize_anchor(
                            transcript,
                            cache,
                            anchor,
                            self.width,
                            AnchorNormalization::Content,
                        )
                    });
                    if self.top.is_none() {
                        self.top =
                            first_shown_for(transcript, cache.fold().verbosity()).map(|entry| {
                                RowAnchor {
                                    entry_id: entry.id,
                                    position: RowPosition::Header,
                                }
                            });
                        self.follow_tail = self.top.is_none();
                    }
                }
                0
            }
            TranscriptViewAction::OutputChanged => {
                if !self.follow_tail {
                    self.top = self.top.and_then(|anchor| {
                        normalize_anchor(
                            transcript,
                            cache,
                            anchor,
                            self.width,
                            AnchorNormalization::Content,
                        )
                    });
                    if self.top.is_none() {
                        self.follow_tail = true;
                    } else {
                        self.unseen_output = true;
                    }
                }
                0
            }
            TranscriptViewAction::FollowTail => {
                self.follow_tail = true;
                self.unseen_output = false;
                self.top = None;
                0
            }
            TranscriptViewAction::PageUp => {
                let amount = self.scroll_height().saturating_sub(1).max(1);
                self.scroll_up(transcript, cache, amount)
            }
            TranscriptViewAction::PageDown => {
                let amount = self.scroll_height().saturating_sub(1).max(1);
                self.scroll_down(transcript, cache, amount, !newer_history_available)
            }
            TranscriptViewAction::Home => {
                self.jump_home(transcript, cache);
                0
            }
            TranscriptViewAction::ScrollLines(lines) if lines < 0 => {
                self.scroll_up(transcript, cache, lines.unsigned_abs() as usize)
            }
            TranscriptViewAction::ScrollLines(lines) if lines > 0 => {
                self.scroll_down(transcript, cache, lines as usize, !newer_history_available)
            }
            TranscriptViewAction::ScrollLines(_) => 0,
        };
        NavigationOutcome {
            requested_rows,
            consumed_rows,
            reader_generation: self.reader_generation,
        }
    }

    pub fn visible_rows(
        &mut self,
        transcript: &Transcript,
        cache: &mut TranscriptRowCache,
    ) -> Vec<TranscriptRow> {
        if transcript.entries().is_empty() {
            self.top = None;
            return Vec::new();
        }
        let top = if self.follow_tail || self.top.is_none() {
            let top = self.tail_top(transcript, cache);
            self.top = top;
            top
        } else {
            self.top
        };
        let Some(top) = top else {
            return Vec::new();
        };
        if !self.follow_tail && top.position != RowPosition::TurnActivity {
            cache.reveal_turn(transcript, top.entry_id);
        }
        let rows = collect_rows(transcript, cache, top, self.width, self.height);
        self.populate_overscan(transcript, cache, top, rows.last().map(|row| row.anchor));
        rows
    }

    /// Whether fewer than one viewport of retained rows remains above the top row.
    ///
    /// Requesting the next page only once scrolling has already reached the oldest row makes every
    /// wheel tick at the boundary wait for a round trip. Reporting the approach one viewport early
    /// lets the request overlap the rows that are still locally available.
    pub fn near_oldest(&mut self, transcript: &Transcript, cache: &mut TranscriptRowCache) -> bool {
        let _ = self.visible_rows(transcript, cache);
        let Some(mut anchor) = self.top else {
            return false;
        };
        for _ in 0..self.height.max(1) {
            let Some(previous) = cache.previous_anchor(transcript, anchor, self.width) else {
                return true;
            };
            anchor = previous;
        }
        false
    }

    pub(crate) fn near_live_gap(
        &mut self,
        transcript: &Transcript,
        cache: &mut TranscriptRowCache,
    ) -> bool {
        let _ = self.visible_rows(transcript, cache);
        let Some(mut anchor) = self.top else {
            return false;
        };
        for _ in 0..=self.height.max(1) {
            if transcript.is_live_history_marker(anchor.entry_id) {
                return true;
            }
            let Some(previous) = cache.previous_anchor(transcript, anchor, self.width) else {
                return false;
            };
            anchor = previous;
        }
        false
    }

    fn jump_home(&mut self, transcript: &Transcript, cache: &mut TranscriptRowCache) {
        let Some(first) = first_shown_for(transcript, cache.fold().verbosity()) else {
            return;
        };
        let oldest = RowAnchor {
            entry_id: first.id,
            position: RowPosition::Header,
        };
        let _ = self.visible_rows(transcript, cache);
        if self.top == Some(oldest) {
            return;
        }
        self.top = Some(oldest);
        self.follow_tail = false;
    }

    fn scroll_up(
        &mut self,
        transcript: &Transcript,
        cache: &mut TranscriptRowCache,
        amount: usize,
    ) -> usize {
        if self.top.is_none() || (self.follow_tail && self.group_height.is_some()) {
            self.top = self.tail_top(transcript, cache);
        }
        let Some(mut top) = self.top else {
            return 0;
        };
        let mut moved = 0;
        let mut seen = HashSet::from([top]);
        for _ in 0..amount {
            if transcript.is_live_history_marker(top.entry_id) {
                break;
            }
            let Some(previous) = cache.previous_anchor(transcript, top, self.width) else {
                break;
            };
            if !seen.insert(previous) {
                break;
            }
            top = previous;
            moved += 1;
        }
        if moved > 0 {
            self.top = Some(top);
            self.follow_tail = false;
        }
        moved
    }

    fn scroll_down(
        &mut self,
        transcript: &Transcript,
        cache: &mut TranscriptRowCache,
        amount: usize,
        rejoin_tail: bool,
    ) -> usize {
        if self.follow_tail {
            return 0;
        }
        let Some(mut top) = self.top else {
            if rejoin_tail {
                self.follow_tail = true;
                self.unseen_output = false;
            }
            return 0;
        };
        let tail = rejoin_tail
            .then(|| self.tail_top(transcript, cache))
            .flatten();
        let mut moved = 0;
        for _ in 0..amount {
            if Some(top) == tail {
                self.follow_tail = true;
                self.unseen_output = false;
                self.top = None;
                return moved;
            }
            let Some(cached) = cache.row_at(transcript, top, self.width) else {
                break;
            };
            let Some(next) = cached.next else {
                if rejoin_tail {
                    self.follow_tail = true;
                    self.unseen_output = false;
                    self.top = None;
                } else if moved > 0 {
                    self.top = Some(top);
                }
                return moved;
            };
            top = next;
            moved += 1;
        }
        // Cap multi-row gestures at the live top. Overshooting and then snapping
        // backward to this anchor makes PageDown and batched wheel input jitter.
        if Some(top) == tail {
            self.follow_tail = true;
            self.unseen_output = false;
            self.top = None;
        } else {
            self.top = Some(top);
        }
        moved
    }

    pub fn continue_navigation(
        &mut self,
        older: bool,
        rows: usize,
        transcript: &Transcript,
        cache: &mut TranscriptRowCache,
        newer_history_available: bool,
    ) -> usize {
        if older {
            self.scroll_up(transcript, cache, rows)
        } else {
            self.scroll_down(transcript, cache, rows, !newer_history_available)
        }
    }

    fn tail_top(
        &self,
        transcript: &Transcript,
        cache: &mut TranscriptRowCache,
    ) -> Option<RowAnchor> {
        let entry = last_shown_for(transcript, cache.fold().verbosity())?;
        let mut top = cache.end_anchor(transcript, entry, self.width);
        for _ in 1..self.scroll_height() {
            let Some(previous) = cache.previous_anchor(transcript, top, self.width) else {
                break;
            };
            top = previous;
        }
        Some(top)
    }

    fn populate_overscan(
        &self,
        transcript: &Transcript,
        cache: &mut TranscriptRowCache,
        top: RowAnchor,
        last_visible: Option<RowAnchor>,
    ) {
        let mut before = top;
        for _ in 0..OVERSCAN_ROWS {
            let Some(previous) = cache.previous_anchor(transcript, before, self.width) else {
                break;
            };
            let _ = cache.row_at(transcript, previous, self.width);
            before = previous;
        }
        let Some(mut after) = last_visible else {
            return;
        };
        for _ in 0..OVERSCAN_ROWS {
            let Some(cached) = cache.row_at(transcript, after, self.width) else {
                break;
            };
            let Some(next) = cached.next else {
                break;
            };
            let _ = cache.row_at(transcript, next, self.width);
            after = next;
        }
    }
}

fn cached_row_valid(
    transcript: &Transcript,
    fold: &FoldState,
    image_previews: &HashMap<TranscriptEntryId, Vec<crate::terminal_images::ImagePreviewMeta>>,
    cached: &CachedRow,
    entry: &TranscriptEntry,
    markdown: Option<&MarkdownSnapshot>,
) -> bool {
    // Opening or closing a group, or a run gaining members, moves a card in or out of it.
    let groups = groups_for_row(fold, transcript, entry, cached.row.anchor);
    let gutter = groups.as_ref().map_or(RowGutter::None, |groups| {
        groups.gutter(fold, cached.row.anchor)
    });
    if cached.row.group_gutter != gutter {
        return false;
    }
    if cached.row.kind == TranscriptRowKind::Content
        && uses_markdown(entry)
        && markdown.is_none_or(|snapshot| {
            cached.markdown_presentation_identity != Some(snapshot.presentation_identity)
        })
    {
        return false;
    }
    if !leads_where_entry_ends(transcript, fold, image_previews, cached, entry) {
        return false;
    }
    if matches!(
        cached.row.kind,
        TranscriptRowKind::CardAction | TranscriptRowKind::CardGroup
    ) {
        return card_header_cache_valid(
            transcript,
            fold,
            image_previews,
            entry,
            cached,
            groups.as_ref(),
        );
    }
    // A background exit can update a check after the closing message was cached.
    if cached.row.kind == TranscriptRowKind::RunSummary {
        return cached.entry_revision == transcript.generation();
    }
    if cached.entry_revision == entry.revision() {
        return true;
    }
    // The body's last row leads to the run summary once one is attached, so a row that
    // ended the entry must still lead where the entry now ends.
    let ended_body = cached.next.is_none_or(|next| {
        next.entry_id == entry.id
            && matches!(
                next.position,
                RowPosition::Image { .. }
                    | RowPosition::Spacer
                    | RowPosition::RunSummary
                    | RowPosition::DirectoryChange
            )
    });
    let expected_after_body = if image_previews
        .get(&entry.id)
        .is_some_and(|items| !items.is_empty())
        && collapsed_group_start(fold, transcript, entry.id).is_none()
    {
        Some(RowAnchor {
            entry_id: entry.id,
            position: RowPosition::Image { index: 0, row: 0 },
        })
    } else {
        separator_after(fold, image_previews, transcript, entry)
    };
    if ended_body
        && !matches!(
            cached.row.kind,
            TranscriptRowKind::Image
                | TranscriptRowKind::Spacer
                | TranscriptRowKind::RunSummary
                | TranscriptRowKind::DirectoryChange
        )
        && cached.next != expected_after_body
    {
        return false;
    }
    match cached.row.kind {
        TranscriptRowKind::RunSummary | TranscriptRowKind::DirectoryChange => false,
        TranscriptRowKind::Header if entry.role == TranscriptRole::Assistant => false,
        TranscriptRowKind::Header => {
            let expected = RowPosition::Content(0);
            cached
                .next
                .is_some_and(|next| next.entry_id == entry.id && next.position == expected)
        }
        TranscriptRowKind::Spacer if cached.row.anchor.position == RowPosition::UserLeadIn => {
            user_lead_in(transcript, entry, fold.verbosity()) == Some(cached.row.anchor)
                && cached.next
                    == shown_after_for(transcript, entry.id, fold.verbosity()).map(|next| {
                        RowAnchor {
                            entry_id: next.id,
                            position: RowPosition::Header,
                        }
                    })
        }
        TranscriptRowKind::Spacer if cached.row.anchor.position == RowPosition::UserLeadOut => {
            user_lead_out(transcript, entry, fold.verbosity()) == Some(cached.row.anchor)
                && cached.next
                    == shown_after_for(transcript, entry.id, fold.verbosity()).map(|next| {
                        RowAnchor {
                            entry_id: next.id,
                            position: RowPosition::Header,
                        }
                    })
        }
        // Whether a card keeps a gap depends on whether it shows rows below its action,
        // which can change with its content, so a changed card rebuilds it.
        TranscriptRowKind::Spacer if !matches!(entry.kind, TranscriptEntryKind::Message) => false,
        TranscriptRowKind::Spacer => {
            cached.next == spacer_next(transcript, entry, fold.verbosity())
        }
        TranscriptRowKind::Content if uses_markdown(entry) => {
            let Some(snapshot) = markdown else {
                return false;
            };
            let Some(start) = row_position_offset(cached.row.anchor.position) else {
                return false;
            };
            if start >= snapshot.stable_output_len {
                return false;
            }
            match cached.next {
                Some(next) => {
                    next.entry_id == entry.id
                        && row_position_offset(next.position)
                            .is_some_and(|offset| offset <= snapshot.stable_output_len)
                }
                None => false,
            }
        }
        TranscriptRowKind::Content => matches!(
            cached.next,
            Some(RowAnchor {
                entry_id,
                position: RowPosition::Content(offset),
            }) if entry_id == entry.id
                && offset <= cached.content_len
                && entry.display_content().len() >= cached.content_len
        ),
        TranscriptRowKind::CardAction
        | TranscriptRowKind::CardGroup
        | TranscriptRowKind::CardDetail
        | TranscriptRowKind::CardOmission
        | TranscriptRowKind::Image
        | TranscriptRowKind::Placeholder
        | TranscriptRowKind::Thought
        | TranscriptRowKind::Evidence => false,
    }
}

/// Whether a cached row that ends its entry still leads to what follows the entry.
///
/// That depends on the entries around it as well as on the entry itself: a reply after it
/// can stop drawing rows, or start stacking with it, without this entry changing. A
/// closed group's row ends on its last member and is checked with the group.
fn leads_where_entry_ends(
    transcript: &Transcript,
    fold: &FoldState,
    image_previews: &HashMap<TranscriptEntryId, Vec<crate::terminal_images::ImagePreviewMeta>>,
    cached: &CachedRow,
    entry: &TranscriptEntry,
) -> bool {
    let verbosity = fold.verbosity();
    let next_header = || {
        shown_after_for(transcript, entry.id, verbosity).map(|next| RowAnchor {
            entry_id: next.id,
            position: RowPosition::Header,
        })
    };
    match (cached.row.kind, cached.row.anchor.position) {
        (TranscriptRowKind::CardGroup, _) => true,
        (TranscriptRowKind::Spacer, RowPosition::UserLeadIn | RowPosition::UserLeadOut) => {
            cached.next == next_header()
        }
        (TranscriptRowKind::Spacer, _) => cached.next == spacer_next(transcript, entry, verbosity),
        (TranscriptRowKind::RunSummary, _) => {
            cached.next == after_run_summary(fold, image_previews, transcript, entry)
        }
        (TranscriptRowKind::DirectoryChange, _) => {
            cached.next == spacer_after(transcript, entry, verbosity)
        }
        _ => {
            let ends_entry = cached.next.is_none_or(|next| {
                next.entry_id != entry.id
                    || matches!(
                        next.position,
                        RowPosition::Spacer
                            | RowPosition::RunSummary
                            | RowPosition::DirectoryChange
                    )
            });
            !ends_entry || cached.next == separator_after(fold, image_previews, transcript, entry)
        }
    }
}

fn collect_rows(
    transcript: &Transcript,
    cache: &mut TranscriptRowCache,
    top: RowAnchor,
    width: usize,
    height: usize,
) -> Vec<TranscriptRow> {
    let mut rows = Vec::with_capacity(height);
    let mut anchor = Some(top);
    while rows.len() < height {
        let Some(current) = anchor else {
            break;
        };
        let Some(cached) = cache.row_at(transcript, current, width) else {
            break;
        };
        anchor = cached.next;
        rows.push(cached.row);
    }
    rows
}

#[derive(Clone, Copy)]
enum AnchorNormalization {
    Geometry { previous_width: usize },
    Content,
}

fn normalize_anchor(
    transcript: &Transcript,
    cache: &mut TranscriptRowCache,
    anchor: RowAnchor,
    width: usize,
    normalization: AnchorNormalization,
) -> Option<RowAnchor> {
    let verbosity = cache.fold.verbosity();
    let entry = transcript.entry(anchor.entry_id)?;
    let lead_row = Some(RowAnchor {
        entry_id: entry.id,
        position: RowPosition::Header,
    });
    if anchor.position == RowPosition::TurnActivity {
        return cache
            .turn(transcript, entry.id)
            .map(|turn| turn.anchor())
            .or(lead_row);
    }
    match (reply_lead_for(entry, verbosity), anchor.position) {
        // A reply that finished with nothing to show draws no rows: resume at the entry
        // after it, or at the end of the one before.
        (ReplyLead::Hidden, _) => {
            return match shown_after_for(transcript, entry.id, verbosity) {
                Some(next) => Some(visible_header(&cache.fold, transcript, next.id)),
                None => shown_before_for(transcript, entry.id, verbosity)
                    .map(|previous| cache.end_anchor(transcript, previous, width)),
            };
        }
        (_, RowPosition::ReplyLabel) => return reply_label_anchor(entry, verbosity).or(lead_row),
        (ReplyLead::Evidence, RowPosition::Evidence(0)) => return lead_row,
        // Its working note is gone once it finishes without text.
        (
            ReplyLead::Thought | ReplyLead::Evidence,
            RowPosition::Content(_) | RowPosition::Markdown(_),
        ) if hides_body(entry) => {
            return Some(cache.last_anchor(transcript, entry, width));
        }
        (
            ReplyLead::Working,
            RowPosition::ThoughtContent(_)
            | RowPosition::Evidence(_)
            | RowPosition::Content(_)
            | RowPosition::Markdown(_),
        ) => return lead_row,
        _ => {}
    }
    match anchor.position {
        RowPosition::Header if !matches!(entry.kind, TranscriptEntryKind::Message) => {
            Some(visible_header(&cache.fold, transcript, entry.id))
        }
        RowPosition::Subgroup => {
            let groups = CardGroups::for_entry(transcript, entry.id, &cache.fold);
            groups
                .as_ref()
                .and_then(|groups| {
                    groups
                        .collapsed(&cache.fold)
                        .or_else(|| groups.subgroup().map(|inner| inner.anchor))
                })
                .or(lead_row)
        }
        RowPosition::ThoughtContent(_)
            if !thought_shows(entry, verbosity) || !cache.fold.is_thought_expanded(entry.id) =>
        {
            lead_row
        }
        RowPosition::Markdown(position) if uses_markdown(entry) => {
            normalize_markdown_anchor(transcript, cache, entry, position, width, normalization)
        }
        RowPosition::Markdown(position) => normalize_anchor(
            transcript,
            cache,
            RowAnchor {
                entry_id: anchor.entry_id,
                position: RowPosition::Content(position.source_offset),
            },
            width,
            normalization,
        ),
        RowPosition::Content(offset) => {
            let content = entry.display_content();
            let mut clamped = offset.min(content.len());
            while clamped > 0 && !content.is_char_boundary(clamped) {
                clamped -= 1;
            }
            let target = content[clamped..]
                .chars()
                .next()
                .map_or(clamped, |character| clamped + character.len_utf8());
            cache.content_anchor_before(transcript, entry, target, width)
        }
        RowPosition::Card(position) => {
            normalize_card_anchor(transcript, cache, entry, position, width, normalization)
        }
        RowPosition::Image { index, row } => {
            if let Some(start) = collapsed_group_start(&cache.fold, transcript, entry.id) {
                return Some(start);
            }
            let effective_width = groups_for_row(&cache.fold, transcript, entry, anchor)
                .map_or(width, |groups| {
                    groups.gutter(&cache.fold, anchor).remaining_width(width)
                });
            let layout = cache.image_layout(entry, effective_width);
            if layout.is_empty() {
                return Some(cache.last_anchor(transcript, entry, width));
            }
            let idx = usize::from(index).min(layout.len() - 1);
            let has_gap_below = idx + 1 < layout.len();
            let max_row = layout[idx]
                .2
                .saturating_sub(1)
                .saturating_add(u16::from(has_gap_below));
            Some(RowAnchor {
                entry_id: entry.id,
                position: RowPosition::Image {
                    index: u8::try_from(idx).unwrap_or(0),
                    row: row.min(max_row),
                },
            })
        }
        // The lead-in exists only while a prompt directly follows its owner. A history page or
        // recovery can splice entries between them, which would leave an unbuildable top row
        // and a blank viewport, so resume at the owner's own gap instead. A page of explore
        // cards can fold the owner into a collapsed group, which is drawn from its start.
        RowPosition::UserLeadIn if user_lead_in(transcript, entry, verbosity) != Some(anchor) => {
            if let Some(start) = collapsed_group_start(&cache.fold, transcript, entry.id) {
                return Some(start);
            }
            Some(
                match separator_after(&cache.fold, &cache.image_previews, transcript, entry) {
                    Some(spacer) => spacer,
                    None => cache.end_anchor(transcript, entry, width),
                },
            )
        }
        // The lead-out likewise needs its prompt to still be followed by a reply or card; the
        // prompt's own surface padding is the nearest row that exists either way.
        RowPosition::UserLeadOut
            if user_lead_out(transcript, entry, verbosity) != Some(anchor)
                && cache.turn(transcript, entry.id).is_none() =>
        {
            Some(
                match separator_after(&cache.fold, &cache.image_previews, transcript, entry) {
                    Some(spacer) => spacer,
                    None => cache.end_anchor(transcript, entry, width),
                },
            )
        }
        // A divider that is no longer shown resumes at the entry's own gap or final row.
        RowPosition::DirectoryChange if entry.moved_to().is_none() => {
            Some(match spacer_after(transcript, entry, verbosity) {
                Some(spacer) => spacer,
                None => cache.end_anchor(transcript, entry, width),
            })
        }
        // A gap with nothing shown after it is gone: resume at the entry's final row.
        RowPosition::Spacer if spacer_after(transcript, entry, verbosity).is_none() => {
            Some(cache.end_anchor(transcript, entry, width))
        }
        // A gap that cards now stack across resumes at the next card.
        RowPosition::Spacer
            if stacks_flush(&cache.fold, &cache.image_previews, transcript, entry) =>
        {
            shown_after_for(transcript, entry.id, verbosity)
                .map(|next| visible_header(&cache.fold, transcript, next.id))
        }
        // A summary that is no longer shown resumes at the entry's own gap or last row.
        RowPosition::RunSummary if entry.run_summary().is_none() => {
            Some(match spacer_after(transcript, entry, verbosity) {
                Some(spacer) => spacer,
                None => cache.last_anchor(transcript, entry, width),
            })
        }
        _ => Some(anchor),
    }
}

/// Preserve output position on rewrap, and source affinity when content changes.
fn normalize_markdown_anchor(
    transcript: &Transcript,
    cache: &mut TranscriptRowCache,
    entry: &TranscriptEntry,
    position: MarkdownPosition,
    width: usize,
    normalization: AnchorNormalization,
) -> Option<RowAnchor> {
    let snapshot = cache.markdown_snapshot(entry, width);
    let output = match normalization {
        AnchorNormalization::Geometry { .. } if !snapshot.document.has_width_dependent_layout() => {
            snapshot.normalize_offset(position.output_offset)
        }
        AnchorNormalization::Geometry { .. } | AnchorNormalization::Content => {
            snapshot.output_for_position(position)
        }
    };
    if output >= snapshot.output_len {
        return cache.content_anchor_before(transcript, entry, snapshot.output_len, width);
    }
    cache.content_anchor_before(transcript, entry, snapshot.next_boundary(output), width)
}

/// Keep a card anchor on a visible section, or resume at its folded action row.
fn normalize_card_anchor(
    transcript: &Transcript,
    cache: &mut TranscriptRowCache,
    entry: &TranscriptEntry,
    position: CardPosition,
    width: usize,
    normalization: AnchorNormalization,
) -> Option<RowAnchor> {
    let groups = CardGroups::for_entry(transcript, entry.id, &cache.fold);
    let header = RowAnchor {
        entry_id: entry.id,
        position: RowPosition::Header,
    };
    if let Some(collapsed) = groups
        .as_ref()
        .and_then(|groups| groups.collapsed(&cache.fold))
    {
        return Some(collapsed);
    }
    let action = if groups
        .as_ref()
        .is_some_and(|groups| groups.header(header).is_some())
    {
        card_action_anchor(entry.id)
    } else {
        header
    };
    let anchor = RowAnchor {
        entry_id: entry.id,
        position: RowPosition::Card(position),
    };
    let gutter = groups
        .as_ref()
        .map_or(RowGutter::None, |groups| groups.gutter(&cache.fold, anchor));
    let projection = cache.card_snapshot(entry, gutter.remaining_width(width))?;
    if matches!(
        position.section,
        CardSection::ErrorPeek | CardSection::ErrorContext(_) | CardSection::ErrorPeekHint
    ) {
        return Some(if cache.row_at(transcript, anchor, width).is_some() {
            anchor
        } else {
            action
        });
    }
    if !cache.fold.is_card_expanded(entry) && !projection.inline_detail {
        return Some(action);
    }
    if position.section == CardSection::Detail
        && projection.inline_detail
        && !projection.detail.is_empty()
        && cache.fold.verbosity() != Verbosity::High
    {
        // A resize can remove context or entire changes. Old byte offsets may
        // now land inside a different line, even halfway through its gutter.
        let mut target = position.absolute_byte_offset;
        if let AnchorNormalization::Geometry { previous_width } = normalization
            && previous_width != width
        {
            let prior = cache.card_snapshot(entry, gutter.remaining_width(previous_width))?;
            target = projection.resized_diff_offset(&prior, target);
        }
        let mut current = card_anchor(entry.id, CardSection::Detail);
        while let Some(next) = cache.row_at(transcript, current, width)?.next {
            let RowPosition::Card(next_position) = next.position else {
                break;
            };
            if next.entry_id != entry.id
                || next_position.section != CardSection::Detail
                || next_position.absolute_byte_offset > target
            {
                break;
            }
            current = next;
        }
        return Some(current);
    }
    let normalized = RowAnchor {
        entry_id: entry.id,
        position: normalize_card_position(&projection, position, action.position),
    };
    if cache.row_at(transcript, normalized, width).is_some() {
        Some(normalized)
    } else {
        Some(RowAnchor {
            entry_id: entry.id,
            position: RowPosition::Header,
        })
    }
}

/// Clamp offsets to retained section bytes; absent sections resume at the header.
fn normalize_card_position(
    projection: &CardProjection,
    position: CardPosition,
    action: RowPosition,
) -> RowPosition {
    let offset = position.absolute_byte_offset;
    let absolute_byte_offset = match position.section {
        CardSection::Action => {
            let offset = offset.min(projection.action.len());
            if offset == 0 {
                return action;
            }
            offset
        }
        CardSection::Metadata if !projection.metadata.is_empty() => {
            offset.min(projection.metadata.len())
        }
        CardSection::Detail if !projection.detail.is_empty() => {
            let end = projection
                .detail_base
                .saturating_add(projection.detail.len());
            offset.clamp(projection.detail_base, end)
        }
        CardSection::Omission if projection.omission.is_some() => {
            offset.min(projection.omission.as_ref().map_or(0, String::len))
        }
        CardSection::Footer if projection.footer.is_some() => {
            offset.min(projection.footer.as_ref().map_or(0, String::len))
        }
        _ => return RowPosition::Header,
    };
    RowPosition::Card(CardPosition {
        section: position.section,
        absolute_byte_offset,
    })
}

fn ends_with_line_break(content: &str) -> bool {
    content.ends_with('\n') || content.ends_with('\r')
}

fn row_position_offset(position: RowPosition) -> Option<usize> {
    match position {
        RowPosition::Content(offset) => Some(offset),
        RowPosition::Markdown(position) => Some(position.output_offset),
        RowPosition::ThoughtContent(offset) => Some(offset),
        RowPosition::Header
        | RowPosition::TurnActivity
        | RowPosition::Subgroup
        | RowPosition::Evidence(_)
        | RowPosition::ReplyLabel
        | RowPosition::Card(_)
        | RowPosition::Image { .. }
        | RowPosition::Spacer
        | RowPosition::UserLeadIn
        | RowPosition::UserLeadOut
        | RowPosition::RunSummary
        | RowPosition::DirectoryChange => None,
    }
}

/// Assistant prose wraps at a readable measure even on wide terminals.
const PROSE_COLUMNS: usize = 100;

/// Whether a span keeps the full width: code, raw HTML and tables stay aligned, while
/// paragraphs, headings and lists wrap at [`PROSE_COLUMNS`].
fn keeps_full_width(
    block: &crate::markdown::MarkdownBlock,
    index: usize,
    span: &TranscriptSpan,
) -> bool {
    matches!(
        span.style.block,
        crate::markdown::BlockStyle::Code | crate::markdown::BlockStyle::RawHtml
    ) || block.span_in_table(index)
}

/// Whether a finished reply has no text to show, only its thought, its searches or the
/// tool calls after it. Its rows then end without a blank text row.
fn hides_body(entry: &TranscriptEntry) -> bool {
    entry.role == TranscriptRole::Assistant
        && entry.display_content().is_empty()
        && entry.state == TranscriptEntryState::Complete
}

/// How a reply opens. It shows the `✦ Wisp` label only above text it wrote; until then its
/// thought, or its working note, leads its rows the way an action line leads a card, so
/// thoughts and tool calls read as one list.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReplyLead {
    /// A prompt or a reply without preceding activity.
    Label,
    /// The thought row, drawn at the entry's `Header` position.
    Thought,
    /// The first web search when no thought is visible.
    Evidence,
    /// The `working…` note of a reply that has produced nothing yet, drawn at `Header`.
    Working,
    /// No rows: a finished reply that only called tools. Its entry stays in the
    /// transcript to carry the reply's cost, and the rows around it link past it.
    Hidden,
}

fn thought_shows(entry: &TranscriptEntry, verbosity: Verbosity) -> bool {
    !entry.thinking().is_empty() && (verbosity != Verbosity::Low || entry.is_thinking())
}

fn reply_lead_for(entry: &TranscriptEntry, verbosity: Verbosity) -> ReplyLead {
    if entry.role != TranscriptRole::Assistant
        || !matches!(entry.kind, TranscriptEntryKind::Message)
    {
        return ReplyLead::Label;
    }
    if thought_shows(entry, verbosity) {
        return ReplyLead::Thought;
    }
    if !entry.searches().is_empty() {
        return ReplyLead::Evidence;
    }
    if !entry.display_content().is_empty() {
        return ReplyLead::Label;
    }
    if entry.state != TranscriptEntryState::Complete {
        return ReplyLead::Working;
    }
    // A summary or move divider still needs a row to hang from.
    if entry.run_summary().is_some() || entry.moved_to().is_some() {
        ReplyLead::Label
    } else {
        ReplyLead::Hidden
    }
}

fn evidence_anchor(entry: &TranscriptEntry, verbosity: Verbosity, index: usize) -> RowAnchor {
    RowAnchor {
        entry_id: entry.id,
        position: if index == 0 && !thought_shows(entry, verbosity) {
            RowPosition::Header
        } else {
            RowPosition::Evidence(index)
        },
    }
}

pub(crate) fn reply_label_anchor(
    entry: &TranscriptEntry,
    verbosity: Verbosity,
) -> Option<RowAnchor> {
    if entry.role != TranscriptRole::Assistant || entry.display_content().is_empty() {
        return None;
    }
    Some(RowAnchor {
        entry_id: entry.id,
        position: if matches!(
            reply_lead_for(entry, verbosity),
            ReplyLead::Thought | ReplyLead::Evidence
        ) {
            RowPosition::ReplyLabel
        } else {
            RowPosition::Header
        },
    })
}

/// Later activity in this turn makes the preceding text a progress update.
/// A new prompt or a closed turn leaves the previous answer emphasized.
fn is_progress(transcript: &Transcript, entry: &TranscriptEntry, verbosity: Verbosity) -> bool {
    entry.called_tools()
        || (entry.run_summary().is_none()
            && entry.moved_to().is_none()
            && shown_after_for(transcript, entry.id, verbosity)
                .is_some_and(|next| next.role != TranscriptRole::User))
}

fn is_shown_for(entry: &TranscriptEntry, verbosity: Verbosity) -> bool {
    reply_lead_for(entry, verbosity) != ReplyLead::Hidden
}

/// The next entry that draws rows; see [`ReplyLead::Hidden`].
pub(crate) fn shown_after_for(
    transcript: &Transcript,
    entry_id: TranscriptEntryId,
    verbosity: Verbosity,
) -> Option<&TranscriptEntry> {
    let mut next = transcript.entry_after(entry_id)?;
    while !is_shown_for(next, verbosity) {
        next = transcript.entry_after(next.id)?;
    }
    Some(next)
}

/// The previous entry that draws rows; see [`ReplyLead::Hidden`].
fn shown_before_for(
    transcript: &Transcript,
    entry_id: TranscriptEntryId,
    verbosity: Verbosity,
) -> Option<&TranscriptEntry> {
    let mut previous = transcript.entry_before(entry_id)?;
    while !is_shown_for(previous, verbosity) {
        previous = transcript.entry_before(previous.id)?;
    }
    Some(previous)
}

fn first_shown_for(transcript: &Transcript, verbosity: Verbosity) -> Option<&TranscriptEntry> {
    transcript
        .entries()
        .iter()
        .find(|entry| is_shown_for(entry, verbosity))
}

pub(crate) fn last_shown_for(
    transcript: &Transcript,
    verbosity: Verbosity,
) -> Option<&TranscriptEntry> {
    transcript
        .entries()
        .iter()
        .rev()
        .find(|entry| is_shown_for(entry, verbosity))
}

#[cfg(test)]
fn first_shown(transcript: &Transcript) -> Option<&TranscriptEntry> {
    first_shown_for(transcript, Verbosity::Medium)
}

#[cfg(test)]
fn last_shown(transcript: &Transcript) -> Option<&TranscriptEntry> {
    last_shown_for(transcript, Verbosity::Medium)
}

/// Large messages stay fully readable as plain text without building an oversized Markdown tree.
fn uses_markdown(entry: &TranscriptEntry) -> bool {
    entry.role == TranscriptRole::Assistant
        && !entry.content.is_empty()
        && entry.content.len() <= MARKDOWN_SOURCE_MAX_BYTES
}

fn push_styled_span(
    spans: &mut Vec<TranscriptSpan>,
    text: String,
    style: TranscriptSpanStyle,
    affinity: SourceAffinity,
    link: Option<&std::sync::Arc<str>>,
) {
    if text.is_empty() {
        return;
    }
    // Two links side by side stay apart, so each keeps its own destination.
    if let Some(last) = spans
        .last_mut()
        .filter(|last| last.style == style && last.link.as_ref() == link)
    {
        last.text.push_str(&text);
        return;
    }
    spans.push(TranscriptSpan {
        text,
        style,
        affinity,
        link: link.cloned(),
    });
}

/// The `file://` link for the path a read, edit or write card shows. The file need
/// not exist: a link to a missing file only fails to open.
fn card_file_link(card: &crate::tool_cards::ToolCardSnapshot) -> Option<std::sync::Arc<str>> {
    if !matches!(card.name.as_str(), "read" | "edit" | "write") {
        return None;
    }
    crate::hyperlink::file_uri(&card.referenced_path()?)
}

/// The gap row after `entry`'s last row: blank, or a thin rule between back-to-back collapsed
/// cards.
/// What follows an entry's body: the run summary when the entry ends its turn, then the
/// divider of a move after it, then the gap before the next entry.
fn separator_after(
    fold: &FoldState,
    image_previews: &HashMap<TranscriptEntryId, Vec<crate::terminal_images::ImagePreviewMeta>>,
    transcript: &Transcript,
    entry: &TranscriptEntry,
) -> Option<RowAnchor> {
    if entry.run_summary().is_some() {
        return Some(RowAnchor {
            entry_id: entry.id,
            position: RowPosition::RunSummary,
        });
    }
    after_run_summary(fold, image_previews, transcript, entry)
}

/// What follows an entry's run summary: the divider of a move after it, then the gap, or
/// straight the next card when the two stack flush.
fn after_run_summary(
    fold: &FoldState,
    image_previews: &HashMap<TranscriptEntryId, Vec<crate::terminal_images::ImagePreviewMeta>>,
    transcript: &Transcript,
    entry: &TranscriptEntry,
) -> Option<RowAnchor> {
    if entry.moved_to().is_some() {
        return Some(RowAnchor {
            entry_id: entry.id,
            position: RowPosition::DirectoryChange,
        });
    }
    let verbosity = fold.verbosity();
    if stacks_flush(fold, image_previews, transcript, entry) {
        return shown_after_for(transcript, entry.id, verbosity).map(|next| RowAnchor {
            entry_id: next.id,
            position: RowPosition::Header,
        });
    }
    spacer_after(transcript, entry, verbosity)
}

/// A progress update runs straight into its tools. A run of quiet calls reads as one list. A card
/// showing rows below its action (expanded, a diff preview, or a failed command's peek)
/// keeps a blank row before the next. A member of a closed group shows nothing of its
/// own, so the group's line stacks like a card's.
fn stacks_flush(
    fold: &FoldState,
    image_previews: &HashMap<TranscriptEntryId, Vec<crate::terminal_images::ImagePreviewMeta>>,
    transcript: &Transcript,
    entry: &TranscriptEntry,
) -> bool {
    let verbosity = fold.verbosity();
    // A card that closes a turn keeps its summary, any move divider and the gap after them.
    if entry.run_summary().is_some()
        || entry.moved_to().is_some()
        || !shown_after_for(transcript, entry.id, verbosity)
            .is_some_and(|next| cards_stack(entry, next, verbosity))
    {
        return false;
    }
    if collapsed_group_start(fold, transcript, entry.id).is_some() {
        return true;
    }
    let shows_rows = fold.is_card_expanded(entry)
        || fold.previews_edit(entry.id)
        || image_previews
            .get(&entry.id)
            .is_some_and(|items| !items.is_empty())
        || entry.tool_card().is_some_and(|card| {
            (ErrorPeek::source(card).is_some() && !is_quiet_check(transcript, fold, entry))
                || (verbosity != Verbosity::Low
                    && matches!(
                        &card.structured_detail,
                        DetailAvailability::LiveRetained(detail) if matches!(
                            detail.kind,
                            DetailPresentationKind::DiffCreate | DetailPresentationKind::DiffModify
                        )
                    ))
        });
    !shows_rows
}

/// The divider text for a move to `folder`, with the home folder shown as `~`.
fn directory_divider(folder: &str) -> String {
    let home = std::env::var("HOME").ok().filter(|home| !home.is_empty());
    let shown = match home.as_deref() {
        Some(home) if folder == home => "~".to_owned(),
        Some(home) => match folder.strip_prefix(home) {
            Some(rest) if rest.starts_with('/') => format!("~{rest}"),
            _ => folder.to_owned(),
        },
        None => folder.to_owned(),
    };
    format!("── Working in {shown} ──")
}

/// The gap before the entry that follows, if any.
fn spacer_after(
    transcript: &Transcript,
    entry: &TranscriptEntry,
    verbosity: Verbosity,
) -> Option<RowAnchor> {
    shown_after_for(transcript, entry.id, verbosity).map(|_| RowAnchor {
        entry_id: entry.id,
        position: RowPosition::Spacer,
    })
}

/// Whether the entries can share a list of activity. The gap before an answer
/// stays put if a later call turns that answer into a progress update.
fn cards_stack(entry: &TranscriptEntry, next: &TranscriptEntry, verbosity: Verbosity) -> bool {
    if entry.role == TranscriptRole::Assistant && !entry.display_content().is_empty() {
        return !matches!(next.kind, TranscriptEntryKind::Message);
    }
    let activity = |entry: &TranscriptEntry| {
        !matches!(entry.kind, TranscriptEntryKind::Message)
            || matches!(
                reply_lead_for(entry, verbosity),
                ReplyLead::Thought | ReplyLead::Evidence | ReplyLead::Working
            )
    };
    activity(entry) && activity(next)
}

/// The lead-in row owned by `entry` when a user's prompt follows a non-user entry.
///
/// A prompt that follows another prompt continues the same highlighted surface, so it needs no
/// lead-in: the earlier prompt's spacer already pads it.
fn user_lead_in(
    transcript: &Transcript,
    entry: &TranscriptEntry,
    verbosity: Verbosity,
) -> Option<RowAnchor> {
    shown_after_for(transcript, entry.id, verbosity)
        .filter(|next| next.role == TranscriptRole::User && entry.role != TranscriptRole::User)
        .map(|_| RowAnchor {
            entry_id: entry.id,
            position: RowPosition::UserLeadIn,
        })
}

/// A direct reply's speaker row already separates its prose from the prompt.
/// Activity needs a plain gap; adjacent prompts share the highlighted surface.
pub(crate) fn needs_prompt_gap(next: &TranscriptEntry, verbosity: Verbosity) -> bool {
    next.role != TranscriptRole::User
        && reply_label_anchor(next, verbosity)
            .is_none_or(|anchor| anchor.position != RowPosition::Header)
}

fn user_lead_out(
    transcript: &Transcript,
    entry: &TranscriptEntry,
    verbosity: Verbosity,
) -> Option<RowAnchor> {
    shown_after_for(transcript, entry.id, verbosity)
        .filter(|next| entry.role == TranscriptRole::User && needs_prompt_gap(next, verbosity))
        .map(|_| RowAnchor {
            entry_id: entry.id,
            position: RowPosition::UserLeadOut,
        })
}

/// The row after `entry`'s spacer: its lead-in or lead-out when one is due, else the next
/// entry's header.
fn spacer_next(
    transcript: &Transcript,
    entry: &TranscriptEntry,
    verbosity: Verbosity,
) -> Option<RowAnchor> {
    user_lead_in(transcript, entry, verbosity)
        .or_else(|| user_lead_out(transcript, entry, verbosity))
        .or_else(|| {
            shown_after_for(transcript, entry.id, verbosity).map(|next| RowAnchor {
                entry_id: next.id,
                position: RowPosition::Header,
            })
        })
}

/// What lets adjacent tool or process cards share one collapsed row.
#[derive(Clone, Debug, Eq, PartialEq)]
enum CardGroupKey {
    /// Reads, searches and listings, mixed freely: `Explore N actions`.
    Explore,
    /// Repeated calls to one MCP server's tool, keyed by the full tool name and verb.
    Mcp(String, Option<crate::tool_cards::Verb>),
    /// Consecutive successful calls to exactly the same tool.
    Tool(String, Option<crate::tool_cards::Verb>),
    /// Background processes that exited with code 0. A process in any other state keeps
    /// its own row, so a failure is never folded away.
    Process,
    /// Routine calls and expected misses under `Verbosity::Low`.
    Work,
    /// Consecutive nonzero exits followed by a zero exit of the same command.
    Retry,
}

fn is_exploration(entry: &TranscriptEntry) -> bool {
    entry
        .tool_card()
        .is_some_and(|card| matches!(card.name.as_str(), "read" | "grep" | "find" | "ls"))
}

/// Whether `entry` begins a new visible turn boundary when scanning checks.
fn starts_new_turn(entry: &TranscriptEntry) -> bool {
    entry.role == TranscriptRole::User
        || (entry.role == TranscriptRole::Assistant && !entry.display_content().trim().is_empty())
}

fn is_in_retry_group(transcript: &Transcript, fold: &FoldState, entry: &TranscriptEntry) -> bool {
    CardGroups::for_entry(transcript, entry.id, fold).is_some_and(|groups| {
        let outer = groups.outer();
        outer
            .members
            .first()
            .copied()
            .and_then(|id| transcript.entry(id))
            .and_then(|first| outer.kind(transcript, fold, first, fold.verbosity()))
            == Some(CardGroupKey::Retry)
    })
}

fn is_quiet_check_with(in_retry_group: bool, check_ctx: CheckContext) -> bool {
    !in_retry_group
        && matches!(
            check_ctx,
            CheckContext::Superseded | CheckContext::Resolved | CheckContext::ResolvedAfterEdit
        )
}

fn is_quiet_check(transcript: &Transcript, fold: &FoldState, entry: &TranscriptEntry) -> bool {
    is_quiet_check_with(
        is_in_retry_group(transcript, fold, entry),
        fold.check_context(transcript, entry),
    )
}

fn compute_all_check_contexts(transcript: &Transcript) -> HashMap<TranscriptEntryId, CheckContext> {
    let entries = transcript.entries();
    let mut contexts = HashMap::new();
    let mut start = 0usize;
    while start < entries.len() {
        if starts_new_turn(&entries[start]) {
            start += 1;
            continue;
        }
        let mut end = start;
        while end < entries.len() {
            if end > start && starts_new_turn(&entries[end]) {
                break;
            }
            let closes_turn = entries[end].run_summary().is_some();
            end += 1;
            if closes_turn {
                break;
            }
        }
        compute_turn_check_contexts(&entries[start..end], &mut contexts);
        start = end;
    }
    contexts
}

fn compute_turn_check_contexts(
    turn: &[TranscriptEntry],
    contexts: &mut HashMap<TranscriptEntryId, CheckContext>,
) {
    struct CheckSlot<'a> {
        index: usize,
        id: TranscriptEntryId,
        card: &'a crate::tool_cards::ToolCardSnapshot,
        is_pass: bool,
    }
    let mut checks = Vec::new();
    let mut change_indices = Vec::new();
    for (index, entry) in turn.iter().enumerate() {
        let Some(card) = entry.tool_card() else {
            continue;
        };
        if ActionFamily::from(card.action_kind()) == ActionFamily::Change {
            change_indices.push(index);
        }
        if card.is_check_finding() {
            checks.push(CheckSlot {
                index,
                id: entry.id,
                card,
                is_pass: false,
            });
        } else if ActionMark::for_card(card) == ActionMark::Verified {
            checks.push(CheckSlot {
                index,
                id: entry.id,
                card,
                is_pass: true,
            });
        }
    }
    if checks.len() < 2 {
        return;
    }
    for (pos, slot) in checks.iter().enumerate() {
        if !slot.is_pass {
            let mut superseded = false;
            let mut resolved = None;
            for later in &checks[pos + 1..] {
                if !later.card.supersedes_check(slot.card) {
                    continue;
                }
                if later.is_pass {
                    let has_change = change_indices
                        .iter()
                        .any(|&idx| idx > slot.index && idx < later.index);
                    resolved = Some(if has_change {
                        CheckContext::ResolvedAfterEdit
                    } else {
                        CheckContext::Resolved
                    });
                    break;
                }
                superseded = true;
            }
            if let Some(state) = resolved {
                contexts.insert(slot.id, state);
            } else if superseded {
                contexts.insert(slot.id, CheckContext::Superseded);
            }
        } else {
            let mut resolved_count = 0usize;
            let mut intervening_passes: Vec<&crate::tool_cards::ToolCardSnapshot> = Vec::new();
            for earlier in checks[..pos].iter().rev() {
                if earlier.is_pass {
                    intervening_passes.push(earlier.card);
                } else if slot.card.supersedes_check(earlier.card)
                    && !intervening_passes
                        .iter()
                        .any(|pass| pass.supersedes_check(earlier.card))
                {
                    resolved_count += 1;
                }
            }
            if resolved_count > 0 {
                contexts.insert(slot.id, CheckContext::ResolvedEarlier(resolved_count));
            }
        }
    }
}

/// Same-turn check resolution context for a verification card.
#[cfg(test)]
fn check_context(transcript: &Transcript, entry: &TranscriptEntry) -> CheckContext {
    FoldState::default().check_context(transcript, entry)
}

/// The specialized group a card can join.
fn card_group_key(
    transcript: &Transcript,
    fold: Option<&FoldState>,
    entry: &TranscriptEntry,
    verbosity: Verbosity,
) -> Option<CardGroupKey> {
    if let Some(process) = entry.process_card() {
        if process.display_state != ProcessDisplayState::Completed
            || process.exit_code != Some(0)
            || process.masked_exit()
        {
            return None;
        }
        return match verbosity {
            // Without the launch, this could be the only visible result of a check.
            Verbosity::Low => process.launch_kind.map(|_| CardGroupKey::Work),
            Verbosity::Medium => Some(CardGroupKey::Process),
            Verbosity::High => None,
        };
    }
    let card = entry.tool_card()?;
    if card.script.is_some() || card.user_shell || card.masked_exit() {
        return None;
    }
    if verbosity == Verbosity::Low {
        if groups::routine_miss(card) {
            return Some(CardGroupKey::Work);
        }
        if groups::failed_command(card) {
            if card.is_check_finding()
                && fold.is_some_and(|state| {
                    state.check_context(transcript, entry) == CheckContext::ResolvedAfterEdit
                })
            {
                return Some(CardGroupKey::Work);
            }
            return Some(CardGroupKey::Retry);
        }
        if card.status != ToolStatus::Done {
            return None;
        }
        // Keep inconclusive verification visible; a completed launch isn't a passed check.
        if ActionFamily::from(card.action_kind()) == ActionFamily::Verification
            && card.exit_code != Some(0)
        {
            return None;
        }
        return Some(CardGroupKey::Work);
    }
    if verbosity == Verbosity::High {
        return (card.status == ToolStatus::Done && is_exploration(entry))
            .then_some(CardGroupKey::Explore);
    }
    if is_exploration(entry) {
        Some(CardGroupKey::Explore)
    } else if card.mcp_target().is_some() {
        Some(CardGroupKey::Mcp(card.name.clone(), card.friendly_verb()))
    } else if card.status == ToolStatus::Done {
        Some(CardGroupKey::Tool(
            card.name.clone(),
            card.action_label.as_ref().map(|label| label.verb),
        ))
    } else {
        None
    }
}

/// Find the Medium group containing a card.
#[cfg(test)]
pub(crate) fn card_run(
    transcript: &Transcript,
    entry_id: TranscriptEntryId,
) -> Option<(TranscriptEntryId, Vec<TranscriptEntryId>)> {
    card_run_for(transcript, entry_id, Verbosity::Medium, None, None)
}

/// Walk the same visible neighbours in either direction. A tool-only reply can
/// disappear between attempts, but a visible reply or turn boundary ends a group.
fn card_run_for(
    transcript: &Transcript,
    entry_id: TranscriptEntryId,
    verbosity: Verbosity,
    active_edit: Option<TranscriptEntryId>,
    fold: Option<&FoldState>,
) -> Option<(TranscriptEntryId, Vec<TranscriptEntryId>)> {
    // Reserve a successful retry for the preceding failure, even when looking
    // backwards from an Activity group that would otherwise absorb the success.
    let key_at = |entry: &TranscriptEntry| {
        if Some(entry.id) == active_edit {
            return None;
        }
        if verbosity == Verbosity::Low
            && entry
                .tool_card()
                .is_some_and(|card| card.exit_code == Some(0))
            && shown_before_for(transcript, entry.id, verbosity)
                .is_some_and(|prev| groups::retry_follows(prev, entry))
        {
            return Some(CardGroupKey::Retry);
        }
        card_group_key(transcript, fold, entry, verbosity)
    };
    let mut start = transcript.entry(entry_id)?;
    let key = key_at(start)?;
    let joins = |left: &TranscriptEntry, right: &TranscriptEntry| {
        if key == CardGroupKey::Retry {
            return groups::retry_follows(left, right);
        }
        left.run_summary().is_none()
            && left.moved_to().is_none()
            && key_at(left).as_ref() == Some(&key)
            && key_at(right).as_ref() == Some(&key)
    };
    while let Some(previous) = shown_before_for(transcript, start.id, verbosity)
        && joins(previous, start)
    {
        start = previous;
    }
    let mut members = vec![start.id];
    let mut current = start;
    while let Some(next) = shown_after_for(transcript, current.id, verbosity)
        && joins(current, next)
    {
        members.push(next.id);
        current = next;
    }
    let collapsible = match key {
        CardGroupKey::Retry => current.tool_card()?.status == ToolStatus::Done,
        CardGroupKey::Work if members.len() == 1 => start.tool_card()?.status == ToolStatus::Error,
        _ => members.len() >= 2,
    };
    collapsible.then_some((start.id, members))
}

fn collapsed_group_start(
    fold: &FoldState,
    transcript: &Transcript,
    entry_id: TranscriptEntryId,
) -> Option<RowAnchor> {
    CardGroups::for_entry(transcript, entry_id, fold)?.collapsed(fold)
}

fn visible_header(
    fold: &FoldState,
    transcript: &Transcript,
    entry_id: TranscriptEntryId,
) -> RowAnchor {
    let header = RowAnchor {
        entry_id,
        position: RowPosition::Header,
    };
    // Header still denotes the open activity when its first subgroup is closed.
    collapsed_group_start(fold, transcript, entry_id)
        .filter(|anchor| anchor.entry_id != entry_id)
        .unwrap_or(header)
}

fn continuation_indent(width: usize, indent: usize) -> usize {
    // Leave room for at least a full tab stop on the continuation.
    if width > indent + 4 { indent } else { 0 }
}

/// Measure a formatted diff line with the same gutter, tab stops and grapheme
/// boundaries as `build_card_text_row`. The prefix offset is in bytes.
pub(crate) fn card_line_height(line: &str, prefix: usize, width: usize) -> usize {
    let indent = continuation_indent(width, line[..prefix].width());
    let mut height = 1;
    let mut column = 0;
    for grapheme in line.graphemes(true) {
        if is_line_break(grapheme) {
            height += 1;
            column = 0;
            continue;
        }
        let cells = sanitize_grapheme(grapheme, column).width();
        if column >= width || (column > 0 && column + cells > width) {
            height += 1;
            column = indent + sanitize_grapheme(grapheme, indent).width();
        } else {
            column += cells;
        }
    }
    height
}

fn is_line_break(grapheme: &str) -> bool {
    matches!(grapheme, "\n" | "\r\n" | "\r")
}

fn line_break_prefix_len(source: &str) -> Option<usize> {
    if source.starts_with("\r\n") {
        Some(2)
    } else if source.starts_with('\n') || source.starts_with('\r') {
        Some(1)
    } else {
        None
    }
}

pub(crate) fn sanitize_grapheme(grapheme: &str, column: usize) -> String {
    if grapheme == "\t" {
        return " ".repeat(4 - (column % 4));
    }
    grapheme
        .chars()
        .map(|character| {
            if terminal_control_character(character) {
                '\u{fffd}'
            } else {
                character
            }
        })
        .collect()
}

fn terminal_control_character(character: char) -> bool {
    character.is_control() || crate::is_bidi_control(character)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::RunTotals;
    use std::fmt::Write as _;

    fn prose_rows(source: &str, width: usize) -> Vec<TranscriptRow> {
        let mut transcript = Transcript::default();
        transcript.append_exchange("prompt".into());
        transcript.complete_message(1, source.into());
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, width, 200);
        viewport
            .visible_rows(&transcript, &mut cache)
            .into_iter()
            .filter(|row| {
                row.role == TranscriptRole::Assistant && row.kind == TranscriptRowKind::Content
            })
            .collect()
    }

    #[test]
    fn reading_prose_separates_headings_paragraphs_and_fences_once() {
        let rows = prose_rows(
            "## Heading\nFirst paragraph.\n\nSecond paragraph.\n\n```text\nsample\n```\n\nEnd.",
            40,
        );
        assert_eq!(
            row_text(&rows),
            [
                "Heading",
                "",
                "First paragraph.",
                "",
                "Second paragraph.",
                "",
                "sample",
                "",
                "End."
            ]
        );
        assert_eq!(
            rows[0].spans[0].style.block,
            crate::markdown::BlockStyle::Heading(2)
        );
        // Paragraph gaps are plain transcript background, not extra code surfaces.
        assert!(
            rows[7]
                .spans
                .iter()
                .all(|span| span.style.block != crate::markdown::BlockStyle::Code)
        );
    }

    #[test]
    fn numbered_list_continuations_follow_the_marker_width() {
        let rows = prose_rows("9. alpha beta gamma delta\n10. epsilon zeta eta theta", 12);
        assert_eq!(
            row_text(&rows),
            [
                "9. alpha",
                "   beta",
                "   gamma",
                "   delta",
                "",
                "10. epsilon",
                "    zeta eta",
                "    theta"
            ]
        );
        assert!(rows.iter().all(|row| row.plain_text().width() <= 12));
    }

    #[test]
    fn nested_lists_and_checkboxes_keep_their_hanging_indent() {
        let rows = prose_rows(
            "- parent\n  - nested words wrap\n  - next\n- [x] alpha beta gamma",
            12,
        );
        assert_eq!(
            row_text(&rows),
            [
                "• parent",
                "  • nested",
                "    words",
                "    wrap",
                "  • next",
                "",
                "• ☑ alpha",
                "    beta",
                "    gamma"
            ]
        );
        let source = "- **alpha beta** [gamma delta](https://example.test) `epsilon zeta`";
        let rows = prose_rows(source, 12);
        assert!(
            rows.iter()
                .skip(1)
                .all(|row| row.plain_text().starts_with("  "))
        );
        assert_eq!(
            rows.iter()
                .map(TranscriptRow::plain_text)
                .collect::<Vec<_>>()
                .join(" ")
                .split_whitespace()
                .collect::<Vec<_>>(),
            ["•", "alpha", "beta", "gamma", "delta", "epsilon", "zeta"]
        );
        assert!(
            rows.iter()
                .flat_map(|row| &row.spans)
                .any(
                    |span| span.style.inline == crate::markdown::InlineStyle::Link
                        && span.text.contains("gamma")
                )
        );
        assert!(
            rows.iter()
                .flat_map(|row| &row.spans)
                .any(
                    |span| span.style.inline == crate::markdown::InlineStyle::Code
                        && span.text.contains("epsilon")
                )
        );
    }

    #[test]
    fn list_wrapping_progresses_on_tiny_widths_without_losing_graphemes() {
        for width in 1..=12 {
            let source = "123. 界e\u{301}界abcdefgh";
            let rows = prose_rows(source, width);
            let visible = rows
                .iter()
                .map(TranscriptRow::plain_text)
                .collect::<Vec<_>>()
                .concat()
                .replace(' ', "");
            assert_eq!(visible, "123.界e\u{301}界abcdefgh", "width={width}");
            assert!(rows.len() < 30, "width={width}");
            assert!(
                rows.iter()
                    .flat_map(|row| &row.spans)
                    .all(|span| span.affinity.source_offset <= source.len())
            );
        }
    }

    #[test]
    fn streamed_reading_layout_matches_fresh_rows_after_resize_and_completion() {
        let mut transcript = Transcript::default();
        transcript.append_exchange("prompt".into());
        let mut cache = TranscriptRowCache::default();
        let mut viewport = TranscriptViewport::default();
        let mut source = String::new();
        for chunk in [
            "## Plan\n\nStart with **the layout**.\n\n",
            "9. alpha beta gamma delta\n",
            "10. epsilon zeta eta theta\n\n",
            "    More detail for this item.\n\n",
            "    ```text\n    sample code\n    ```\n\n",
            "Then check [the result](https://example.test).",
        ] {
            source.push_str(chunk);
            transcript.append_message_delta(1, chunk);
            for width in [24, 12, 40] {
                viewport.set_geometry(&transcript, &mut cache, width, 200);
                let actual = viewport
                    .visible_rows(&transcript, &mut cache)
                    .into_iter()
                    .filter(|row| {
                        row.role == TranscriptRole::Assistant
                            && row.kind == TranscriptRowKind::Content
                    })
                    .map(|row| row.plain_text())
                    .collect::<Vec<_>>();
                assert_eq!(
                    actual,
                    row_text(&prose_rows(&source, width)),
                    "width={width}, source={source:?}"
                );
            }
        }
        transcript.complete_message(1, source.clone());
        let actual = viewport
            .visible_rows(&transcript, &mut cache)
            .into_iter()
            .filter(|row| {
                row.role == TranscriptRole::Assistant && row.kind == TranscriptRowKind::Content
            })
            .map(|row| row.plain_text())
            .collect::<Vec<_>>();
        assert_eq!(actual, row_text(&prose_rows(&source, 40)));
    }

    #[test]
    fn user_prose_wraps_at_words_and_long_tokens_still_wrap_safely() {
        let mut transcript = Transcript::default();
        let user = transcript.append_prompt("alpha beta gamma delta abcdefghijklmn".into());
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 12, 10);

        let content = viewport
            .visible_rows(&transcript, &mut cache)
            .into_iter()
            .filter(|row| row.anchor.entry_id == user && row.kind == TranscriptRowKind::Content)
            .map(|row| row.plain_text())
            .collect::<Vec<_>>();

        assert_eq!(content, ["alpha beta", "gamma delta", "abcdefghijkl", "mn"]);
    }

    #[test]
    fn prose_caps_but_code_stays_wide() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("explain".into());
        let prose = "word ".repeat(40);
        let code = format!("let value = {};", "x".repeat(130));
        let item = format!("- item {prose}\n\n  ```rust\n  {code}\n  ```");
        let quote = format!("> quoted {prose}\n>\n> ```\n> {code}\n> ```");
        let cell = "y".repeat(120);
        let table =
            format!("- table {prose}\n\n  | a | b |\n  |---|---|\n  | {cell} | z |\n\n  {prose}");
        let answer = transcript
            .complete_message(
                1,
                format!("{prose}\n\n```rust\n{code}\n```\n\n{item}\n\n{quote}\n\n{table}"),
            )
            .unwrap();
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 160, 120);

        let rows = viewport
            .visible_rows(&transcript, &mut cache)
            .into_iter()
            .filter(|row| row.anchor.entry_id == answer)
            .map(|row| row.plain_text())
            .collect::<Vec<_>>();

        // Lists and quotes holding code or a table still cap their prose, while the
        // code and table rows inside them keep the full width.
        let prose_rows = rows.iter().filter(|row| {
            row.contains("word") && !row.contains("let value") && !row.contains(&cell)
        });
        assert!(prose_rows.clone().count() >= 10, "{rows:#?}");
        assert!(
            prose_rows.clone().all(|row| row.trim_end().width() <= 100),
            "{rows:#?}"
        );
        assert!(
            prose_rows.clone().any(|row| row.trim_end().width() > 88),
            "{rows:#?}"
        );
        assert!(rows.iter().any(|row| row.contains(&code)), "{rows:#?}");
        assert!(
            rows.iter()
                .any(|row| row.starts_with("│ ") && row.contains(&code)),
            "{rows:#?}"
        );
        assert!(rows.iter().any(|row| row.contains(&cell)), "{rows:#?}");
    }

    #[test]
    fn summary_row_ends_the_turn() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("first".into());
        let reply = transcript.append_message_delta(1, "done");
        transcript.complete_message(1, "done".into());
        let mut cache = TranscriptRowCache::medium();
        let mut viewport = TranscriptViewport::default();
        viewport.set_geometry(&transcript, &mut cache, 60, 20);
        // Rows cached before the run completes still lead to its summary after.
        viewport.visible_rows(&transcript, &mut cache);
        assert!(transcript.attach_run_summary(RunTotals::finished(4_000, 1)));
        viewport.reduce(TranscriptViewAction::OutputChanged, &transcript, &mut cache);
        // Following the tail, the summary is the last row.
        let rows = viewport.visible_rows(&transcript, &mut cache);
        let last = rows.last().unwrap();
        assert_eq!(last.kind, TranscriptRowKind::RunSummary);
        assert_eq!(last.plain_text(), "4.0s · 1 tool");

        transcript.append_prompt("second".into());
        viewport.reduce(TranscriptViewAction::OutputChanged, &transcript, &mut cache);
        let summary = RowAnchor {
            entry_id: reply,
            position: RowPosition::RunSummary,
        };
        let spacer = RowAnchor {
            entry_id: reply,
            position: RowPosition::Spacer,
        };
        // Walking back from the gap passes the summary, then the reply's text.
        assert_eq!(
            cache.previous_anchor(&transcript, spacer, 60),
            Some(summary)
        );
        let before = cache.previous_anchor(&transcript, summary, 60).unwrap();
        assert_eq!(before.entry_id, reply);
        assert!(matches!(
            before.position,
            RowPosition::Markdown(_) | RowPosition::Content(_)
        ));
        assert_eq!(
            cache.row_at(&transcript, before, 60).unwrap().next,
            Some(summary)
        );
    }

    #[test]
    fn divider_follows_summary() {
        let mut transcript = Transcript::default();
        // A move before any reply has nothing to sit under.
        assert!(!transcript.attach_directory_change(None, "/work/early".into()));
        transcript.append_prompt("first".into());
        assert!(!transcript.attach_directory_change(None, "/work/early".into()));
        let reply = transcript.append_message_delta(1, "done");
        transcript.complete_message(1, "done".into());
        assert!(transcript.attach_run_summary(RunTotals::finished(4_000, 1)));
        let mut cache = TranscriptRowCache::default();
        let mut viewport = TranscriptViewport::default();
        viewport.set_geometry(&transcript, &mut cache, 60, 20);
        // Rows cached before the move still lead to its divider after.
        viewport.visible_rows(&transcript, &mut cache);
        assert!(transcript.attach_directory_change(None, "/work/old".into()));
        assert!(transcript.attach_directory_change(None, "/work/app\u{1b}[2J".into()));
        viewport.reduce(TranscriptViewAction::OutputChanged, &transcript, &mut cache);
        let rows = viewport.visible_rows(&transcript, &mut cache);
        let [.., summary, divider] = rows.as_slice() else {
            panic!("expected a summary and a divider: {rows:#?}");
        };
        assert_eq!(summary.kind, TranscriptRowKind::RunSummary);
        assert_eq!(divider.kind, TranscriptRowKind::DirectoryChange);
        // The latest move replaces an earlier one, and its controls stay inert.
        assert!(divider.plain_text().starts_with("── Working in /work/app"));
        assert!(!divider.plain_text().contains('\u{1b}'));

        transcript.append_prompt("second".into());
        viewport.reduce(TranscriptViewAction::OutputChanged, &transcript, &mut cache);
        let at = |position| RowAnchor {
            entry_id: reply,
            position,
        };
        // Walking back from the gap passes the divider, then the summary.
        assert_eq!(
            cache.previous_anchor(&transcript, at(RowPosition::Spacer), 60),
            Some(at(RowPosition::DirectoryChange))
        );
        assert_eq!(
            cache.previous_anchor(&transcript, at(RowPosition::DirectoryChange), 60),
            Some(at(RowPosition::RunSummary))
        );
        assert_eq!(
            cache
                .row_at(&transcript, at(RowPosition::RunSummary), 60)
                .unwrap()
                .next,
            Some(at(RowPosition::DirectoryChange))
        );
    }

    #[test]
    fn round_trip_shows_no_divider() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("first".into());
        transcript.complete_message(1, "done".into());
        let moved = |transcript: &Transcript| transcript.entries()[1].moved_to().map(str::to_owned);
        // A failed move into another project saves the move and then the move back.
        assert!(transcript.attach_directory_change(Some("/a".into()), "/b".into()));
        assert!(transcript.attach_directory_change(Some("/b".into()), "/a".into()));
        assert_eq!(moved(&transcript), None);
        assert!(transcript.attach_directory_change(Some("/a".into()), "/b".into()));
        assert!(transcript.attach_directory_change(Some("/b".into()), "/c".into()));
        assert_eq!(moved(&transcript).as_deref(), Some("/c"));
    }

    #[test]
    fn summaries_follow_verbosity_and_width() {
        let mut transcript = Transcript::default();
        let mut cache = TranscriptRowCache::default();
        for turn in 1..=2 {
            transcript.append_prompt("Check the docs".into());
            let cost = crate::web_search::message_cost(&serde_json::json!({
                "content": "Done.",
                "cost": {"estimated_usd": "0.04"},
            }));
            let entry_id = transcript
                .complete_message_with_cost(turn, "Done.".into(), cost)
                .unwrap();
            assert!(transcript.attach_run_summary(RunTotals {
                mode: Some("plan".into()),
                model: Some("模型".into()),
                effort: Some("high".into()),
                output_tokens: Some(168),
                model_ms: Some(10_000),
                ..RunTotals::finished(12_000, 4)
            }));
            let anchor = RowAnchor {
                entry_id,
                position: RowPosition::RunSummary,
            };
            let mut summary = |verbosity, width| {
                cache.fold_mut().set_verbosity(verbosity);
                cache
                    .row_at(&transcript, anchor, width)
                    .unwrap()
                    .row
                    .plain_text()
            };
            assert_eq!(summary(Verbosity::Low, 80), "12s");
            let medium = if turn == 1 {
                "Plan · 12s · 4 tools"
            } else {
                "12s · 4 tools"
            };
            assert_eq!(summary(Verbosity::Medium, 80), medium);
            let high = "Plan · 12s · 4 tools · 模型 · high · 17 tok/s · $0.040";
            assert_eq!(summary(Verbosity::High, high.width()), high);
            assert_eq!(
                summary(Verbosity::High, high.width() - 1),
                "Plan · 12s · 4 tools · $0.040"
            );
            assert_eq!(summary(Verbosity::High, 13), "12s · 4 tools");
            assert_eq!(summary(Verbosity::High, 5), "12s");
        }
    }

    #[test]
    fn large_edits_keep_paired_counts() {
        use crate::tool_detail::{EditDetailHunk, EditDetailSource, ToolDetailSource};

        let mut transcript = Transcript::default();
        transcript.append_prompt("Replace the data".into());
        let entry_id = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "replace".into(),
            name: "edit".into(),
            detail_source: ToolDetailSource::Edit(EditDetailSource {
                path: "data.txt".into(),
                hunks: vec![EditDetailHunk {
                    old_text: "a\n".repeat(1234),
                    new_text: "b\n".repeat(4321),
                }],
            }),
            arguments: serde_json::json!({"path": "data.txt"}),
        });
        let mut result = tool_result("replace", "ok");
        result.name = "edit".into();
        transcript.observe_tool_result(result);
        assert!(transcript.attach_run_summary(RunTotals {
            outcome: "cancelled".into(),
            model: Some("長".repeat(128)),
            ..RunTotals::finished(18_000, 2)
        }));
        let mut cache = TranscriptRowCache::default();
        let anchor = RowAnchor {
            entry_id,
            position: RowPosition::RunSummary,
        };
        for (width, expected) in [
            (40, "⊘ Cancelled · +4321 −1234 1f · 18s"),
            (24, "Cancelled +4321 −1234 1f"),
            (23, "Cancelled 1f 18s"),
            (9, "Cancelled"),
        ] {
            let row = cache.row_at(&transcript, anchor, width).unwrap().row;
            assert_eq!(row.plain_text(), expected, "width {width}");
            assert_eq!(row.fold_hint, FoldHint::None);
        }
    }

    #[test]
    fn missing_duration_respects_verbosity() {
        let mut transcript = Transcript::default();
        let mut cache = TranscriptRowCache::default();
        for (turn, mode, expected) in [(1, Some("build"), "Build"), (2, None, "Completed")] {
            transcript.append_prompt("Explain".into());
            let entry_id = transcript.complete_message(turn, "Done.".into()).unwrap();
            assert!(transcript.attach_run_summary(RunTotals {
                outcome: "completed".into(),
                mode: mode.map(str::to_owned),
                output_tokens: Some(3100),
                model_ms: Some(100_000),
                ..RunTotals::default()
            }));
            let anchor = RowAnchor {
                entry_id,
                position: RowPosition::RunSummary,
            };
            for verbosity in [Verbosity::Low, Verbosity::Medium] {
                cache.fold_mut().set_verbosity(verbosity);
                let row = cache.row_at(&transcript, anchor, 80).unwrap().row;
                assert_eq!(row.plain_text(), expected);
            }
            cache.fold_mut().set_verbosity(Verbosity::High);
            let row = cache.row_at(&transcript, anchor, 80).unwrap().row;
            assert!(row.plain_text().ends_with("31 tok/s"));
        }
    }

    #[test]
    fn summary_row_is_inert() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("first".into());
        transcript.complete_message(1, "done".into());
        assert!(transcript.attach_run_summary(RunTotals {
            outcome: "completed".into(),
            model: Some(format!("evil\u{1b}[2J{}", "x".repeat(200))),
            ..RunTotals::default()
        }));
        let mut cache = TranscriptRowCache::default();
        let mut viewport = TranscriptViewport::default();
        viewport.set_geometry(&transcript, &mut cache, 40, 20);
        let rows = viewport.visible_rows(&transcript, &mut cache);
        let summary = rows.last().unwrap().plain_text();
        // Provider-named text cannot reach the terminal as a control sequence, and the
        // row stays one line.
        assert!(!summary.contains('\u{1b}'), "{summary:?}");
        assert!(
            summary.width() <= 40 && summary.ends_with('…'),
            "{summary:?}"
        );
    }

    /// A finished one-prompt turn whose reply ran `searches` and cost `usd`.
    fn searched_reply(text: &str, usd: Option<&str>, searches: &[serde_json::Value]) -> Transcript {
        let mut transcript = Transcript::default();
        transcript.append_prompt("ask".into());
        transcript.begin_message(1);
        for search in searches {
            transcript.observe_search(1, crate::web_search::search(search));
        }
        let cost = crate::web_search::message_cost(&serde_json::json!({
            "content": text,
            "cost": {"estimated_usd": usd},
        }));
        transcript.complete_message_with_cost(1, text.into(), cost);
        transcript
    }

    fn docs_search() -> serde_json::Value {
        serde_json::json!({"query": "docs", "sources": [
            {"url": "https://example.com/a"}, {"url": "https://example.com/b"},
            {"url": "https://docs.rs/x"},
        ]})
    }

    fn tail_rows(transcript: &Transcript) -> Vec<TranscriptRow> {
        let mut cache = TranscriptRowCache::default();
        let mut viewport = TranscriptViewport::default();
        viewport.set_geometry(transcript, &mut cache, 60, 12);
        viewport.visible_rows(transcript, &mut cache)
    }

    fn row_text(rows: &[TranscriptRow]) -> Vec<String> {
        rows.iter().map(TranscriptRow::plain_text).collect()
    }

    #[test]
    fn replies_show_no_cost() {
        let oversized = "word ".repeat(MARKDOWN_SOURCE_MAX_BYTES / 4);
        for text in ["**done**", oversized.as_str()] {
            let mut transcript = searched_reply(text, Some("0.02"), &[]);
            assert!(transcript.attach_run_summary(RunTotals::finished(4_000, 0)));
            // The cost still feeds the side panel's totals.
            assert!(transcript.entries()[1].cost().is_some());
            let rows = tail_rows(&transcript);
            assert!(
                row_text(&rows).iter().all(|row| !row.contains("cost")),
                "{rows:#?}"
            );
            assert_eq!(rows.last().unwrap().kind, TranscriptRowKind::RunSummary);
        }
    }

    #[test]
    fn searches_precede_reply_text() {
        let oversized = "word ".repeat(MARKDOWN_SOURCE_MAX_BYTES / 4);
        let opened = serde_json::json!({"action": "open_page",
            "sources": [{"url": "https://docs.rs/x"}]});
        for text in ["**done**", oversized.as_str()] {
            let transcript = searched_reply(text, None, &[docs_search(), opened.clone()]);
            let reply = transcript.entries()[1].id;
            let mut cache = TranscriptRowCache::default();
            let mut viewport = TranscriptViewport::default();
            viewport.set_geometry(&transcript, &mut cache, 60, 12);
            viewport.reduce(TranscriptViewAction::Home, &transcript, &mut cache);
            let rows = viewport.visible_rows(&transcript, &mut cache);
            let text = row_text(&rows);
            let header = text.iter().position(|row| row == "✦ Wisp").expect("header");
            assert_eq!(
                text[header - 2..header],
                [
                    "• Searched the web for “docs” · example.com, docs.rs".to_owned(),
                    "• Opened docs.rs".to_owned(),
                ],
                "{text:#?}"
            );
            assert_eq!(rows[header - 2].kind, TranscriptRowKind::Evidence);
            assert_eq!(
                rows[header - 2].tone,
                TranscriptRowTone::Action(ActionFamily::External, ActionMark::Done)
            );
            assert!(text[header + 1].starts_with("word") || text[header + 1] == "done");
            // Walking back from the reply's first row passes every search row.
            let mut anchor = rows[header + 1].anchor;
            for expected in (header - 2..=header).rev() {
                anchor = cache.previous_anchor(&transcript, anchor, 60).unwrap();
                assert_eq!(anchor, rows[expected].anchor);
            }
            assert_eq!(anchor.entry_id, reply);
        }
    }

    #[test]
    fn narrow_search_counts_hidden_sites() {
        let transcript = searched_reply("done", None, &[docs_search()]);
        let mut cache = TranscriptRowCache::default();
        let row = cache
            .row_at(
                &transcript,
                RowAnchor {
                    entry_id: transcript.entries()[1].id,
                    position: RowPosition::Header,
                },
                47,
            )
            .unwrap()
            .row;
        assert_eq!(
            row.plain_text(),
            "• Searched the web for “docs” · example.com +1"
        );
    }

    #[test]
    fn page_actions_name_the_target_and_do_not_claim_success_on_failure() {
        for (action, query, source, error, expected) in [
            (
                "find_in_page",
                "derive",
                "https://docs.rs/serde",
                None,
                "• Searched docs.rs for “derive”",
            ),
            (
                "find_in_page",
                "derive",
                "https://docs.rs/serde",
                Some("timeout"),
                "✗ Page search failed: docs.rs for “derive”",
            ),
            (
                "open_page",
                "",
                "https://user:secret@docs.rs/private",
                Some("timeout"),
                "✗ Open failed: docs.rs",
            ),
            ("open_page", "", "", None, "• Opened web page"),
            ("search", "", "", Some("timeout"), "✗ Web search failed"),
        ] {
            let sources = if source.is_empty() {
                vec![]
            } else {
                vec![serde_json::json!({"url":source})]
            };
            let search =
                serde_json::json!({"action":action,"query":query,"sources":sources,"error":error});
            let rows = tail_rows(&searched_reply("done", None, &[search]));
            let row = rows
                .iter()
                .find(|row| row.kind == TranscriptRowKind::Evidence)
                .unwrap();
            assert_eq!(row.plain_text(), expected);
        }
    }

    #[test]
    fn failed_search_says_so() {
        let failed = serde_json::json!({"query": "docs", "error": "timeout"});
        let rows = tail_rows(&searched_reply("done", None, &[failed]));
        let row = rows
            .iter()
            .find(|row| row.kind == TranscriptRowKind::Evidence)
            .unwrap();
        assert_eq!(row.plain_text(), "✗ Web search failed: “docs”");
        assert_eq!(
            row.tone,
            TranscriptRowTone::Action(ActionFamily::External, ActionMark::Failed)
        );
    }

    #[test]
    fn search_mid_reply_keeps_body() {
        let search = serde_json::json!({"query": "docs", "sources": []});
        let mut transcript = Transcript::default();
        transcript.append_prompt("ask".into());
        transcript.append_thinking_delta(1, "plan");
        let reply = transcript.append_message_delta(1, "first part\n\nsecond part");
        let mut cache = TranscriptRowCache::medium();
        let mut viewport = TranscriptViewport::default();
        viewport.set_geometry(&transcript, &mut cache, 60, 12);
        let body = |rows: &[TranscriptRow]| {
            rows.iter()
                .filter(|row| {
                    row.kind == TranscriptRowKind::Content && row.role == TranscriptRole::Assistant
                })
                .map(TranscriptRow::plain_text)
                .collect::<Vec<_>>()
        };
        let before = body(&viewport.visible_rows(&transcript, &mut cache));
        cache.reset_work();
        transcript.observe_search(1, crate::web_search::search(&search));
        viewport.reduce(TranscriptViewAction::OutputChanged, &transcript, &mut cache);
        let rows = viewport.visible_rows(&transcript, &mut cache);
        // The reply's source did not change, so only its open last block is parsed again.
        assert_eq!(cache.work().markdown_full_reparses, 0);
        assert!(cache.work().markdown_source_bytes_parsed <= "second part".len() + 1);
        assert_eq!(body(&rows), before);
        let thought = RowAnchor {
            entry_id: reply,
            position: RowPosition::Header,
        };
        let evidence = RowAnchor {
            entry_id: reply,
            position: RowPosition::Evidence(0),
        };
        assert_eq!(
            cache.row_at(&transcript, thought, 60).unwrap().next,
            Some(evidence)
        );
        assert_eq!(
            cache.previous_anchor(&transcript, evidence, 60),
            Some(thought)
        );
        let text = rows
            .iter()
            .map(TranscriptRow::plain_text)
            .collect::<Vec<_>>();
        let searched = rows
            .iter()
            .position(|row| row.kind == TranscriptRowKind::Evidence)
            .unwrap();
        assert_eq!(
            &text[searched + 1..searched + 3],
            ["✦ Wisp", "first part"],
            "{text:#?}"
        );
    }

    #[test]
    fn search_only_reply_ends_cleanly() {
        let mut transcript = searched_reply("", None, &[docs_search()]);
        assert!(transcript.attach_run_summary(RunTotals::finished(4_000, 0)));
        let text = row_text(&tail_rows(&transcript));
        assert!(!text.iter().any(|row| row == "✦ Wisp"), "{text:#?}");
        assert_eq!(
            text[text.len() - 2..],
            [
                "• Searched the web for “docs” · example.com, docs.rs".to_owned(),
                "4.0s".into()
            ],
            "{text:#?}"
        );
    }

    #[test]
    fn running_cut_rows_expand() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("read".into());
        let card = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "r1".into(),
            name: "read".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({"path": "/zz/src/some/deeply/nested/module.rs"}),
        });
        // While the call runs, its live timer takes the right columns; an action cut
        // short to make room can still be expanded.
        for width in 40..80 {
            let mut viewport = TranscriptViewport::default();
            let mut cache = TranscriptRowCache::default();
            viewport.set_geometry(&transcript, &mut cache, width, 20);
            let action = viewport
                .visible_rows(&transcript, &mut cache)
                .into_iter()
                .find(|row| {
                    row.anchor.entry_id == card && row.kind == TranscriptRowKind::CardAction
                })
                .unwrap();
            if action.plain_text().contains('…') {
                assert_ne!(
                    action.fold_hint,
                    FoldHint::None,
                    "width {width}: {action:?}"
                );
            }
        }
    }

    #[test]
    fn proposal_labels_follow_execution_state_not_configuration_state() {
        use crate::tool_cards::{ToolCallInput, ToolCardSnapshot};
        let input = ToolCallInput {
            call_id: "p".into(),
            name: "propose_mcp_server_change".into(),
            arguments: serde_json::json!({"name":"linear", "action":"disable"}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
        };
        for (status, expected) in [
            (ToolStatus::Running, "Proposing disabling MCP server linear"),
            (
                ToolStatus::AwaitingApproval,
                "Propose disabling MCP server linear   awaiting approval",
            ),
            (
                ToolStatus::Denied,
                "Propose disabling MCP server linear · denied",
            ),
            (ToolStatus::Done, "Proposed disabling MCP server linear"),
        ] {
            let card = ToolCardSnapshot::requested(&input, status);
            let mut line = tool_action_projection(&card).0;
            push_tool_state(&mut line, &card);
            assert_eq!(
                line.trim(),
                format!("{}{expected}", ActionMark::from(status).marker())
            );
        }
        let invalid = ToolCallInput {
            arguments: serde_json::json!({"action":"disable"}),
            ..input
        };
        let card = ToolCardSnapshot::requested(&invalid, ToolStatus::Error);
        assert_eq!(
            tool_action_projection(&card).0,
            "✗ Proposal failed: MCP server change"
        );
    }

    #[test]
    fn listing_tools_does_not_fold_under_a_search_verb() {
        let mut transcript = Transcript::default();
        let mut ids = Vec::new();
        for (id, query) in [("a", ""), ("b", "issue"), ("c", "docs")] {
            ids.push(
                transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
                    call_id: id.into(),
                    name: "tool_search".into(),
                    arguments: serde_json::json!({"query":query}),
                    detail_source: crate::tool_detail::ToolDetailSource::None,
                }),
            );
            let mut result = tool_result(id, "ok");
            result.name = "tool_search".into();
            transcript.observe_tool_result(result);
        }
        assert!(card_run(&transcript, ids[0]).is_none());
        assert_eq!(
            card_run(&transcript, ids[1]),
            Some((ids[1], ids[1..].to_vec()))
        );
    }

    #[test]
    fn cut_rows_offer_expand() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("read".into());
        let card = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "r1".into(),
            name: "read".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({"path": "/zz/src/some/deeply/nested/module.rs"}),
        });
        let mut result = tool_result("r1", "");
        result.duration_ms = Some(1500);
        transcript.observe_tool_result(result);
        // At every width, an action cut short to make room for the duration can
        // still be expanded to show it whole.
        for width in 40..80 {
            let mut viewport = TranscriptViewport::default();
            let mut cache = TranscriptRowCache::default();
            viewport.set_geometry(&transcript, &mut cache, width, 20);
            let action = viewport
                .visible_rows(&transcript, &mut cache)
                .into_iter()
                .find(|row| {
                    row.anchor.entry_id == card && row.kind == TranscriptRowKind::CardAction
                })
                .unwrap();
            if action.plain_text().contains('…') {
                assert_ne!(
                    action.fold_hint,
                    FoldHint::None,
                    "width {width}: {action:?}"
                );
            }
        }
    }

    #[test]
    fn thought_row_shows_duration() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("think".into());
        let answer = transcript.append_thinking_delta(1, "first\nsecond");
        transcript.append_message_delta(1, "answer");
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::medium();
        viewport.set_geometry(&transcript, &mut cache, 80, 20);

        let thought = viewport
            .visible_rows(&transcript, &mut cache)
            .into_iter()
            .find(|row| row.anchor.entry_id == answer && row.kind == TranscriptRowKind::Thought)
            .unwrap();

        // How long it took follows the label, then the first line summarizes it.
        let text = thought.plain_text();
        let (heading, summary) = text.split_once("   ").unwrap();
        assert!(heading.starts_with("◆ Thought for "), "{text}");
        assert!(heading.ends_with('s'), "{text}");
        assert_eq!(summary, "first");
        assert_eq!(
            thought.fold_arrow,
            Some(FoldArrow {
                column: u16::try_from(heading.width() + 1).unwrap(),
                expanded: false
            })
        );
        assert_eq!(thought.trailing, None);
    }

    #[test]
    fn thought_summary_drops_markdown_markup() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("think".into());
        let answer = transcript.append_thinking_delta(1, "**Refining `the` Design**\n\nbody");
        transcript.append_message_delta(1, "answer");
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::medium();
        viewport.set_geometry(&transcript, &mut cache, 80, 20);

        let thought = viewport
            .visible_rows(&transcript, &mut cache)
            .into_iter()
            .find(|row| row.anchor.entry_id == answer && row.kind == TranscriptRowKind::Thought)
            .unwrap();

        let text = thought.plain_text();
        assert!(text.ends_with("   Refining the Design"), "{text}");
    }

    /// A finished read of `path`, with no prompt of its own.
    fn finished_read(transcript: &mut Transcript, path: &str) -> TranscriptEntryId {
        let card = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: path.into(),
            name: "read".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({"path": path}),
        });
        transcript.observe_tool_result(tool_result(path, "contents"));
        card
    }

    /// A reply that only called tools: it wrote nothing, and its entry carries its cost.
    fn tool_only_reply(transcript: &mut Transcript, turn: u64) {
        let cost = crate::web_search::message_cost(&serde_json::json!({
            "content": "",
            "cost": {"estimated_usd": "0.01"},
        }));
        transcript.complete_message_with_cost(turn, String::new(), cost);
    }

    /// The text of every row from the top, after checking that walking back from the last
    /// row with `previous_anchor` visits the same rows.
    fn walked_rows(transcript: &Transcript, cache: &mut TranscriptRowCache) -> Vec<String> {
        walked(transcript, cache).1
    }

    /// The anchor and text of every row from the top; see [`walked_rows`].
    fn walked(
        transcript: &Transcript,
        cache: &mut TranscriptRowCache,
    ) -> (Vec<RowAnchor>, Vec<String>) {
        const WIDTH: usize = 80;
        let mut forward = Vec::new();
        let mut texts = Vec::new();
        let mut anchor = first_shown(transcript).map(|entry| RowAnchor {
            entry_id: entry.id,
            position: RowPosition::Header,
        });
        while let Some(current) = anchor {
            let cached = cache.row_at(transcript, current, WIDTH).unwrap();
            forward.push(current);
            texts.push(cached.row.plain_text());
            anchor = cached.next;
        }
        let mut backward = vec![*forward.last().unwrap()];
        while let Some(previous) =
            cache.previous_anchor(transcript, *backward.last().unwrap(), WIDTH)
        {
            backward.push(previous);
        }
        backward.reverse();
        assert_eq!(backward, forward, "{texts:#?}");
        // Following the tail ends on the same last row.
        let last = last_shown(transcript).unwrap();
        assert_eq!(
            cache.end_anchor(transcript, last, WIDTH),
            *forward.last().unwrap()
        );
        (forward, texts)
    }

    #[test]
    fn tool_only_replies_draw_no_rows() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("go".into());
        tool_only_reply(&mut transcript, 1);
        finished_read(&mut transcript, "a.rs");
        tool_only_reply(&mut transcript, 2);
        tool_only_reply(&mut transcript, 3);
        finished_read(&mut transcript, "b.rs");
        tool_only_reply(&mut transcript, 4);
        let mut cache = TranscriptRowCache::medium();

        // The reads fold into one group as if nothing lay between them, and nothing
        // follows it.
        let group = "• Explored 2 files · a.rs, b.rs";
        assert_eq!(
            walked_rows(&transcript, &mut cache),
            ["", "go", "", "", group]
        );
        assert_eq!(
            transcript
                .entries()
                .iter()
                .filter(|entry| entry.cost().is_some())
                .count(),
            4
        );

        // A prompt after a hidden reply is padded by the card before it.
        transcript.append_prompt("next".into());
        transcript.complete_message(5, "done".into());
        assert_eq!(
            walked_rows(&transcript, &mut cache),
            [
                "", "go", "", "", group, "", "", "", "next", "", "✦ Wisp", "done"
            ]
        );

        // Open, the group lists its reads with nothing between them.
        let first_read = transcript.entries()[2].id;
        cache.fold_mut().expand_group(first_read);
        let rows = walked_rows(&transcript, &mut cache);
        assert_eq!(
            rows[4..8],
            ["• Explored 2 files", "• Read a.rs", "• Read b.rs", ""]
        );
    }

    #[test]
    fn expanded_explore_group_distinguishes_text_from_filenames() {
        let mut transcript = Transcript::default();
        let mut ids = Vec::new();
        for (tool, pattern) in [("find", "*.rs"), ("grep", "TODO")] {
            ids.push(
                transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
                    call_id: tool.into(),
                    name: tool.into(),
                    arguments: serde_json::json!({"pattern":pattern,"path":"src"}),
                    detail_source: crate::tool_detail::ToolDetailSource::None,
                }),
            );
            let mut result = tool_result(tool, "ok");
            result.name = tool.into();
            transcript.observe_tool_result(result);
        }
        let mut cache = TranscriptRowCache::medium();
        cache.fold_mut().expand_group(ids[0]);
        let rows = walked_rows(&transcript, &mut cache);
        for expected in [
            "• Explored 2 searches",
            "• Searched for files matching “*.rs” in src",
            "• Searched text for “TODO” in src",
        ] {
            assert!(rows.iter().any(|row| row == expected), "{rows:?}");
        }
    }

    /// A group's line counts what its calls touched, each file and folder once.
    #[test]
    fn group_counts_what_was_touched() {
        let call = |transcript: &mut Transcript, id: &str, name: &str, arguments| {
            transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: id.into(),
                name: name.into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments,
            });
            let mut result = tool_result(id, "ok");
            result.name = name.into();
            transcript.observe_tool_result(result);
        };
        let line = |transcript: &Transcript| {
            let mut cache = TranscriptRowCache::medium();
            walked_rows(transcript, &mut cache).last().unwrap().clone()
        };

        let mut transcript = Transcript::default();
        transcript.append_prompt("look".into());
        call(
            &mut transcript,
            "1",
            "read",
            serde_json::json!({"path": "a.rs"}),
        );
        call(
            &mut transcript,
            "2",
            "read",
            serde_json::json!({"path": "a.rs"}),
        );
        call(
            &mut transcript,
            "3",
            "grep",
            serde_json::json!({"pattern": "x", "path": "src"}),
        );
        call(
            &mut transcript,
            "4",
            "ls",
            serde_json::json!({"path": "src"}),
        );
        call(
            &mut transcript,
            "5",
            "read",
            serde_json::json!({"path": "b.rs"}),
        );
        assert!(
            line(&transcript).starts_with("• Explored 2 files, 1 search, 1 folder · a.rs, a.rs"),
            "{}",
            line(&transcript)
        );

        let mut transcript = Transcript::default();
        transcript.append_prompt("build".into());
        call(
            &mut transcript,
            "1",
            "bash",
            serde_json::json!({"command": "cargo fmt"}),
        );
        call(
            &mut transcript,
            "2",
            "bash",
            serde_json::json!({"command": "cargo test"}),
        );
        assert_eq!(
            line(&transcript),
            "• Ran 2 commands · cargo fmt, cargo test"
        );

        let mut transcript = Transcript::default();
        transcript.append_prompt("fetch".into());
        call(
            &mut transcript,
            "1",
            "web_fetch",
            serde_json::json!({"url": "https://a.test"}),
        );
        call(
            &mut transcript,
            "2",
            "web_fetch",
            serde_json::json!({"url": "https://b.test"}),
        );
        assert!(
            line(&transcript).starts_with("• web_fetch 2 times"),
            "{}",
            line(&transcript)
        );
    }

    #[test]
    fn progress_keeps_text_anchored() {
        for verbosity in [Verbosity::Low, Verbosity::Medium, Verbosity::High] {
            let mut transcript = Transcript::default();
            transcript.append_prompt("go".into());
            let mut cache = TranscriptRowCache::default();
            cache.fold_mut().set_verbosity(verbosity);
            transcript.append_message_delta(1, "Checking.");
            let (streaming, rows) = walked(&transcript, &mut cache);
            assert_eq!(rows, ["", "go", "", "✦ Wisp", "Checking."]);
            transcript.complete_message(1, "Checking.".into());
            finished_read(&mut transcript, "src.rs");
            let (progress, rows) = walked(&transcript, &mut cache);
            assert_eq!(&progress[..streaming.len()], streaming);
            assert_eq!(&rows[..6], ["", "go", "", "", "Checking.", "• Read src.rs"]);

            transcript.complete_message(2, "Done.".into());
            transcript.append_prompt("why?".into());
            transcript.complete_message(3, "Because.".into());
            let rows = walked_rows(&transcript, &mut cache);
            let answers = rows
                .windows(2)
                .filter(|pair| pair[0] == "✦ Wisp")
                .map(|pair| pair[1].as_str())
                .collect::<Vec<_>>();
            assert_eq!(answers, ["Done.", "Because."]);
        }
    }

    #[test]
    fn searches_survive_thought_folding() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("go".into());
        let reply = transcript.append_thinking_delta(1, "plan\nverify");
        transcript.observe_search(1, crate::web_search::search(&docs_search()));
        transcript.complete_message(1, "Found it.".into());
        let mut cache = TranscriptRowCache::default();
        cache.fold_mut().set_verbosity(Verbosity::High);
        let (anchors, rows) = walked(&transcript, &mut cache);
        let search = rows
            .iter()
            .position(|row| row.contains("Searched"))
            .unwrap();
        assert_eq!(&rows[search - 2..search], ["plan", "verify"]);
        assert_eq!(&rows[search + 1..], ["✦ Wisp", "Found it."]);

        cache.fold_mut().set_verbosity(Verbosity::Low);
        let top = normalized(&transcript, &mut cache, reply, anchors[search].position, 80);
        let (low, rows) = walked(&transcript, &mut cache);
        let search = rows
            .iter()
            .position(|row| row.contains("Searched"))
            .unwrap();
        assert_eq!(top, Some(low[search]));
        assert_eq!(&rows[search + 1..], ["✦ Wisp", "Found it."]);
        assert!(!rows.iter().any(|row| row.contains("plan")));
    }

    #[test]
    fn streaming_fence_keeps_code() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("example".into());
        transcript.append_message_delta(1, "## Example\n\n~~");
        let mut cache = TranscriptRowCache::default();
        let before = rows_of(&transcript, &mut cache);
        assert!(row_text(&before).contains(&"Example".to_owned()));
        transcript.append_message_delta(1, "~\nabc\n~~~\n\nAfter");
        let after = rows_of(&transcript, &mut cache);
        let fresh = rows_of(&transcript, &mut TranscriptRowCache::default());
        assert_eq!(row_text(&after), row_text(&fresh));
        assert!(row_text(&after).contains(&"abc".to_owned()));
        assert_eq!(after, fresh);
    }

    #[test]
    fn heading_keeps_its_example() {
        let mut transcript = Transcript::default();
        transcript.complete_message(
            1,
            "Intro\n\n## Example\n\n```rust\nrun();\n```\n\nAfter".into(),
        );
        let rows = walked_rows(&transcript, &mut TranscriptRowCache::default());
        assert_eq!(
            rows,
            ["✦ Wisp", "Intro", "", "Example", "run();", "", "After"]
        );
    }

    #[test]
    fn thought_leads_textless_reply() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("go".into());
        transcript.complete_message(1, "I'll look.".into());
        finished_read(&mut transcript, "a.rs");
        let thought = transcript.append_thinking_delta(2, "**Plan**\nstep");
        transcript.complete_message(2, String::new());
        finished_read(&mut transcript, "b.rs");
        transcript.append_thinking_delta(3, "wrap up");
        transcript.complete_message(3, "Done.".into());
        let mut cache = TranscriptRowCache::medium();

        // The label shows only above text; the thought stacks with the cards around it.
        let rows = walked_rows(&transcript, &mut cache);
        let unlabelled = rows.iter().position(|row| row.contains("Plan")).unwrap();
        assert_eq!(rows[unlabelled - 1], "• Read a.rs");
        assert_eq!(rows[unlabelled + 1], "• Read b.rs");
        assert_eq!(rows.iter().filter(|row| *row == "✦ Wisp").count(), 1);
        let labelled = rows.iter().position(|row| row.contains("wrap up")).unwrap();
        assert_eq!(rows[labelled - 1], "• Read b.rs");
        assert_eq!(&rows[labelled + 1..labelled + 3], ["✦ Wisp", "Done."]);

        // Expanded, its text follows it and a gap sets it apart from the next card.
        cache.fold_mut().expand(thought);
        let rows = walked_rows(&transcript, &mut cache);
        let unlabelled = rows.iter().position(|row| row.contains("Plan")).unwrap();
        assert_eq!(
            &rows[unlabelled + 1..unlabelled + 5],
            ["**Plan**", "step", "", "• Read b.rs"]
        );
    }

    #[test]
    fn working_note_gives_way_in_place() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("go".into());
        finished_read(&mut transcript, "a.rs");
        transcript.append_thinking_delta(1, "plan");
        let mut cache = TranscriptRowCache::medium();

        // No label while nothing is written: the working note sits where the card will.
        let streaming = walked_rows(&transcript, &mut cache);
        assert_eq!(
            streaming[streaming.len() - 3..],
            ["• Read a.rs", "◆ Thought   plan", "working…"]
        );

        transcript.complete_message(1, String::new());
        finished_read(&mut transcript, "b.rs");
        let finished = walked_rows(&transcript, &mut cache);
        assert_eq!(finished.len(), streaming.len());
        assert_eq!(finished.last().unwrap(), "• Read b.rs");
        assert!(
            finished[finished.len() - 2].ends_with("plan"),
            "{finished:#?}"
        );

        // A reply that has produced nothing yet is only its note; text brings the label.
        transcript.append_message_delta(2, "");
        assert_eq!(
            walked_rows(&transcript, &mut cache).last().unwrap(),
            "working…"
        );
        transcript.append_message_delta(2, "Found it.");
        let rows = walked_rows(&transcript, &mut cache);
        assert_eq!(rows[rows.len() - 3..], ["", "✦ Wisp", "Found it."]);
    }

    /// A top row that stops existing when the reply after it finishes without text moves
    /// to a row that is still drawn, so the view never goes blank.
    #[test]
    fn stale_tops_resume_on_shown_rows() {
        const WIDTH: usize = 80;
        let normalize = |transcript: &Transcript, cache: &mut TranscriptRowCache, anchor| {
            let top = normalize_anchor(
                transcript,
                cache,
                anchor,
                WIDTH,
                AnchorNormalization::Content,
            )
            .unwrap();
            assert!(cache.row_at(transcript, top, WIDTH).is_some(), "{top:?}");
            assert!(walked(transcript, cache).0.contains(&top), "{top:?}");
            top
        };

        // The gap under a card, when the working reply after it turns out to be tool-only.
        let mut transcript = Transcript::default();
        transcript.append_prompt("go".into());
        let card = finished_read(&mut transcript, "a.rs");
        transcript.append_message_delta(1, "");
        let mut cache = TranscriptRowCache::medium();
        cache.fold_mut().expand(card);
        let gap = RowAnchor {
            entry_id: card,
            position: RowPosition::Spacer,
        };
        assert!(walked(&transcript, &mut cache).0.contains(&gap));
        tool_only_reply(&mut transcript, 1);
        assert_eq!(normalize(&transcript, &mut cache, gap).entry_id, card);

        // The working note under a thought, when the reply finishes without text.
        let mut transcript = Transcript::default();
        transcript.append_prompt("go".into());
        let reply = transcript.append_thinking_delta(1, "plan");
        let mut cache = TranscriptRowCache::medium();
        let note = *walked(&transcript, &mut cache).0.last().unwrap();
        assert!(matches!(note.position, RowPosition::Content(0)), "{note:?}");
        transcript.complete_message(1, String::new());
        let top = normalize(&transcript, &mut cache, note);
        assert_eq!((top.entry_id, top.position), (reply, RowPosition::Header));
    }

    #[test]
    fn thought_leads_searches_without_text() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("ask".into());
        transcript.append_thinking_delta(1, "look it up");
        transcript.observe_search(1, crate::web_search::search(&docs_search()));
        transcript.complete_message(1, String::new());
        finished_read(&mut transcript, "a.rs");
        let mut cache = TranscriptRowCache::medium();

        let rows = walked_rows(&transcript, &mut cache);
        assert!(!rows.contains(&"✦ Wisp".to_owned()), "{rows:#?}");
        let thought = rows
            .iter()
            .position(|row| row.contains("look it up"))
            .unwrap();
        assert!(rows[thought + 1].contains("Searched"), "{rows:#?}");
        assert_eq!(rows[thought + 2], "• Read a.rs");
    }

    #[test]
    fn follow_tail_backfills_short_current_turn_and_scrolls_contiguously() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("older prompt".into());
        transcript.complete_message(1, numbered_lines("older answer", 20));
        transcript.append_prompt("latest prompt".into());
        transcript.complete_message(2, "latest answer".into());
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 40, 8);

        let rows = viewport.visible_rows(&transcript, &mut cache);
        assert_eq!(rows.len(), 8);
        assert!(rows.iter().any(|row| row.plain_text() == "latest prompt"));
        assert!(rows.iter().any(|row| row.plain_text() == "latest answer"));
        let anchors = rows.iter().map(|row| row.anchor).collect::<Vec<_>>();
        let expected_top = cache
            .previous_anchor(&transcript, anchors[0], 40)
            .expect("backfilled tail has an older row");

        transcript.append_message_delta(3, "unseen output\n");
        let outcome = viewport.reduce(
            TranscriptViewAction::ScrollLines(-1),
            &transcript,
            &mut cache,
        );
        let scrolled = viewport.visible_rows(&transcript, &mut cache);
        let scrolled_anchors = scrolled.iter().map(|row| row.anchor).collect::<Vec<_>>();

        assert_eq!(outcome.consumed_rows, 1);
        assert_eq!(scrolled_anchors[0], expected_top);
        assert_eq!(scrolled_anchors[1..], anchors[..anchors.len() - 1]);
    }

    #[test]
    fn scrolling_back_to_the_tail_preserves_the_rendered_rows() {
        let transcript = transcript_with(30);
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 20, 6);
        let tail = viewport.visible_rows(&transcript, &mut cache);

        viewport.reduce(
            TranscriptViewAction::ScrollLines(-1),
            &transcript,
            &mut cache,
        );
        assert!(!viewport.follows_tail());
        viewport.reduce(
            TranscriptViewAction::ScrollLines(1),
            &transcript,
            &mut cache,
        );

        assert!(viewport.follows_tail());
        assert_eq!(viewport.visible_rows(&transcript, &mut cache), tail);
    }

    #[test]
    fn multi_row_scroll_stops_at_the_live_top_without_snapping_backward() {
        let transcript = transcript_with(30);
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 20, 6);
        let tail = viewport.visible_rows(&transcript, &mut cache);

        let up = viewport.reduce(
            TranscriptViewAction::ScrollLines(-2),
            &transcript,
            &mut cache,
        );
        assert_eq!(up.consumed_rows, 2);
        let down = viewport.reduce(
            TranscriptViewAction::ScrollLines(5),
            &transcript,
            &mut cache,
        );

        assert_eq!(down.consumed_rows, 2);
        assert!(viewport.follows_tail());
        assert_eq!(viewport.visible_rows(&transcript, &mut cache), tail);
    }

    #[test]
    fn styled_tool_actions_preserve_source_ranges_across_unicode_and_tab_wrapping() {
        let mut transcript = Transcript::default();
        let id = transcript.append_prompt("fixture".into());
        let entry = transcript.entry(id).unwrap();
        let source = "●  Read  界\tpath";
        for width in [8, 11] {
            let mut cache = TranscriptRowCache::default();
            let mut offset = 0;
            let mut covered = 0;
            let mut styles = Vec::new();
            loop {
                let projected = cache.build_card_text_row(
                    entry,
                    RowAnchor {
                        entry_id: id,
                        position: RowPosition::Card(CardPosition {
                            section: CardSection::Action,
                            absolute_byte_offset: offset,
                        }),
                    },
                    CardSection::Action,
                    source,
                    0,
                    offset,
                    width,
                    TranscriptRowKind::CardAction,
                    TranscriptRowTone::Success,
                    CardRowStyle {
                        marker_end: "●  ".len(),
                        label_end: "●  Read".len(),
                        argument_start: "●  Read  ".len(),
                        argument_style: crate::markdown::InlineStyle::ToolPath,
                        ..CardRowStyle::PLAIN
                    },
                    None,
                );
                for span in &projected.row.spans {
                    styles.push(span.style.inline);
                    assert_eq!(span.affinity.source_offset, covered);
                    assert!(span.affinity.source_end > span.affinity.source_offset);
                    covered = span.affinity.source_end;
                    if span.style.inline == crate::markdown::InlineStyle::ToolName {
                        assert_eq!(
                            &source[span.affinity.source_offset..span.affinity.source_end],
                            span.text
                        );
                    }
                }
                let Some(RowAnchor {
                    position: RowPosition::Card(next),
                    ..
                }) = projected.next
                else {
                    break;
                };
                offset = next.absolute_byte_offset;
            }
            assert_eq!(covered, source.len());
            assert!(styles.contains(&crate::markdown::InlineStyle::ToolStatus));
            assert!(styles.contains(&crate::markdown::InlineStyle::ToolName));
            assert!(styles.contains(&crate::markdown::InlineStyle::Normal));
            assert!(styles.contains(&crate::markdown::InlineStyle::ToolPath));
        }
    }

    fn numbered_lines(prefix: &str, count: usize) -> String {
        let mut content = String::new();
        for line in 0..count {
            writeln!(content, "{prefix}-{line}").unwrap();
        }
        content
    }

    fn numbered_blocks(prefix: &str, count: usize) -> String {
        let mut content = String::new();
        for block in 0..count {
            writeln!(content, "{prefix}-{block}\n").unwrap();
        }
        content
    }

    fn transcript_with(lines: usize) -> Transcript {
        let mut transcript = Transcript::default();
        transcript.append_exchange("prompt".into());
        transcript.start_message(1);
        transcript.complete_message(1, numbered_lines("line", lines));
        transcript
    }

    #[test]
    fn user_rows_project_local_presentation_without_laying_out_raw_content() {
        let mut transcript = Transcript::default();
        let raw = "raw line\n".repeat(10_000);
        transcript.append_prompt_with_display(
            raw.clone(),
            Some("[pasted text: 90,000 characters, 10,001 lines]".into()),
        );
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 80, 8);

        let rows = viewport.visible_rows(&transcript, &mut cache);
        let rendered = rows
            .iter()
            .map(TranscriptRow::plain_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("[pasted text:"));
        assert!(!rendered.contains("raw line"));
        assert_eq!(transcript.latest_user_text(), Some(raw.as_str()));
        assert!(cache.work().bytes_scanned < 1_000);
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

    #[test]
    fn tool_card_rows_update_in_place_with_semantic_tones() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("read".into());
        let card_id = transcript.observe_approval_requested(crate::tool_cards::ToolCallInput {
            call_id: "call-1".into(),
            name: "read".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({"path": "README.md"}),
        });
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 80, 8);
        let pending = viewport.visible_rows(&transcript, &mut cache);
        let pending_action = pending
            .iter()
            .find(|row| row.anchor.entry_id == card_id && row.kind == TranscriptRowKind::CardAction)
            .unwrap();
        assert!(
            pending_action
                .plain_text()
                .contains("Read README.md   awaiting approval")
        );
        assert_eq!(
            pending_action.tone,
            TranscriptRowTone::Action(ActionFamily::Exploration, ActionMark::Approval)
        );

        transcript.observe_approval_resolved("call-1", true, None);
        transcript.observe_tool_result(tool_result("call-1", "first\nsecond"));
        viewport.reduce(TranscriptViewAction::OutputChanged, &transcript, &mut cache);
        cache.fold_mut().expand(card_id);
        cache.reset_work();
        let completed = viewport.visible_rows(&transcript, &mut cache);
        let action = completed
            .iter()
            .find(|row| row.anchor.entry_id == card_id && row.kind == TranscriptRowKind::CardAction)
            .unwrap();
        assert!(action.plain_text().contains("Read README.md"));
        assert_eq!(
            action.tone,
            TranscriptRowTone::Action(ActionFamily::Exploration, ActionMark::Done)
        );
        assert!(completed.iter().any(|row| {
            row.kind == TranscriptRowKind::CardDetail && row.plain_text() == "first"
        }));
    }

    #[test]
    fn cards_are_collapsed_until_expanded_and_explore_runs_group() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("explore".into());
        let first = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "read-1".into(),
            name: "read".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({"path": "a.rs"}),
        });
        transcript.observe_tool_result(tool_result("read-1", "alpha"));
        transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "read-2".into(),
            name: "read".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({"path": "b.rs"}),
        });
        let mut second = tool_result("read-2", "beta");
        second.call_id = "read-2".into();
        transcript.observe_tool_result(second);

        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::medium();
        viewport.set_geometry(&transcript, &mut cache, 80, 12);
        let collapsed = viewport.visible_rows(&transcript, &mut cache);
        assert!(collapsed.iter().any(|row| {
            row.kind == TranscriptRowKind::CardGroup
                && row.plain_text().contains("Explored 2 files")
                && row.spans.iter().any(|span| {
                    span.text == "Explored"
                        && span.style.inline == crate::markdown::InlineStyle::ToolName
                })
                // The arrow shares the column of every other built-in label's rows.
                && row.fold_hint == FoldHint::Expand
        }));
        assert!(
            !collapsed
                .iter()
                .any(|row| row.kind == TranscriptRowKind::CardDetail)
        );

        // Resizing a collapsed group clips the same semantic source, including its
        // marker and chip. A cached narrow row must remain valid on the next paint.
        for width in [1, 8, 16, 30, 80] {
            viewport.set_geometry(&transcript, &mut cache, width, 12);
            let rows = viewport.visible_rows(&transcript, &mut cache);
            let group = rows
                .iter()
                .find(|row| row.kind == TranscriptRowKind::CardGroup)
                .unwrap();
            assert!(group.plain_text().width() <= width);
            assert_eq!(rows, viewport.visible_rows(&transcript, &mut cache));
        }

        cache.fold_mut().expand_group(first);
        for width in [8, 30, 80] {
            viewport.set_geometry(&transcript, &mut cache, width, 20);
            let rows = viewport.visible_rows(&transcript, &mut cache);
            assert_eq!(
                rows.iter()
                    .filter(|row| row.kind == TranscriptRowKind::CardGroup)
                    .count(),
                1
            );
            assert_eq!(
                rows.iter()
                    .filter(|row| row.kind == TranscriptRowKind::CardAction)
                    .count(),
                2
            );
            assert_eq!(rows, viewport.visible_rows(&transcript, &mut cache));
        }
        let grouped = viewport.visible_rows(&transcript, &mut cache);
        assert!(grouped.iter().any(|row| {
            row.kind == TranscriptRowKind::CardAction && row.plain_text().contains("a.rs")
        }));
        assert!(
            !grouped
                .iter()
                .any(|row| row.kind == TranscriptRowKind::CardDetail)
        );

        cache.fold_mut().expand(first);
        let expanded = viewport.visible_rows(&transcript, &mut cache);
        assert!(expanded.iter().any(|row| {
            row.kind == TranscriptRowKind::CardDetail && row.plain_text() == "alpha"
        }));
    }

    #[test]
    fn explore_group_forms_when_a_consecutive_read_arrives_after_the_first_was_cached() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("explore".into());
        transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "read-1".into(),
            name: "read".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({"path": "a.rs"}),
        });
        transcript.observe_tool_result(tool_result("read-1", "alpha"));

        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::medium();
        viewport.set_geometry(&transcript, &mut cache, 80, 12);
        let first_pass = viewport.visible_rows(&transcript, &mut cache);
        assert!(first_pass.iter().any(|row| {
            row.kind == TranscriptRowKind::CardAction && row.plain_text().contains("a.rs")
        }));
        assert!(
            !first_pass
                .iter()
                .any(|row| row.kind == TranscriptRowKind::CardGroup)
        );

        transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "read-2".into(),
            name: "read".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({"path": "b.rs"}),
        });
        let mut second = tool_result("read-2", "beta");
        second.call_id = "read-2".into();
        transcript.observe_tool_result(second);
        viewport.reduce(TranscriptViewAction::OutputChanged, &transcript, &mut cache);

        let grouped = viewport.visible_rows(&transcript, &mut cache);
        assert!(grouped.iter().any(|row| {
            row.kind == TranscriptRowKind::CardGroup
                && row.plain_text().contains("Explored 2 files")
        }));
        assert!(!grouped.iter().any(|row| {
            row.kind == TranscriptRowKind::CardAction && row.plain_text().contains("a.rs")
        }));
    }

    #[test]
    fn collapsed_explore_group_uses_the_worst_member_tone() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("explore".into());
        transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "read-ok".into(),
            name: "read".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({"path": "ok.rs"}),
        });
        let mut failed = tool_result("read-ok", "missing");
        failed.is_error = true;
        transcript.observe_tool_result(failed);
        transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "read-later".into(),
            name: "read".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({"path": "later.rs"}),
        });
        let mut ok = tool_result("read-later", "beta");
        ok.call_id = "read-later".into();
        transcript.observe_tool_result(ok);

        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::medium();
        viewport.set_geometry(&transcript, &mut cache, 80, 12);
        let grouped = viewport.visible_rows(&transcript, &mut cache);
        let row = grouped
            .iter()
            .find(|row| {
                row.kind == TranscriptRowKind::CardGroup
                    && row.plain_text().contains("Explore 2 files")
            })
            .expect("collapsed explore group");
        assert_eq!(
            row.tone,
            TranscriptRowTone::Action(ActionFamily::Summary, ActionMark::Failed)
        );
    }

    #[test]
    fn conflicting_call_metadata_explains_failure_without_output() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("run".into());
        for command in ["true", "false"] {
            transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: "conflict".into(),
                name: "bash".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: serde_json::json!({"command": command}),
            });
        }
        let rows = walked_rows(&transcript, &mut TranscriptRowCache::default());
        assert!(
            rows.iter()
                .any(|row| row.contains("Conflicting lifecycle metadata")),
            "{rows:?}"
        );
        assert!(
            rows.iter()
                .any(|row| row.contains("conflicting tool lifecycle metadata")),
            "{rows:?}"
        );
    }

    #[test]
    fn mixed_group_counts_refresh_without_erasing_a_failed_attempt() {
        for name in ["read", "mcp__test__lookup"] {
            let mut transcript = Transcript::default();
            transcript.append_prompt("inspect".into());
            let mut first = None;
            for id in ["failed", "pending", "ok"] {
                let entry = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
                    call_id: id.into(),
                    name: name.into(),
                    detail_source: crate::tool_detail::ToolDetailSource::None,
                    arguments: serde_json::json!({"path": "same.rs"}),
                });
                first.get_or_insert(entry);
                if id != "pending" {
                    let mut result = tool_result(
                        id,
                        if id == "failed" {
                            "File does not exist: same.rs"
                        } else {
                            "ok"
                        },
                    );
                    result.name = name.into();
                    result.is_error = id == "failed";
                    result.failure_code = (id == "failed").then(|| "not_found".into());
                    transcript.observe_tool_result(result);
                }
            }
            let mut viewport = TranscriptViewport::default();
            let mut cache = TranscriptRowCache::medium();
            viewport.set_geometry(&transcript, &mut cache, 100, 20);
            let rows = viewport.visible_rows(&transcript, &mut cache);
            let group = rows
                .iter()
                .find(|row| row.kind == TranscriptRowKind::CardGroup)
                .unwrap()
                .plain_text();
            assert!(
                group.contains("1 succeeded · 1 failed · 1 pending"),
                "{name}: {group}"
            );
            let mut completed = tool_result("pending", "ok");
            completed.name = name.into();
            transcript.observe_tool_result(completed);
            let rows = viewport.visible_rows(&transcript, &mut cache);
            let group = rows
                .iter()
                .find(|row| row.kind == TranscriptRowKind::CardGroup)
                .unwrap()
                .plain_text();
            assert!(group.contains("2 succeeded · 1 failed"), "{name}: {group}");
            assert!(!group.contains("pending"));
            transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: "retry".into(),
                name: name.into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: serde_json::json!({"path": "same.rs"}),
            });
            let mut retry = tool_result("retry", "ok");
            retry.name = name.into();
            transcript.observe_tool_result(retry);
            let rows = viewport.visible_rows(&transcript, &mut cache);
            let group = rows
                .iter()
                .find(|row| row.kind == TranscriptRowKind::CardGroup)
                .unwrap()
                .plain_text();
            assert!(group.contains("3 succeeded · 1 failed"), "{name}: {group}");
            viewport.set_geometry(&transcript, &mut cache, 30, 20);
            let rows = viewport.visible_rows(&transcript, &mut cache);
            let group = rows
                .iter()
                .find(|row| row.kind == TranscriptRowKind::CardGroup)
                .unwrap()
                .plain_text();
            assert!(group.contains("1/4 failed"), "{name}: {group}");
            cache.fold_mut().expand_group(first.unwrap());
            let rows = walked_rows(&transcript, &mut cache);
            assert!(
                rows.iter()
                    .any(|row| row.contains("path or resource not found")),
                "{rows:?}"
            );
            assert!(
                rows.iter()
                    .any(|row| row.contains("File does not exist: same.rs")),
                "{rows:?}"
            );
        }
    }

    #[test]
    fn different_tools_and_attention_rows_remain_separate() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("check the project".into());
        let mut ids = Vec::new();
        for (call_id, name) in [("read", "read"), ("shell", "bash"), ("edit", "edit")] {
            ids.push(
                transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
                    call_id: call_id.into(),
                    name: name.into(),
                    detail_source: crate::tool_detail::ToolDetailSource::None,
                    arguments: serde_json::json!({"path": "a.rs", "command": "cargo test"}),
                }),
            );
            if call_id != "edit" {
                let mut result = tool_result(call_id, "done");
                result.name = name.into();
                transcript.observe_tool_result(result);
            }
        }
        ids.push(
            transcript.observe_approval_requested(crate::tool_cards::ToolCallInput {
                call_id: "approval".into(),
                name: "bash".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: serde_json::json!({"command": "git push"}),
            }),
        );
        let mut cache = TranscriptRowCache::default();
        let mut viewport = TranscriptViewport::default();
        viewport.set_geometry(&transcript, &mut cache, 80, 20);
        let rows = viewport.visible_rows(&transcript, &mut cache);
        assert!(
            !rows
                .iter()
                .any(|row| row.kind == TranscriptRowKind::CardGroup)
        );
        assert!(rows.iter().any(|row| {
            row.anchor.entry_id == ids[2] && row.kind == TranscriptRowKind::CardAction
        }));
        assert!(card_run(&transcript, ids[2]).is_none());
        assert!(card_run(&transcript, ids[3]).is_none());
        assert!(rows.iter().any(|row| {
            row.anchor.entry_id == ids[3]
                && row.kind == TranscriptRowKind::CardAction
                && row.plain_text().contains("awaiting approval")
        }));

        let mut failed = tool_result("edit", "failed");
        failed.name = "edit".into();
        failed.is_error = true;
        transcript.observe_tool_result(failed);
        viewport.reduce(TranscriptViewAction::OutputChanged, &transcript, &mut cache);
        let rows = viewport.visible_rows(&transcript, &mut cache);
        assert!(rows.iter().any(|row| {
            row.anchor.entry_id == ids[2]
                && row.kind == TranscriptRowKind::CardAction
                && row.tone == TranscriptRowTone::Action(ActionFamily::Change, ActionMark::Failed)
        }));
    }

    #[test]
    fn expanded_activity_survives_out_of_order_completion_and_can_collapse() {
        let mut transcript = Transcript::default();
        let mut ids = Vec::new();
        for index in 0..3 {
            let call_id = format!("shell-{index}");
            ids.push(
                transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
                    call_id: call_id.clone(),
                    name: "bash".into(),
                    detail_source: crate::tool_detail::ToolDetailSource::None,
                    arguments: serde_json::json!({"command": format!("echo {index}")}),
                }),
            );
            if index > 0 {
                let mut result = tool_result(&call_id, "done");
                result.name = "bash".into();
                transcript.observe_tool_result(result);
            }
        }
        let mut cache = TranscriptRowCache::medium();
        let mut viewport = TranscriptViewport::default();
        viewport.set_geometry(&transcript, &mut cache, 80, 20);
        let rows = viewport.visible_rows(&transcript, &mut cache);
        let group = rows
            .iter()
            .find(|row| row.plain_text().contains("Ran 2 commands"))
            .expect("closed group");
        // Expanding is offered by the hint; the verb gap has no room for an arrow.
        assert_eq!(group.fold_arrow, None);
        assert_eq!(group.fold_hint, FoldHint::Expand);
        cache.fold_mut().expand_group(ids[1]);
        let rows = viewport.visible_rows(&transcript, &mut cache);
        assert_eq!(
            rows.iter()
                .filter(|row| row.kind == TranscriptRowKind::CardAction)
                .count(),
            3
        );

        let mut result = tool_result("shell-0", "done");
        result.name = "bash".into();
        transcript.observe_tool_result(result);
        viewport.reduce(TranscriptViewAction::OutputChanged, &transcript, &mut cache);
        let rows = viewport.visible_rows(&transcript, &mut cache);
        assert!(
            rows.iter()
                .any(|row| row.plain_text().contains("Ran 3 commands")
                    && row.fold_hint == FoldHint::Collapse)
        );
        assert_eq!(
            rows.iter()
                .filter(|row| row.kind == TranscriptRowKind::CardAction)
                .count(),
            3
        );
        let (start, members) = card_run(&transcript, ids[2]).unwrap();
        assert_eq!(start, ids[0]);
        cache.fold_mut().collapse_group(&members);
        assert!(!cache.fold().is_group_expanded(ids[1]));
        assert!(
            viewport
                .visible_rows(&transcript, &mut cache)
                .iter()
                .any(|row| { row.plain_text().contains("Ran 3 commands") })
        );
    }

    #[test]
    fn another_tool_splits_two_bash_groups() {
        let mut transcript = Transcript::default();
        let mut ids = Vec::new();
        for (index, name) in [
            "bash", "bash", "bash", "bash", "bash", "edit", "bash", "bash",
        ]
        .into_iter()
        .enumerate()
        {
            let call_id = format!("call-{index}");
            ids.push(
                transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
                    call_id: call_id.clone(),
                    name: name.into(),
                    detail_source: crate::tool_detail::ToolDetailSource::None,
                    arguments: serde_json::json!({"command": "git status", "path": "notes.md"}),
                }),
            );
            let mut result = tool_result(&call_id, "done");
            result.name = name.into();
            transcript.observe_tool_result(result);
        }
        for id in &ids[..5] {
            assert_eq!(
                card_run(&transcript, *id),
                Some((ids[0], ids[..5].to_vec()))
            );
        }
        assert!(card_run(&transcript, ids[5]).is_none());
        for id in &ids[6..] {
            assert_eq!(
                card_run(&transcript, *id),
                Some((ids[6], ids[6..].to_vec()))
            );
        }
        let mut cache = TranscriptRowCache::medium();
        let mut viewport = TranscriptViewport::default();
        viewport.set_geometry(&transcript, &mut cache, 80, 20);
        let rows = viewport.visible_rows(&transcript, &mut cache);
        assert!(
            rows.iter()
                .any(|row| row.plain_text().contains("Ran 5 commands"))
        );
        assert!(
            rows.iter()
                .any(|row| row.plain_text().contains("Ran 2 commands"))
        );
        assert!(
            rows.iter()
                .any(|row| row.anchor.entry_id == ids[5]
                    && row.kind == TranscriptRowKind::CardAction)
        );
    }

    /// One background process card per `(state, exit code)`, in order after a prompt.
    fn process_cards(
        transcript: &mut Transcript,
        outcomes: &[(&str, Option<i64>)],
    ) -> Vec<TranscriptEntryId> {
        transcript.append_prompt("run".into());
        let mut ids = Vec::new();
        for (index, (state, exit_code)) in outcomes.iter().enumerate() {
            let call_id = format!("poll-{index}");
            let process_id = format!("process-{index}");
            ids.push(
                transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
                    call_id: call_id.clone(),
                    name: "bash".into(),
                    detail_source: crate::tool_detail::ToolDetailSource::None,
                    arguments: serde_json::json!({"operation": "poll", "process_id": process_id}),
                }),
            );
            let mut result = tool_result(&call_id, "");
            result.name = "bash".into();
            result.process_id = Some(process_id);
            result.process_state = Some((*state).into());
            result.exit_code = *exit_code;
            transcript.observe_tool_result(result);
        }
        ids
    }

    fn rows_of(transcript: &Transcript, cache: &mut TranscriptRowCache) -> Vec<TranscriptRow> {
        let mut viewport = TranscriptViewport::default();
        viewport.set_geometry(transcript, cache, 80, 20);
        viewport.visible_rows(transcript, cache)
    }

    const PASSED: (&str, Option<i64>) = ("completed", Some(0));

    #[test]
    fn passed_processes_share_row() {
        let mut transcript = Transcript::default();
        let ids = process_cards(&mut transcript, &[PASSED, PASSED]);
        let rows = rows_of(&transcript, &mut TranscriptRowCache::medium());
        let groups = rows
            .iter()
            .filter(|row| row.kind == TranscriptRowKind::CardGroup)
            .collect::<Vec<_>>();
        assert_eq!(groups.len(), 1, "{rows:?}");
        let group = groups[0];
        assert_eq!(group.plain_text(), "• Background 2 commands · exit 0");
        assert_eq!(group.anchor.entry_id, ids[0]);
        assert_eq!(
            group.tone,
            TranscriptRowTone::Action(ActionFamily::Execution, ActionMark::Done)
        );
        assert_eq!(group.fold_hint, FoldHint::Expand);
        assert!(
            !rows
                .iter()
                .any(|row| row.kind == TranscriptRowKind::CardAction)
        );
        // The label and the note are styled as on a lone process's row.
        let mut lone = Transcript::default();
        process_cards(&mut lone, &[PASSED]);
        let lone_rows = rows_of(&lone, &mut TranscriptRowCache::medium());
        let single = lone_rows
            .iter()
            .find(|row| row.kind == TranscriptRowKind::CardAction)
            .unwrap();
        assert_eq!(single.plain_text(), "• Background command · exit 0");
        let style_of = |row: &TranscriptRow, text: &str| {
            row.spans
                .iter()
                .find(|span| span.text.contains(text))
                .map(|span| span.style)
        };
        for text in ["Background", "exit 0"] {
            assert!(style_of(group, text).is_some(), "{text}");
            assert_eq!(style_of(group, text), style_of(single, text), "{text}");
        }
    }

    #[test]
    fn failed_process_splits_run() {
        let mut transcript = Transcript::default();
        let ids = process_cards(
            &mut transcript,
            &[PASSED, ("completed", Some(1)), PASSED, PASSED],
        );
        assert!(card_run(&transcript, ids[0]).is_none());
        assert!(card_run(&transcript, ids[1]).is_none());
        assert_eq!(
            card_run(&transcript, ids[3]),
            Some((ids[2], ids[2..].to_vec()))
        );
        let rows = rows_of(&transcript, &mut TranscriptRowCache::medium());
        let actions = rows
            .iter()
            .filter(|row| row.kind == TranscriptRowKind::CardAction)
            .map(|row| row.anchor.entry_id)
            .collect::<Vec<_>>();
        assert_eq!(actions, ids[..2].to_vec());
        assert!(rows.iter().any(|row| {
            row.kind == TranscriptRowKind::CardGroup
                && row.plain_text() == "• Background 2 commands · exit 0"
        }));
    }

    #[test]
    fn running_process_stays_apart() {
        let mut transcript = Transcript::default();
        let ids = process_cards(&mut transcript, &[PASSED, PASSED, ("running", None)]);
        assert!(card_run(&transcript, ids[2]).is_none());
        assert_eq!(
            card_run(&transcript, ids[0]),
            Some((ids[0], ids[..2].to_vec()))
        );
        let rows = rows_of(&transcript, &mut TranscriptRowCache::default());
        assert!(rows.iter().any(|row| {
            row.anchor.entry_id == ids[2] && row.kind == TranscriptRowKind::CardAction
        }));
    }

    #[test]
    fn open_process_group_hangs_members() {
        let mut transcript = Transcript::default();
        let ids = process_cards(&mut transcript, &[PASSED, PASSED]);
        let mut cache = TranscriptRowCache::medium();
        cache.fold_mut().expand_group(ids[0]);
        let rows = rows_of(&transcript, &mut cache)
            .into_iter()
            .filter(|row| {
                matches!(
                    row.kind,
                    TranscriptRowKind::CardGroup | TranscriptRowKind::CardAction
                )
            })
            .map(|row| (row.plain_text(), row.group_gutter, row.fold_hint))
            .collect::<Vec<_>>();
        assert_eq!(
            rows,
            [
                (
                    "• Background 2 commands · exit 0".to_owned(),
                    RowGutter::None,
                    FoldHint::Collapse
                ),
                (
                    "• Background command · exit 0".to_owned(),
                    RowGutter::Connector,
                    FoldHint::Expand
                ),
                (
                    "• Background command · exit 0".to_owned(),
                    RowGutter::Indent,
                    FoldHint::Expand
                ),
            ]
        );
    }

    #[test]
    fn completed_bash_activity_grows_without_crossing_assistant_messages() {
        let mut transcript = Transcript::default();
        let mut cache = TranscriptRowCache::medium();
        let mut viewport = TranscriptViewport::default();
        for count in 1..=3 {
            let call_id = format!("shell-{count}");
            transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: call_id.clone(),
                name: "bash".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: serde_json::json!({"command": format!("echo {count}")}),
            });
            let mut result = tool_result(&call_id, "done");
            result.name = "bash".into();
            transcript.observe_tool_result(result);
            viewport.set_geometry(&transcript, &mut cache, 80, 20);
            viewport.reduce(TranscriptViewAction::OutputChanged, &transcript, &mut cache);
            let rows = viewport.visible_rows(&transcript, &mut cache);
            if count >= 2 {
                assert!(
                    rows.iter()
                        .any(|row| { row.plain_text().contains(&format!("Ran {count} commands")) })
                );
            }
        }
        transcript.complete_message(1, "Checks finished.".into());
        let last = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "after-message".into(),
            name: "bash".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({"command": "git status"}),
        });
        let mut result = tool_result("after-message", "clean");
        result.name = "bash".into();
        transcript.observe_tool_result(result);
        assert!(card_run(&transcript, last).is_none());
    }

    #[test]
    fn medium_collapses_thoughts_beside_text() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("why".into());
        transcript.append_thinking_delta(1, "secret plan\nmore");
        transcript.append_message_delta(1, "visible answer");
        transcript.complete_message(1, "visible answer".into());

        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::medium();
        viewport.set_geometry(&transcript, &mut cache, 80, 12);
        let collapsed = viewport.visible_rows(&transcript, &mut cache);
        // Collapsed, the thought shows only its first line as a summary.
        assert!(collapsed.iter().any(|row| {
            row.kind == TranscriptRowKind::Thought
                && row.plain_text().starts_with("◆ Thought for ")
                && row.plain_text().ends_with("   secret plan")
        }));
        assert!(
            !collapsed
                .iter()
                .any(|row| row.plain_text().contains("more"))
        );
        assert!(
            collapsed
                .iter()
                .any(|row| row.plain_text().contains("visible answer"))
        );

        let assistant = transcript.entries().last().unwrap().id;
        cache.fold_mut().expand(assistant);
        let expanded = viewport.visible_rows(&transcript, &mut cache);
        assert!(expanded.iter().any(|row| row.plain_text() == "more"));
        assert_eq!(transcript.latest_assistant_text(), Some("visible answer"));
    }

    #[test]
    fn home_jumps_to_the_compact_user_echo_across_a_long_assistant_tail() {
        let mut transcript = Transcript::default();
        let raw = format!("{}\n🙂END", "界".repeat(2001));
        transcript.append_prompt_with_display(
            raw.clone(),
            Some("[Pasted content #1: 2006 chars, 2 lines, 6011 bytes]".into()),
        );
        transcript.complete_message(1, format!("fake response to: {raw}"));

        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 80, 12);
        let tail = viewport.visible_rows(&transcript, &mut cache);
        assert!(viewport.follows_tail());
        assert!(
            !tail
                .iter()
                .any(|row| row.plain_text().contains("Pasted content #1"))
        );

        viewport.reduce(TranscriptViewAction::Home, &transcript, &mut cache);
        let home = viewport.visible_rows(&transcript, &mut cache);
        let text = home
            .iter()
            .map(TranscriptRow::plain_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Pasted content #1"));
        assert!(!viewport.follows_tail());
    }

    #[test]
    fn generic_head_preview_labels_omitted_output_as_following_the_preview() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("read".into());
        let card_id = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "call-large".into(),
            name: "read".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({"path": "large.txt"}),
        });
        transcript.observe_tool_result(tool_result("call-large", &"x".repeat(4_000)));

        let projection = card_projection(
            transcript.entry(card_id).unwrap(),
            false,
            crate::diff_card::Preview::Full,
        )
        .unwrap();
        let omission = projection.omission.unwrap();
        assert!(omission.contains("omitted after this preview"));
        assert!(!omission.contains("omitted before this preview"));
        assert!(!projection.omission_before_detail);
    }

    #[test]
    fn failed_generic_tool_cards_retain_and_label_the_diagnostic_tail() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("test".into());
        let card_id = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "call-failed".into(),
            name: "bash".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({"command": "pytest"}),
        });
        let output = format!(
            "EARLY PROGRESS MARKER\n{}ASSERTION FAILED AT DIAGNOSTIC TAIL",
            "progress\n".repeat(10_000)
        );
        let mut failed = tool_result("call-failed", &output);
        failed.name = "bash".into();
        failed.is_error = true;
        failed.exit_code = Some(1);
        transcript.observe_tool_result(failed);

        let projection = card_projection(
            transcript.entry(card_id).unwrap(),
            false,
            crate::diff_card::Preview::Full,
        )
        .unwrap();
        assert!(
            projection
                .detail
                .contains("ASSERTION FAILED AT DIAGNOSTIC TAIL")
        );
        assert!(!projection.detail.contains("EARLY PROGRESS MARKER"));
        assert!(projection.omission_before_detail);
        assert!(
            projection
                .omission
                .as_deref()
                .unwrap()
                .contains("earlier lines unavailable"),
            "shell tails count the lines above them"
        );
    }

    #[test]
    fn shell_notes_preserve_the_actual_exit_and_ignore_output_spoofing() {
        for (summary, code, marker, note) in [
            ("No matches", 1, "• ", "no matches · exit 1"),
            ("No matches", 2, "✗ ", "exit 2"),
            ("Environment", 1, "✗ ", "environment · exit 1"),
            ("Transport", 1, "✗ ", "transport · exit 1"),
            ("Verification", 101, "✗ ", "verification · exit 101"),
            ("RPC busy", 1, "✗ ", "rpc busy · exit 1"),
            ("Native callable", 1, "✗ ", "native callable · exit 1"),
            ("Other", 1, "✗ ", "exit 1"),
        ] {
            let mut transcript = Transcript::default();
            let id = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: "shell".into(),
                name: "bash".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: serde_json::json!({"command":"grep x f"}),
            });
            let mut input = tool_result("shell", "No matches");
            input.name = "bash".into();
            input.exit_code = Some(code);
            input.summary = Some(summary.into());
            transcript.observe_tool_result(input);
            let card = transcript.entry(id).unwrap().tool_card().unwrap();
            assert_eq!(card.status, ToolStatus::Error);
            assert_eq!(card.status_note(), Some(note));
            assert!(tool_action_projection(card).0.starts_with(marker));
        }
    }

    #[test]
    fn successful_bash_cards_retain_and_preview_the_summary_tail() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("build".into());
        let card_id = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "call-success".into(),
            name: "bash".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({"command": "cargo build"}),
        });
        let output = format!(
            "EARLY BUILD MARKER\n{}BUILD FINISHED SUCCESSFULLY",
            "compiling\n".repeat(10_000)
        );
        let mut completed = tool_result("call-success", &output);
        completed.name = "bash".into();
        completed.exit_code = Some(0);
        transcript.observe_tool_result(completed);

        let entry = transcript.entry(card_id).unwrap();
        let card = entry.tool_card().unwrap();
        assert!(
            card.retained_output
                .text
                .ends_with("BUILD FINISHED SUCCESSFULLY")
        );
        assert!(!card.retained_output.text.contains("EARLY BUILD MARKER"));
        let projection = card_projection(entry, false, crate::diff_card::Preview::Full).unwrap();
        assert!(projection.detail.contains("BUILD FINISHED SUCCESSFULLY"));
        assert!(!projection.detail.contains("EARLY BUILD MARKER"));
        assert!(projection.omission_before_detail);
        assert!(
            projection
                .omission
                .as_deref()
                .unwrap()
                .contains("earlier lines unavailable"),
            "shell tails count the lines above them"
        );
    }

    #[test]
    fn running_bash_tails_live() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("watch".into());
        let card_id = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "call-live".into(),
            name: "bash".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({"command": "cargo watch"}),
        });
        let mut completed = tool_result(
            "call-live",
            &format!("{}LATEST LINE", "compiling\n".repeat(100)),
        );
        completed.name = "bash".into();
        transcript.observe_tool_result(completed);
        // No event streams foreground output yet, so retained output stands in.
        let mut entry = transcript.entry(card_id).unwrap().clone();
        let TranscriptEntryKind::Tool(card) = &mut entry.kind else {
            panic!("tool card");
        };
        card.status = ToolStatus::Running;
        card.exit_code = None;

        let projection = card_projection(&entry, false, crate::diff_card::Preview::Full).unwrap();
        assert!(projection.framed);
        assert!(projection.omission_before_detail);
        assert!(projection.detail.ends_with("LATEST LINE"));
        assert!(projection.footer.is_none());
        let omission = projection.omission.unwrap();
        assert!(omission.ends_with("earlier lines · live"), "{omission}");
    }

    #[test]
    fn earlier_output_expands_only_retained_bytes_and_keeps_source_offsets() {
        for (line_count, incomplete) in [(40, false), (600, true)] {
            let mut transcript = Transcript::default();
            let id = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: "output".into(),
                name: "bash".into(),
                arguments: serde_json::json!({"command": "cargo test"}),
                detail_source: crate::tool_detail::ToolDetailSource::None,
            });
            let mut result = tool_result("output", &numbered_lines("output", line_count));
            result.name = "bash".into();
            transcript.observe_tool_result(result);
            let entry = transcript.entry(id).unwrap();
            let tail = card_projection(entry, false, crate::diff_card::Preview::Full).unwrap();
            let full = card_projection(entry, true, crate::diff_card::Preview::Full).unwrap();
            let retained = &entry.tool_card().unwrap().retained_output;
            assert!(tail.output_toggle);
            assert_eq!(full.detail, retained.text);
            assert_eq!(full.detail_base, retained.base_offset as usize);
            assert!(full.detail.ends_with(&tail.detail));
            assert_eq!(tail.metadata, full.metadata);
            assert_eq!(
                full.omission.as_ref().unwrap().contains("unavailable"),
                incomplete
            );
            if incomplete {
                assert_eq!(
                    tail.omission.as_deref(),
                    Some("  492 earlier lines · 100 earlier lines unavailable")
                );
            }
            let mut cache = TranscriptRowCache::default();
            cache.fold_mut().expand(id);
            assert_eq!(cache.card_snapshot(entry, 80).unwrap().detail, tail.detail);
            cache.fold_mut().expand_output(id);
            assert_eq!(cache.card_snapshot(entry, 80).unwrap().detail, full.detail);
            cache.fold_mut().collapse_output(id);
            assert_eq!(cache.card_snapshot(entry, 80).unwrap().detail, tail.detail);
        }
        let retained = crate::tool_cards::BoundedText::tail("a\nb\nc\n", 100, 2);
        let (note, expandable) =
            output_omission(&retained, &retained.preview_tail(), false, false, false);
        assert!(!expandable);
        assert_eq!(note.as_deref(), Some("1 earlier line unavailable"));
    }

    #[test]
    fn group_shows_span_not_sum() {
        let mut transcript = Transcript::default();
        // The second call starts while the first still runs: together they take 9s,
        // though their durations add up to 11s.
        for (index, started_at_ms, duration_ms) in [(0, 0, 4_000), (1, 2_000, 7_000)] {
            let call_id = format!("call-{index}");
            transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: call_id.clone(),
                name: "bash".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: serde_json::json!({"command": format!("sleep {index}")}),
            });
            let mut result = tool_result(&call_id, "done");
            result.name = "bash".into();
            result.started_at_ms = Some(1_700_000_000_000 + started_at_ms);
            result.duration_ms = Some(duration_ms);
            transcript.observe_tool_result(result);
        }
        let mut cache = TranscriptRowCache::medium();
        let mut viewport = TranscriptViewport::default();
        viewport.set_geometry(&transcript, &mut cache, 80, 20);
        let group = viewport
            .visible_rows(&transcript, &mut cache)
            .into_iter()
            .find(|row| row.kind == TranscriptRowKind::CardGroup)
            .unwrap();

        assert!(group.plain_text().contains("Ran 2 commands"));
        assert_eq!(group.trailing.as_deref(), Some("9.0s"));
    }

    #[test]
    fn group_span_follows_last_result() {
        let mut transcript = Transcript::default();
        for index in 0..2 {
            transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: format!("read-{index}"),
                name: "read".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: serde_json::json!({"path": format!("file-{index}.md")}),
            });
        }
        let finish = |transcript: &mut Transcript, index: i64| {
            let mut result = tool_result(&format!("read-{index}"), "done");
            result.started_at_ms = Some(1_700_000_000_000 + index * 1_000);
            result.duration_ms = Some(1_500);
            transcript.observe_tool_result(result);
        };
        let header = |transcript: &Transcript, cache: &mut TranscriptRowCache, width| {
            let mut viewport = TranscriptViewport::default();
            viewport.set_geometry(transcript, cache, width, 20);
            viewport
                .visible_rows(transcript, cache)
                .into_iter()
                .find(|row| row.kind == TranscriptRowKind::CardGroup)
                .unwrap()
        };
        let mut cache = TranscriptRowCache::medium();
        finish(&mut transcript, 0);
        // A member still reading leaves the span unknown.
        assert_eq!(header(&transcript, &mut cache, 80).trailing, None);

        // Only the second member changes, yet the cached header picks up the span.
        finish(&mut transcript, 1);
        assert_eq!(
            header(&transcript, &mut cache, 80).trailing.as_deref(),
            Some("2.5s")
        );
        assert_eq!(header(&transcript, &mut cache, 28).trailing, None);
    }

    #[test]
    fn finished_process_shows_elapsed() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("poll".into());
        let card_id = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "poll-1".into(),
            name: "bash".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({"operation": "poll", "process_id": "process-1"}),
        });
        let mut result = tool_result("poll-1", "");
        result.name = "bash".into();
        result.process_id = Some("process-1".into());
        result.process_state = Some("completed".into());
        result.exit_code = Some(2);
        result.process_started_at_ms = Some(1_700_000_000_000);
        result.process_ended_at_ms = Some(1_700_000_252_000);
        transcript.observe_tool_result(result);

        let action_at = |width| {
            let mut cache = TranscriptRowCache::default();
            let mut viewport = TranscriptViewport::default();
            viewport.set_geometry(&transcript, &mut cache, width, 20);
            viewport
                .visible_rows(&transcript, &mut cache)
                .into_iter()
                .find(|row| {
                    row.anchor.entry_id == card_id && row.kind == TranscriptRowKind::CardAction
                })
                .unwrap()
        };
        let action = action_at(80);
        assert!(action.plain_text().contains("exit 2"), "{action:?}");
        assert_eq!(action.trailing.as_deref(), Some("4m 12s"));
        // A narrow row drops the time first.
        assert_eq!(action_at(30).trailing, None);
    }

    #[test]
    fn gone_process_card_row() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("poll".into());
        let card_id = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "poll-1".into(),
            name: "bash".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({"operation": "poll", "process_id": "process-1"}),
        });
        let mut polled = tool_result("poll-1", "");
        polled.name = "bash".into();
        polled.process_id = Some("process-1".into());
        polled.process_state = Some("running".into());
        transcript.observe_tool_result(polled);

        transcript.close_stopped_process_cards(|_| false);

        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 100, 20);
        let rows = viewport.visible_rows(&transcript, &mut cache);
        let action = rows
            .iter()
            .find(|row| row.anchor.entry_id == card_id && row.kind == TranscriptRowKind::CardAction)
            .unwrap();
        assert_eq!(
            action.plain_text(),
            "⊘ Background command · no longer running"
        );
        assert_eq!(
            action.tone,
            TranscriptRowTone::Action(ActionFamily::Execution, ActionMark::Cancelled)
        );
    }

    #[test]
    fn reused_poll_quiets_update() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("poll".into());
        let poll = |id: &str| crate::tool_cards::ToolCallInput {
            call_id: id.into(),
            name: "bash".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({"operation": "poll", "process_id": "job"}),
        };
        let card = transcript.observe_tool_call(poll("first"));
        let mut result = tool_result("first", "");
        result.name = "bash".into();
        result.process_id = Some("job".into());
        result.process_state = Some("running".into());
        transcript.observe_tool_result(result);
        transcript.complete_message(2, "Checking again.".into());
        let mut cache = TranscriptRowCache::default();
        assert!(
            walked_rows(&transcript, &mut cache)
                .iter()
                .any(|row| row == "✦ Wisp")
        );
        assert_eq!(transcript.observe_tool_call(poll("second")), card);
        let rows = walked_rows(&transcript, &mut cache);
        assert!(!rows.iter().any(|row| row == "✦ Wisp"), "{rows:?}");
        assert_eq!(rows.last().unwrap(), "Checking again.");
    }

    #[test]
    fn process_card_coalesces_calls_and_bounds_terminal_safe_tail_rows() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("poll".into());
        let call = |call_id: &str| crate::tool_cards::ToolCallInput {
            call_id: call_id.into(),
            name: "bash".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({
                "operation": "poll",
                "process_id": "process-1"
            }),
        };
        let card_id = transcript.observe_tool_call(call("poll-1"));
        let mut first = tool_result("poll-1", "");
        first.name = "bash".into();
        first.process_id = Some("process-1".into());
        first.process_state = Some("running".into());
        first.stdout = Some(format!("old\n{}", "x\n".repeat(20_000)));
        transcript.observe_tool_result(first);
        assert_eq!(transcript.observe_tool_call(call("poll-2")), card_id);
        let mut second = tool_result("poll-2", "");
        second.name = "bash".into();
        second.process_id = Some("process-1".into());
        second.process_state = Some("completed".into());
        second.stdout = Some("safe\u{1b}[2Jtail".into());
        transcript.observe_tool_result(second);

        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        cache.fold_mut().expand(card_id);
        viewport.set_geometry(&transcript, &mut cache, 100, 20);
        let rows = viewport.visible_rows(&transcript, &mut cache);
        let card_rows = rows
            .iter()
            .filter(|row| row.anchor.entry_id == card_id)
            .collect::<Vec<_>>();
        assert_eq!(
            card_rows
                .iter()
                .filter(|row| row.kind == TranscriptRowKind::CardAction)
                .count(),
            1
        );
        assert!(
            card_rows
                .iter()
                .any(|row| row.plain_text().contains("2 calls · 2 polls"))
        );
        assert_eq!(
            card_rows[0].tone,
            TranscriptRowTone::Action(ActionFamily::Execution, ActionMark::Done)
        );
        let omission = card_rows
            .iter()
            .find(|row| row.kind == TranscriptRowKind::CardOmission)
            .unwrap();
        assert!(omission.plain_text().contains("earlier lines unavailable"));
        let rendered = card_rows
            .iter()
            .map(|row| row.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("safe"));
        assert!(rendered.contains('\u{fffd}'));
        assert!(!rendered.contains('\u{1b}'));
        assert!(!rendered.contains("old"));
    }

    #[test]
    fn narrow_process_tail_projection_scans_each_bounded_preview_once() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("poll".into());
        let card_id = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "poll-1".into(),
            name: "bash".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({"operation": "poll", "process_id": "process-1"}),
        });
        let mut completed = tool_result("poll-1", "");
        completed.name = "bash".into();
        completed.process_id = Some("process-1".into());
        completed.process_state = Some("completed".into());
        completed.stdout = Some("x".repeat(crate::tool_cards::TOOL_OUTPUT_MAX_BYTES));
        completed.stdout_source_bytes = crate::tool_cards::TOOL_OUTPUT_MAX_BYTES as u64;
        transcript.observe_tool_result(completed);
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 1, 5);
        cache.reset_work();

        let rows = viewport.visible_rows(&transcript, &mut cache);

        assert!(rows.iter().any(|row| row.anchor.entry_id == card_id));
        assert!(cache.work().bytes_scanned <= 5_000);
        assert_eq!(cache.cards.len(), 1);
    }

    fn read_card(transcript: &mut Transcript, path: &str, output: &str) -> TranscriptEntryId {
        transcript.append_prompt("read".into());
        let card_id = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "call-1".into(),
            name: "read".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({ "path": path }),
        });
        transcript.observe_tool_result(tool_result("call-1", output));
        card_id
    }

    fn card_rows(
        transcript: &Transcript,
        cache: &mut TranscriptRowCache,
        card_id: TranscriptEntryId,
        width: usize,
    ) -> Vec<TranscriptRow> {
        let mut viewport = TranscriptViewport::default();
        viewport.set_geometry(transcript, cache, width, 20);
        viewport
            .visible_rows(transcript, cache)
            .into_iter()
            .filter(|row| row.anchor.entry_id == card_id)
            .collect()
    }

    #[test]
    fn connector_reserves_gutter_width() {
        let mut transcript = Transcript::default();
        let card_id = read_card(&mut transcript, "a.rs", "abcdefgh\nij");
        let mut cache = TranscriptRowCache::default();
        cache.fold_mut().expand(card_id);
        let details = card_rows(&transcript, &mut cache, card_id, 6)
            .into_iter()
            .filter(|row| row.kind == TranscriptRowKind::CardDetail)
            .map(|row| (row.plain_text(), row.gutter))
            .collect::<Vec<_>>();
        assert_eq!(
            details,
            [
                ("abcd".to_owned(), RowGutter::Connector),
                ("efgh".to_owned(), RowGutter::Indent),
                ("ij".to_owned(), RowGutter::Indent),
            ]
        );
    }

    #[test]
    fn hint_reserves_action_width() {
        let mut transcript = Transcript::default();
        // No `/` or space, so the cut lands exactly at the reserved width.
        let path = "x".repeat(80);
        let card_id = read_card(&mut transcript, &path, "contents");
        let mut cache = TranscriptRowCache::default();
        let width = 50;
        let rows = card_rows(&transcript, &mut cache, card_id, width);
        let [action] = rows.as_slice() else {
            panic!("a collapsed card keeps one row: {rows:?}");
        };
        assert_eq!(action.fold_hint, FoldHint::Expand);
        assert!(action.plain_text().ends_with('…'));
        assert_eq!(
            UnicodeWidthStr::width(action.plain_text().as_str()),
            width - FoldHint::Expand.width()
        );

        // Too narrow for the hint, the action keeps the whole row instead.
        let rows = card_rows(&transcript, &mut cache, card_id, 30);
        assert_eq!(rows[0].fold_hint, FoldHint::None);
        assert_eq!(UnicodeWidthStr::width(rows[0].plain_text().as_str()), 30);
    }

    #[test]
    fn expanded_card_offers_collapse() {
        let mut transcript = Transcript::default();
        let card_id = finished_read(&mut transcript, "a.rs");
        let mut cache = TranscriptRowCache::default();
        cache.fold_mut().expand(card_id);
        let rows = card_rows(&transcript, &mut cache, card_id, 60);
        assert_eq!(rows[0].fold_hint, FoldHint::Collapse);
        assert!(rows[1..].iter().all(|row| row.fold_hint == FoldHint::None));
        assert_eq!(rows[1].gutter, RowGutter::Connector);

        // A card with nothing hidden and an action that fits has nothing to expand.
        let mut transcript = Transcript::default();
        let card_id = read_card(&mut transcript, "a.rs", "");
        let rows = card_rows(&transcript, &mut TranscriptRowCache::default(), card_id, 60);
        assert_eq!(rows[0].fold_hint, FoldHint::None);
    }

    #[test]
    fn card_exact_width_breaks_and_sanitized_affinities_are_precise() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("read".into());
        let card_id = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "call-1".into(),
            name: "read".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({}),
        });
        transcript.observe_tool_result(tool_result("call-1", "1234\nnext"));
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        cache.fold_mut().expand(card_id);
        // Four columns of detail text once the two-column result gutter is reserved.
        viewport.set_geometry(&transcript, &mut cache, 6, 20);
        let details = viewport
            .visible_rows(&transcript, &mut cache)
            .into_iter()
            .filter(|row| {
                row.anchor.entry_id == card_id && row.kind == TranscriptRowKind::CardDetail
            })
            .map(|row| row.plain_text())
            .collect::<Vec<_>>();
        assert_eq!(details, ["1234", "next"]);

        let mut sanitized = Transcript::default();
        sanitized.append_prompt("read".into());
        let card_id = sanitized.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "call-2".into(),
            name: "read".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({}),
        });
        let source = "a\tb\u{1b}";
        sanitized.observe_tool_result(tool_result("call-2", source));
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        cache.fold_mut().expand(card_id);
        viewport.set_geometry(&sanitized, &mut cache, 40, 20);
        let detail = viewport
            .visible_rows(&sanitized, &mut cache)
            .into_iter()
            .find(|row| row.anchor.entry_id == card_id && row.kind == TranscriptRowKind::CardDetail)
            .unwrap();
        assert_eq!(detail.plain_text(), "a   b\u{fffd}");
        let affinity = detail.spans.first().unwrap().affinity;
        assert_eq!(affinity.source_offset, 0);
        assert_eq!(affinity.source_end, source.len());
    }

    #[test]
    fn process_tail_updates_preserve_scrolled_card_anchor_and_mark_unseen() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("poll".into());
        let call = |call_id: &str| crate::tool_cards::ToolCallInput {
            call_id: call_id.into(),
            name: "bash".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({
                "operation": "poll",
                "process_id": "process-1"
            }),
        };
        let card_id = transcript.observe_tool_call(call("poll-1"));
        let mut first = tool_result("poll-1", "");
        first.name = "bash".into();
        first.process_id = Some("process-1".into());
        first.process_state = Some("running".into());
        first.stdout = Some("first\n".repeat(5_000));
        transcript.observe_tool_result(first);
        let first_base = usize::try_from(
            transcript
                .entry(card_id)
                .unwrap()
                .process_card()
                .unwrap()
                .preview()
                .base_offset,
        )
        .unwrap();

        let mut viewport = TranscriptViewport {
            top: Some(RowAnchor {
                entry_id: card_id,
                position: RowPosition::Card(CardPosition {
                    section: CardSection::Detail,
                    absolute_byte_offset: first_base,
                }),
            }),
            follow_tail: false,
            unseen_output: false,
            width: 40,
            height: 5,
            group_height: None,
            reader_generation: 0,
            sized: true,
        };
        let mut cache = TranscriptRowCache::default();
        cache.fold_mut().expand(card_id);
        let before = viewport.visible_rows(&transcript, &mut cache);
        assert!(
            before
                .iter()
                .any(|row| row.kind == TranscriptRowKind::CardDetail)
        );

        let output_row = before
            .iter()
            .find(|row| {
                matches!(
                    row.anchor.position,
                    RowPosition::Card(CardPosition {
                        section: CardSection::Detail,
                        ..
                    })
                )
            })
            .unwrap();
        assert_eq!(output_row.plain_text(), "first");
        assert_eq!(
            output_row.spans.first().unwrap().affinity.source_offset,
            first_base
        );

        transcript.observe_tool_call(call("poll-2"));
        let mut second = tool_result("poll-2", "");
        second.name = "bash".into();
        second.process_id = Some("process-1".into());
        second.process_state = Some("running".into());
        second.stdout = Some("second\n".repeat(20_000));
        transcript.observe_tool_result(second);
        let new_base = usize::try_from(
            transcript
                .entry(card_id)
                .unwrap()
                .process_card()
                .unwrap()
                .preview()
                .base_offset,
        )
        .unwrap();
        assert!(new_base > first_base);

        viewport.reduce(TranscriptViewAction::OutputChanged, &transcript, &mut cache);

        assert!(viewport.has_unseen_output());
        assert!(!viewport.follows_tail());
        assert!(matches!(
            viewport.top,
            Some(RowAnchor {
                entry_id,
                position: RowPosition::Card(CardPosition {
                    section: CardSection::Detail,
                    absolute_byte_offset,
                }),
            }) if entry_id == card_id && absolute_byte_offset >= new_base
        ));
    }

    #[test]
    fn omission_row_resize_preserves_its_semantic_offset() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("poll".into());
        let card_id = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "poll-1".into(),
            name: "bash".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({"operation": "poll", "process_id": "process-1"}),
        });
        let mut completed = tool_result("poll-1", "");
        completed.name = "bash".into();
        completed.process_id = Some("process-1".into());
        completed.process_state = Some("completed".into());
        completed.stdout = Some("x".repeat(20_000));
        completed.stdout_source_bytes = 20_000;
        transcript.observe_tool_result(completed);
        let mut viewport = TranscriptViewport {
            top: Some(RowAnchor {
                entry_id: card_id,
                position: RowPosition::Card(CardPosition {
                    section: CardSection::Omission,
                    absolute_byte_offset: 8,
                }),
            }),
            follow_tail: false,
            unseen_output: false,
            width: 10,
            height: 4,
            group_height: None,
            reader_generation: 0,
            sized: true,
        };
        let mut cache = TranscriptRowCache::default();
        cache.fold_mut().expand(card_id);

        viewport.set_geometry(&transcript, &mut cache, 8, 4);

        assert!(matches!(
            viewport.top,
            Some(RowAnchor {
                entry_id,
                position: RowPosition::Card(CardPosition {
                    section: CardSection::Omission,
                    absolute_byte_offset: 8,
                }),
            }) if entry_id == card_id
        ));
    }

    #[test]
    fn older_page_continues_unconsumed_navigation_from_the_preserved_anchor() {
        let mut transcript = Transcript::default();
        let current = transcript.append_prompt("current".into());
        transcript.mark_history_entries(0, "current-entry");
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 20, 6);

        let outcome = viewport.reduce(TranscriptViewAction::PageUp, &transcript, &mut cache);
        assert_eq!(outcome.consumed_rows, 0);
        assert!(outcome.remaining_rows() > 0);
        assert_eq!(
            viewport.visible_rows(&transcript, &mut cache)[0]
                .anchor
                .entry_id,
            current
        );

        let mut older = Transcript::default();
        for index in 0..4 {
            let start = older.entries().len();
            older.append_prompt(format!("older-{index}"));
            older.mark_history_entries(start, &format!("older-entry-{index}"));
        }
        assert!(transcript.prepend_history_page(&older));
        cache = TranscriptRowCache::default();
        viewport.reduce(
            TranscriptViewAction::HistoryChanged,
            &transcript,
            &mut cache,
        );
        let moved = viewport.continue_navigation(
            true,
            outcome.remaining_rows(),
            &transcript,
            &mut cache,
            false,
        );

        assert!(moved > 0);
        assert_ne!(
            viewport.visible_rows(&transcript, &mut cache)[0]
                .anchor
                .entry_id,
            current
        );
        assert!(!viewport.follows_tail());
    }

    #[test]
    fn newer_page_continues_unconsumed_navigation_without_premature_tail_follow() {
        let mut transcript = Transcript::default();
        for index in 0..8 {
            let start = transcript.entries().len();
            transcript.append_prompt(format!("line-{index}"));
            transcript.mark_history_entries(start, &format!("entry-{index}"));
        }
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 20, 5);
        viewport.reduce(TranscriptViewAction::Home, &transcript, &mut cache);
        let outcome = viewport.reduce_with_newer_history(
            TranscriptViewAction::ScrollLines(100),
            &transcript,
            &mut cache,
            true,
        );
        assert!(outcome.remaining_rows() > 0);
        assert!(!viewport.follows_tail());

        let mut newer = Transcript::default();
        for index in 8..12 {
            let start = newer.entries().len();
            newer.append_prompt(format!("line-{index}"));
            newer.mark_history_entries(start, &format!("entry-{index}"));
        }
        assert!(transcript.append_history_page(&newer));
        cache = TranscriptRowCache::default();
        viewport.reduce(
            TranscriptViewAction::HistoryChanged,
            &transcript,
            &mut cache,
        );
        assert!(
            viewport.continue_navigation(
                false,
                outcome.remaining_rows(),
                &transcript,
                &mut cache,
                false,
            ) > 0
        );
        assert!(viewport.follows_tail());
    }

    #[test]
    fn follows_tail_then_preserves_anchor_and_marks_unseen_output() {
        let mut transcript = transcript_with(40);
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 20, 6);
        let tail = viewport.visible_rows(&transcript, &mut cache);
        assert!(tail.iter().any(|row| row.plain_text() == "line-39"));

        viewport.reduce(TranscriptViewAction::PageUp, &transcript, &mut cache);
        let mut anchored = viewport.visible_rows(&transcript, &mut cache);
        assert!(!viewport.follows_tail());

        transcript.append_message_delta(2, "new output");
        viewport.reduce(TranscriptViewAction::OutputChanged, &transcript, &mut cache);
        // Only the earlier reply's emphasis changes while reading scrollback.
        for row in &mut anchored {
            assert_eq!(row.tone, TranscriptRowTone::Assistant);
            row.tone = TranscriptRowTone::Muted;
        }
        assert_eq!(viewport.visible_rows(&transcript, &mut cache), anchored);
        assert!(viewport.has_unseen_output());

        viewport.reduce(TranscriptViewAction::FollowTail, &transcript, &mut cache);
        assert!(viewport.follows_tail());
        assert!(!viewport.has_unseen_output());
    }

    #[test]
    fn page_down_to_the_bottom_restores_follow_tail() {
        let transcript = transcript_with(40);
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 20, 6);
        viewport.reduce(TranscriptViewAction::PageUp, &transcript, &mut cache);
        assert!(!viewport.follows_tail());

        for _ in 0..20 {
            viewport.reduce(TranscriptViewAction::PageDown, &transcript, &mut cache);
            if viewport.follows_tail() {
                break;
            }
        }

        assert!(viewport.follows_tail());
        assert!(!viewport.has_unseen_output());
    }

    #[test]
    fn resize_invalidates_pending_reader_navigation() {
        let transcript = transcript_with(30);
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 20, 5);
        let generation = viewport
            .reduce(TranscriptViewAction::PageUp, &transcript, &mut cache)
            .reader_generation;

        viewport.set_geometry(&transcript, &mut cache, 9, 5);

        assert_ne!(viewport.reader_generation(), generation);
    }

    #[test]
    fn resize_keeps_the_anchored_entry_and_content_offset() {
        let transcript = transcript_with(30);
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 20, 5);
        viewport.reduce(TranscriptViewAction::PageUp, &transcript, &mut cache);
        let before = viewport.top.unwrap();

        viewport.set_geometry(&transcript, &mut cache, 9, 5);
        let after = viewport.top.unwrap();

        assert_eq!(after.entry_id, before.entry_id);
        match (before.position, after.position) {
            (RowPosition::Content(before), RowPosition::Content(after)) => {
                assert!(after <= before);
            }
            _ => assert_eq!(after.position, before.position),
        }
    }

    #[test]
    fn retaining_history_cache_connects_a_loaded_page_to_the_previous_tail() {
        for live_suffix in [false, true] {
            let mut transcript = Transcript::default();
            let older = transcript.append_prompt("older".into());
            transcript.mark_history_entries(0, "older-entry");
            if live_suffix {
                transcript.append_prompt("live".into());
            }
            let mut cache = TranscriptRowCache::default();
            let top = RowAnchor {
                entry_id: older,
                position: RowPosition::Header,
            };
            let _ = collect_rows(&transcript, &mut cache, top, 40, 20);

            let mut page = Transcript::default();
            page.append_prompt("newer".into());
            page.mark_history_entries(0, "newer-entry");
            assert!(transcript.append_history_page(&page));
            cache.retain_entries(&transcript);

            let texts = collect_rows(&transcript, &mut cache, top, 40, 20)
                .iter()
                .map(TranscriptRow::plain_text)
                .collect::<Vec<_>>();
            assert!(texts.iter().any(|text| text == "newer"), "{texts:?}");
            assert_eq!(texts.iter().any(|text| text == "live"), live_suffix);
        }
    }

    #[test]
    fn user_lead_in_links_both_ways_after_a_history_page_adds_the_prompt() {
        let mut transcript = Transcript::default();
        let older = transcript.append_prompt("older".into());
        let answer = transcript.complete_message(1, "answer".into()).unwrap();
        transcript.mark_history_entries(0, "older-entry");
        let mut cache = TranscriptRowCache::default();
        let top = RowAnchor {
            entry_id: older,
            position: RowPosition::Header,
        };
        let _ = collect_rows(&transcript, &mut cache, top, 40, 20);

        let mut page = Transcript::default();
        page.append_prompt("newer".into());
        page.mark_history_entries(0, "newer-entry");
        assert!(transcript.append_history_page(&page));
        cache.retain_entries(&transcript);

        let rows = collect_rows(&transcript, &mut cache, top, 40, 20);
        let prompt = rows
            .iter()
            .position(|row| row.plain_text() == "newer")
            .expect("appended prompt");
        let [reply, spacer, lead_in, header] = &rows[prompt - 4..prompt] else {
            unreachable!()
        };
        assert_eq!(reply.plain_text(), "answer");
        assert_eq!(
            (spacer.anchor.entry_id, spacer.anchor.position, spacer.role),
            (answer, RowPosition::Spacer, TranscriptRole::Assistant)
        );
        assert_eq!(
            (
                lead_in.anchor.entry_id,
                lead_in.anchor.position,
                lead_in.role
            ),
            (answer, RowPosition::UserLeadIn, TranscriptRole::User)
        );
        assert_eq!(header.plain_text(), "");

        let mut anchor = header.anchor;
        for expected in [lead_in, spacer, reply] {
            anchor = cache.previous_anchor(&transcript, anchor, 40).unwrap();
            assert_eq!(anchor, expected.anchor);
        }
    }

    #[test]
    fn open_group_hangs_members() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("check".into());
        let mut members = Vec::new();
        for (call_id, command) in [("b1", "cargo fmt"), ("b2", "cargo test")] {
            members.push(
                transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
                    call_id: call_id.into(),
                    name: "bash".into(),
                    detail_source: crate::tool_detail::ToolDetailSource::None,
                    arguments: serde_json::json!({"command": command}),
                }),
            );
            let mut result = tool_result(call_id, "ok");
            result.name = "bash".into();
            transcript.observe_tool_result(result);
        }
        let first = members[0];
        let header = RowAnchor {
            entry_id: first,
            position: RowPosition::Header,
        };
        let action = card_action_anchor(first);
        let second = RowAnchor {
            entry_id: members[1],
            position: RowPosition::Header,
        };
        let mut cache = TranscriptRowCache::medium();
        cache.fold_mut().expand_group(first);
        // An open group's header leads straight to its first member, which hangs under it;
        // later members indent beneath it.
        assert_eq!(
            cache.row_at(&transcript, header, 60).unwrap().next,
            Some(action)
        );
        let first_row = cache.row_at(&transcript, action, 60).unwrap();
        assert_eq!(first_row.row.group_gutter, RowGutter::Connector);
        let second_row = cache.row_at(&transcript, second, 60).unwrap();
        assert_eq!(second_row.row.group_gutter, RowGutter::Indent);
        assert_eq!(
            cache
                .row_at(&transcript, header, 60)
                .unwrap()
                .row
                .group_gutter,
            RowGutter::None
        );
        // The cached header is reused.
        cache.reset_work();
        assert!(cache.row_at(&transcript, header, 60).is_some());
        assert_eq!(cache.work().rows_built, 0, "open group header was rebuilt");

        // An expanded member's detail rows sit under the group's indent, then their own
        // connector.
        cache.fold_mut().expand(first);
        let detail = card_position_after_action(
            transcript.entry(first).unwrap(),
            &cache
                .card_snapshot(transcript.entry(first).unwrap(), 60)
                .unwrap(),
        )
        .unwrap();
        let detail_row = cache.row_at(&transcript, detail, 60).unwrap();
        assert_eq!(
            (detail_row.row.group_gutter, detail_row.row.gutter),
            (RowGutter::Indent, RowGutter::Connector)
        );
        cache.fold_mut().collapse(first);

        // Once the group closes, a member's cached row no longer hangs under it.
        cache.fold_mut().collapse_group(&members);
        assert_eq!(
            cache
                .row_at(&transcript, action, 60)
                .unwrap()
                .row
                .group_gutter,
            RowGutter::None
        );
    }

    #[test]
    fn summary_keeps_gap_before_card() {
        // Low can group these tools, but the first closes a turn.
        fn command(transcript: &mut Transcript, call_id: &str, name: &str) -> TranscriptEntryId {
            let id = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: call_id.into(),
                name: name.into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: serde_json::json!({"command": "cargo build", "path": "a.rs"}),
            });
            let mut result = tool_result(call_id, "ok\n");
            result.name = name.into();
            transcript.observe_tool_result(result);
            id
        }
        let mut transcript = Transcript::default();
        let prompt = transcript.append_prompt("build".into());
        let first = command(&mut transcript, "b1", "bash");
        assert!(transcript.attach_run_summary(crate::transcript::RunTotals::finished(2_000, 1)));
        let second = command(&mut transcript, "r1", "read");
        let top = RowAnchor {
            entry_id: prompt,
            position: RowPosition::Header,
        };
        let mut cache = TranscriptRowCache::default();
        let rows = collect_rows(&transcript, &mut cache, top, 60, 40);
        // A card that closes a turn keeps its summary and gap before the next card.
        let joined = rows
            .iter()
            .skip_while(|row| row.anchor.entry_id != first)
            .map(|row| row.anchor)
            .take(4)
            .collect::<Vec<_>>();
        assert_eq!(
            joined
                .iter()
                .map(|anchor| anchor.position)
                .collect::<Vec<_>>(),
            [
                RowPosition::Header,
                RowPosition::RunSummary,
                RowPosition::Spacer,
                RowPosition::Header,
            ]
        );
        assert_eq!(joined[3].entry_id, second);
        let mut anchor = rows.last().unwrap().anchor;
        for expected in rows.iter().rev().skip(1) {
            anchor = cache.previous_anchor(&transcript, anchor, 60).unwrap();
            assert_eq!(anchor, expected.anchor);
        }
    }

    #[test]
    fn stale_gap_resumes_at_next_card() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("read".into());
        let mut read = |call_id: &str, path: &str| {
            let id = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: call_id.into(),
                name: "read".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: serde_json::json!({"path": path}),
            });
            transcript.observe_tool_result(tool_result(call_id, "text"));
            id
        };
        let first = read("r1", "a.rs");
        let second = read("r2", "b.rs");
        let mut cache = TranscriptRowCache::default();
        let gap = RowAnchor {
            entry_id: first,
            position: RowPosition::Spacer,
        };
        // Two reads form a closed group, so a viewport resting on the old gap between them
        // resumes at the group's line, not at the hidden second read.
        assert!(cache.row_at(&transcript, gap, 60).is_none());
        assert_eq!(
            normalize_anchor(
                &transcript,
                &mut cache,
                gap,
                60,
                AnchorNormalization::Content
            ),
            Some(RowAnchor {
                entry_id: first,
                position: RowPosition::Header,
            })
        );
        // Open, the second read's line follows directly.
        cache.fold_mut().expand_group(first);
        assert_eq!(
            normalize_anchor(
                &transcript,
                &mut cache,
                gap,
                60,
                AnchorNormalization::Content
            ),
            Some(RowAnchor {
                entry_id: second,
                position: RowPosition::Header,
            })
        );
    }

    #[test]
    fn peek_skips_exit_status() {
        // The backend opens a failed command's output with its exit status.
        for (output, peek) in [
            (
                "Command exited with code 1\nchecking\nerror: foo",
                vec!["error: foo", "+ 1 more line"],
            ),
            ("Command exited with code 1\nerror: foo", vec!["error: foo"]),
            (
                "Command exited with code 1: checking\nerror: foo",
                vec!["error: foo", "+ 1 more line"],
            ),
            ("Command exited with code 1: error: foo", vec!["error: foo"]),
            ("Command exited with code 1", vec![]),
        ] {
            let mut transcript = Transcript::default();
            transcript.append_prompt("lint".into());
            let card = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: "b1".into(),
                name: "bash".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: serde_json::json!({"command": "cargo clippy"}),
            });
            let mut result = tool_result("b1", output);
            result.name = "bash".into();
            result.is_error = true;
            result.exit_code = Some(1);
            result.output_has_exit_status = true;
            transcript.observe_tool_result(result);
            let top = RowAnchor {
                entry_id: transcript.entries()[0].id,
                position: RowPosition::Header,
            };
            let rows = collect_rows(&transcript, &mut TranscriptRowCache::default(), top, 60, 40);
            let shown = rows
                .iter()
                .filter(|row| {
                    row.anchor.entry_id == card && row.kind == TranscriptRowKind::CardDetail
                })
                .map(TranscriptRow::plain_text)
                .collect::<Vec<_>>();
            assert_eq!(shown, peek, "{output}");
        }
    }

    #[test]
    fn running_explore_group_reads_present() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("look".into());
        for (call_id, path) in [("r1", "a.rs"), ("r2", "b.rs")] {
            transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: call_id.into(),
                name: "read".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: serde_json::json!({"path": path}),
            });
        }
        transcript.observe_tool_result(tool_result("r1", "text"));
        let rows = rows_of(&transcript, &mut TranscriptRowCache::medium());
        assert!(
            rows.iter()
                .any(|row| row.plain_text().starts_with("● Exploring 2 files")),
            "{:?}",
            row_text(&rows)
        );
        transcript.observe_tool_result(tool_result("r2", "text"));
        let rows = rows_of(&transcript, &mut TranscriptRowCache::medium());
        assert!(
            rows.iter()
                .any(|row| row.plain_text().starts_with("• Explored 2 files")),
            "{:?}",
            row_text(&rows)
        );
    }

    #[test]
    fn failed_command_prioritizes_diagnostics_and_keeps_browse_anchors() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("check".into());
        let id = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "compile".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"command":"cargo check"}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
        });
        let output = "Command exited with code 101\nChecking demo\nerror[E0308]: expected u32\u{1b}\n --> src/lib.rs:9:3\u{202e}\nerror: could not compile demo";
        let mut result = tool_result("compile", output);
        result.name = "bash".into();
        result.is_error = true;
        result.exit_code = Some(101);
        result.output_has_exit_status = true;
        transcript.observe_tool_result(result);
        let mut cache = TranscriptRowCache::default();
        let rows = card_rows(&transcript, &mut cache, id, 70);
        assert!(rows[0].plain_text().contains("exit 101"));
        assert!(rows[1].plain_text().contains("expected u32"));
        assert_eq!(rows[2].plain_text(), "+ 3 more lines");
        cache.fold_mut().set_verbosity(Verbosity::Medium);
        let rows = card_rows(&transcript, &mut cache, id, 70);
        assert!(rows[2].plain_text().contains("src/lib.rs:9:3"));
        assert_eq!(rows[3].plain_text(), "+ 2 more lines");
        assert!(
            rows.iter()
                .all(|r| !r.plain_text().contains(['\x1b', '\u{202e}']))
        );
        for pair in rows[..4].windows(2) {
            assert_eq!(
                cache.previous_anchor(&transcript, pair[1].anchor, 70),
                Some(pair[0].anchor)
            );
        }
        cache.fold_mut().expand(id);
        let full = row_text(&card_rows(&transcript, &mut cache, id, 70)).join("\n");
        assert!(
            full.contains("could not compile demo") && !full.contains("more lines"),
            "{full}"
        );
    }

    #[test]
    fn failed_command_peeks_last_line() {
        let mut transcript = Transcript::default();
        let prompt = transcript.append_prompt("lint".into());
        let mut command = |call_id: &str, text: &str, failed: bool| {
            let id = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: call_id.into(),
                name: "bash".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: serde_json::json!({"command": "cargo clippy"}),
            });
            let mut result = tool_result(call_id, text);
            result.name = "bash".into();
            result.is_error = failed;
            transcript.observe_tool_result(result);
            id
        };
        let failed = command("b1", "checking\nwarning: x\nerror: unused import\n", true);
        let passed = command("b2", "ok\n", false);
        transcript.complete_message(1, "done".into());
        let top = RowAnchor {
            entry_id: prompt,
            position: RowPosition::Header,
        };
        let mut cache = TranscriptRowCache::default();
        let rows = collect_rows(&transcript, &mut cache, top, 60, 40);
        let card_rows = |id| {
            rows.iter()
                .filter(|row| row.anchor.entry_id == id && row.kind != TranscriptRowKind::Spacer)
                .map(|row| (row.plain_text(), row.gutter))
                .collect::<Vec<_>>()
        };
        // Collapsed, the failed command shows what it printed last and how much more
        // there is; the one that passed stays one line.
        assert_eq!(card_rows(failed).len(), 3, "{:?}", card_rows(failed));
        assert_eq!(
            card_rows(failed)[1],
            ("error: unused import".to_owned(), RowGutter::Connector)
        );
        assert_eq!(
            card_rows(failed)[2],
            ("+ 2 more lines".to_owned(), RowGutter::Indent)
        );
        assert_eq!(card_rows(passed).len(), 1);
        // Walking back up from the hint reaches the peek, then the action line.
        let hint = rows
            .iter()
            .find(|row| row.plain_text().starts_with("+ 2 more lines"))
            .unwrap()
            .anchor;
        let peek = cache.previous_anchor(&transcript, hint, 60).unwrap();
        assert_eq!(
            peek.position,
            RowPosition::Card(CardPosition {
                section: CardSection::ErrorPeek,
                absolute_byte_offset: 0,
            })
        );
        assert_eq!(
            cache.previous_anchor(&transcript, peek, 60),
            Some(RowAnchor {
                entry_id: failed,
                position: RowPosition::Header,
            })
        );
        // The peek keeps a blank row before the next card, and walking back from that
        // card reaches it.
        let gap = cache
            .previous_anchor(
                &transcript,
                RowAnchor {
                    entry_id: passed,
                    position: RowPosition::Header,
                },
                60,
            )
            .unwrap();
        assert_eq!(
            gap,
            RowAnchor {
                entry_id: failed,
                position: RowPosition::Spacer,
            }
        );
        assert_eq!(cache.previous_anchor(&transcript, gap, 60), Some(hint));
        // Expanded, the full output replaces the peek.
        cache.fold_mut().expand(failed);
        let rows = collect_rows(&transcript, &mut cache, top, 60, 40);
        assert!(
            !rows
                .iter()
                .any(|row| row.plain_text().starts_with("+ 2 more lines"))
        );
        assert!(
            rows.iter()
                .any(|row| row.plain_text().contains("warning: x"))
        );
    }

    #[test]
    fn collapsed_cards_stack_flush() {
        let mut transcript = Transcript::default();
        let prompt = transcript.append_prompt("tidy up".into());
        let mut finish = |call_id: &str, name: &str, arguments: serde_json::Value| {
            let id = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: call_id.into(),
                name: name.into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments,
            });
            let mut result = tool_result(call_id, "out\nmore");
            result.name = name.into();
            transcript.observe_tool_result(result);
            id
        };
        let first = finish("b1", "bash", serde_json::json!({"command": "cargo build"}));
        finish("b2", "bash", serde_json::json!({"command": "cargo test"}));
        let group = finish("r1", "read", serde_json::json!({"path": "a.rs"}));
        finish("r2", "read", serde_json::json!({"path": "b.rs"}));
        let last = finish("b3", "bash", serde_json::json!({"command": "cargo clippy"}));
        transcript.complete_message(1, "done".into());
        let mut cache = TranscriptRowCache::medium();
        // An expanded card shows its result rows, so it keeps a blank row before the next card.
        cache.fold_mut().expand_group(first);
        cache.fold_mut().expand(first);
        let top = RowAnchor {
            entry_id: prompt,
            position: RowPosition::Header,
        };
        let rows = collect_rows(&transcript, &mut cache, top, 60, 40);
        let mut tool_rows = rows
            .iter()
            .skip_while(|row| row.anchor.entry_id != first)
            .map(|row| row.kind)
            .collect::<Vec<_>>();
        tool_rows.truncate(9);
        assert_eq!(
            tool_rows,
            [
                // An open group's first member hangs directly under its header.
                TranscriptRowKind::CardGroup,
                TranscriptRowKind::CardAction,
                TranscriptRowKind::CardDetail,
                TranscriptRowKind::CardDetail,
                TranscriptRowKind::Spacer,
                // A collapsed card is followed directly by the next card's line.
                TranscriptRowKind::CardAction,
                TranscriptRowKind::CardGroup,
                TranscriptRowKind::CardAction,
                TranscriptRowKind::Spacer,
            ]
        );
        assert!(rows.iter().any(|row| row.anchor.entry_id == group));
        // Scrolling up from the first member reaches the header.
        assert_eq!(
            cache.previous_anchor(&transcript, card_action_anchor(first), 60),
            Some(RowAnchor {
                entry_id: first,
                position: RowPosition::Header,
            })
        );
        // The prompt's surface padding is followed by a plain gap before the first card.
        let after_prompt = rows
            .iter()
            .skip_while(|row| {
                row.anchor.entry_id != prompt || row.kind != TranscriptRowKind::Spacer
            })
            .take(3)
            .map(|row| (row.anchor.position, row.role))
            .collect::<Vec<_>>();
        assert_eq!(
            after_prompt,
            [
                (RowPosition::Spacer, TranscriptRole::User),
                (RowPosition::UserLeadOut, TranscriptRole::Tool),
                (RowPosition::Header, TranscriptRole::Tool),
            ]
        );
        // The reply keeps a blank row after the last card.
        let after_last = rows
            .iter()
            .skip_while(|row| row.anchor.entry_id != last)
            .nth(1)
            .unwrap();
        assert_eq!(
            (after_last.anchor.position, after_last.kind),
            (RowPosition::Spacer, TranscriptRowKind::Spacer)
        );

        // Walking back from the reply's header visits the same rows in reverse, across
        // the flush joins too.
        let mut anchor = rows.last().unwrap().anchor;
        for expected in rows.iter().rev().skip(1) {
            anchor = cache.previous_anchor(&transcript, anchor, 60).unwrap();
            assert_eq!(anchor, expected.anchor);
        }
    }

    #[test]
    fn consecutive_prompts_share_one_spacer_without_a_lead_in() {
        let mut transcript = Transcript::default();
        let first = transcript.append_prompt("first".into());
        transcript.append_prompt("second".into());
        let mut cache = TranscriptRowCache::default();
        let top = RowAnchor {
            entry_id: first,
            position: RowPosition::Header,
        };
        let positions = collect_rows(&transcript, &mut cache, top, 40, 20)
            .iter()
            .map(|row| row.anchor.position)
            .collect::<Vec<_>>();
        assert!(positions.contains(&RowPosition::Spacer));
        assert!(!positions.contains(&RowPosition::UserLeadIn));
    }

    #[test]
    fn scrolled_lead_in_survives_a_history_page_landing_before_its_prompt() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("older".into());
        let answer = transcript.complete_message(1, "answer".into()).unwrap();
        transcript.mark_history_entries(0, "older-entry");
        transcript.append_prompt("live".into());
        transcript.complete_message(2, "live answer".into());
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 40, 3);
        viewport.reduce(TranscriptViewAction::Home, &transcript, &mut cache);
        let lead_in = RowAnchor {
            entry_id: answer,
            position: RowPosition::UserLeadIn,
        };
        while viewport.scrolled_top() != Some(lead_in) {
            let moved = viewport
                .reduce(
                    TranscriptViewAction::ScrollLines(1),
                    &transcript,
                    &mut cache,
                )
                .consumed_rows;
            assert_eq!(moved, 1, "never reached the lead-in");
        }

        // A page that starts with a reply lands between the answer and the live prompt.
        let mut page = Transcript::default();
        page.complete_message(9, "middle".into());
        page.mark_history_entries(0, "middle-entry");
        assert!(transcript.append_history_page(&page));
        cache.retain_entries(&transcript);
        viewport.reduce(
            TranscriptViewAction::HistoryChanged,
            &transcript,
            &mut cache,
        );

        let rows = viewport.visible_rows(&transcript, &mut cache);
        assert_eq!(
            rows.first().map(|row| row.anchor),
            Some(RowAnchor {
                entry_id: answer,
                position: RowPosition::Spacer,
            })
        );
        let mut seen = Vec::new();
        for _ in 0..12 {
            seen.extend(
                viewport
                    .visible_rows(&transcript, &mut cache)
                    .iter()
                    .map(TranscriptRow::plain_text),
            );
            viewport.reduce(
                TranscriptViewAction::ScrollLines(1),
                &transcript,
                &mut cache,
            );
        }
        assert!(seen.iter().any(|text| text == "middle"));
        assert!(seen.iter().any(|text| text == "live"));
    }

    #[test]
    fn retaining_history_cache_removes_links_into_an_evicted_suffix() {
        let mut transcript = Transcript::default();
        let older = transcript.append_prompt("older".into());
        transcript.mark_history_entries(0, "older-entry");
        let start = transcript.entries().len();
        transcript.append_prompt("newer".into());
        transcript.mark_history_entries(start, "newer-entry");
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 40, 2);
        viewport.reduce(TranscriptViewAction::Home, &transcript, &mut cache);
        let _ = viewport.visible_rows(&transcript, &mut cache);

        transcript.retain_historical_entries(1, true).unwrap();
        cache.retain_entries(&transcript);
        let last = cache.last_anchor(&transcript, transcript.entry(older).unwrap(), 40);
        assert!(cache.row_at(&transcript, last, 40).unwrap().next.is_none());
        viewport.reduce(
            TranscriptViewAction::HistoryChanged,
            &transcript,
            &mut cache,
        );
        viewport.reduce(TranscriptViewAction::PageDown, &transcript, &mut cache);
        let rows = viewport.visible_rows(&transcript, &mut cache);
        assert!(rows.iter().any(|row| row.plain_text() == "older"));
        assert!(rows.iter().all(|row| row.anchor.entry_id == older));
    }

    #[test]
    fn retaining_history_cache_keeps_the_viewport_anchored_after_a_prepend() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("current\n".repeat(30));
        transcript.mark_history_entries(0, "current-entry");
        let mut cache = TranscriptRowCache::default();
        let mut viewport = TranscriptViewport::default();
        viewport.set_geometry(&transcript, &mut cache, 80, 20);
        viewport.reduce(TranscriptViewAction::Home, &transcript, &mut cache);
        let before = viewport.visible_rows(&transcript, &mut cache);

        let mut page = Transcript::default();
        page.append_prompt("older".into());
        page.mark_history_entries(0, "older-entry");
        assert!(transcript.prepend_history_page(&page));
        cache.retain_entries(&transcript);
        viewport.reduce(
            TranscriptViewAction::HistoryChanged,
            &transcript,
            &mut cache,
        );
        assert_eq!(viewport.visible_rows(&transcript, &mut cache), before);

        viewport.reduce(
            TranscriptViewAction::ScrollLines(-20),
            &transcript,
            &mut cache,
        );
        let texts = viewport
            .visible_rows(&transcript, &mut cache)
            .iter()
            .map(TranscriptRow::plain_text)
            .collect::<Vec<_>>();
        let older = texts
            .iter()
            .position(|text| text == "older")
            .expect("prepended page");
        let current = texts
            .iter()
            .position(|text| text == "current")
            .expect("retained page");
        assert!(older < current, "{texts:?}");
    }

    #[test]
    fn retaining_entries_keeps_surviving_layout_and_drops_evicted_entries() {
        let mut transcript = Transcript::default();
        let current = transcript.append_prompt("current".into());
        transcript.mark_history_entries(0, "current-entry");
        let mut cache = TranscriptRowCache::default();
        let anchor = RowAnchor {
            entry_id: current,
            position: RowPosition::Header,
        };
        assert!(cache.row_at(&transcript, anchor, 40).is_some());

        // A prepended page leaves the surviving entry's cached layout reusable.
        let mut older = Transcript::default();
        older.append_prompt("older".into());
        older.mark_history_entries(0, "older-entry");
        assert!(transcript.prepend_history_page(&older));
        cache.retain_entries(&transcript);
        cache.reset_work();
        assert!(cache.row_at(&transcript, anchor, 40).is_some());
        assert_eq!(cache.work().rows_built, 0, "surviving row was rebuilt");
        assert_eq!(cache.work().cache_hits, 1);

        // Evicting the entry drops its rows and the bookkeeping that indexed them.
        transcript.retain_historical_entries(0, false).unwrap();
        cache.retain_entries(&transcript);
        assert!(transcript.entry(current).is_none());
        assert!(cache.rows.keys().all(|key| key.entry_id != current));
        assert!(
            cache
                .insertion_order
                .iter()
                .all(|key| key.entry_id != current)
        );
        assert_eq!(
            cache.retained_bytes,
            cache
                .rows
                .values()
                .map(|cached| cached.row.retained_bytes())
                .sum::<usize>(),
        );
    }

    #[test]
    fn history_changes_preserve_surviving_anchors_and_fall_back_after_eviction() {
        let mut transcript = Transcript::default();
        let current = transcript.append_prompt("current".into());
        transcript.mark_history_entries(0, "current-entry");
        let live = transcript.append_prompt("live".into());
        let mut viewport = TranscriptViewport {
            top: Some(RowAnchor {
                entry_id: current,
                position: RowPosition::Header,
            }),
            follow_tail: false,
            ..TranscriptViewport::default()
        };
        let mut cache = TranscriptRowCache::default();
        let mut older = Transcript::default();
        older.append_prompt("older".into());
        older.mark_history_entries(0, "older-entry");

        assert!(transcript.prepend_history_page(&older));
        viewport.reduce(
            TranscriptViewAction::HistoryChanged,
            &transcript,
            &mut cache,
        );
        assert_eq!(viewport.top.unwrap().entry_id, current);

        viewport.top = Some(RowAnchor {
            entry_id: transcript.entries()[0].id,
            position: RowPosition::Header,
        });
        transcript.retain_historical_entries(0, false).unwrap();
        cache = TranscriptRowCache::default();
        viewport.reduce(
            TranscriptViewAction::HistoryChanged,
            &transcript,
            &mut cache,
        );
        assert_eq!(viewport.top.unwrap().entry_id, live);
        assert!(!viewport.follow_tail);
    }

    #[test]
    fn anchored_viewport_survives_authoritative_replacement() {
        let mut transcript = Transcript::default();
        transcript.append_exchange("prompt".into());
        transcript.start_message(1);
        transcript.append_message_delta(1, &numbered_lines("draft", 30));
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 20, 5);
        viewport.reduce(TranscriptViewAction::PageUp, &transcript, &mut cache);
        assert!(!viewport.follows_tail());

        transcript.complete_message(1, "ééé final".into());
        viewport.reduce(TranscriptViewAction::OutputChanged, &transcript, &mut cache);
        let rows = viewport.visible_rows(&transcript, &mut cache);

        assert!(!rows.is_empty());
        assert!(rows.iter().any(|row| row.plain_text() == "ééé final"));
        assert!(viewport.has_unseen_output());
    }

    #[test]
    fn visible_work_is_independent_of_transcript_entry_count() {
        fn measured_work(entry_count: usize) -> (LayoutWork, LayoutWork) {
            let mut transcript = Transcript::default();
            for turn in 0..entry_count / 2 {
                transcript.append_exchange("same prompt".into());
                transcript.complete_message(turn as u64, "**same response**".into());
            }
            let mut viewport = TranscriptViewport::default();
            let mut cache = TranscriptRowCache::default();
            viewport.set_geometry(&transcript, &mut cache, 100, 15);
            let _ = viewport.visible_rows(&transcript, &mut cache);
            let cold = cache.work();
            cache.reset_work();
            let _ = viewport.visible_rows(&transcript, &mut cache);
            (cold, cache.work())
        }

        let small = measured_work(1_000);
        let large = measured_work(100_000);

        assert_eq!(large, small);
        assert_eq!(large.1.rows_built, 0);
        assert_eq!(large.1.markdown_source_bytes_parsed, 0);
        assert_eq!(large.1.syntax_source_bytes, 0);
    }

    #[test]
    fn repeated_render_reuses_cached_rows() {
        let transcript = transcript_with(10_000);
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 80, 12);
        let first = viewport.visible_rows(&transcript, &mut cache);
        cache.reset_work();
        let second = viewport.visible_rows(&transcript, &mut cache);
        let work = cache.work();

        assert_eq!(second, first);
        assert_eq!(work.rows_built, 0);
        assert!(work.cache_hits >= second.len());
    }

    #[test]
    fn row_cache_enforces_row_and_byte_caps() {
        let mut transcript = Transcript::default();
        for index in 0..5_000 {
            transcript.append_exchange(format!("{index}:{}", "x".repeat(1_024)));
        }
        let mut cache = TranscriptRowCache::default();
        for entry in transcript.entries() {
            let _ = cache.row_at(
                &transcript,
                RowAnchor {
                    entry_id: entry.id,
                    position: RowPosition::Header,
                },
                2_048,
            );
            let _ = cache.row_at(
                &transcript,
                RowAnchor {
                    entry_id: entry.id,
                    position: RowPosition::Content(0),
                },
                2_048,
            );
        }

        assert!(cache.rows.len() <= CACHE_MAX_ROWS);
        assert!(cache.predecessors.len() <= CACHE_MAX_ROWS);
        assert!(cache.furthest_content.len() <= CACHE_MAX_ROWS);
        assert!(cache.retained_bytes <= CACHE_MAX_BYTES);
    }

    #[test]
    fn card_projection_cache_enforces_entry_and_byte_caps() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("tools".into());
        for index in 0..500 {
            let call_id = format!("call-{index}");
            transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: call_id.clone(),
                name: "read".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: serde_json::json!({"path": format!("file-{index}")}),
            });
            transcript.observe_tool_result(tool_result(&call_id, &"x".repeat(4_000)));
        }
        let mut cache = TranscriptRowCache::default();
        for entry in transcript.entries() {
            let _ = cache.row_at(
                &transcript,
                RowAnchor {
                    entry_id: entry.id,
                    position: RowPosition::Header,
                },
                80,
            );
        }

        assert!(cache.cards.len() <= CARD_CACHE_MAX_ENTRIES);
        assert!(cache.card_retained_bytes <= CARD_CACHE_MAX_BYTES);
    }

    #[test]
    fn streaming_append_reuses_the_stable_wrapped_prefix() {
        let mut transcript = Transcript::default();
        transcript.append_exchange("prompt".into());
        transcript.start_message(1);
        transcript.append_message_delta(1, &numbered_blocks("stable", 5_000));
        transcript.append_message_delta(1, "growing");
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 80, 12);
        let _ = viewport.visible_rows(&transcript, &mut cache);
        cache.reset_work();

        transcript.append_message_delta(1, " tail");
        let rows = viewport.visible_rows(&transcript, &mut cache);
        let work = cache.work();

        assert!(rows.iter().any(|row| row.plain_text() == "growing tail"));
        assert!(work.rows_built <= 2, "stable rows were rebuilt: {work:?}");
        assert!(
            work.bytes_scanned <= 80 * (12 + OVERSCAN_ROWS),
            "work exceeded the visible window and overscan: {work:?}"
        );
        assert!(
            work.markdown_source_bytes_parsed <= 64,
            "stable Markdown blocks were reparsed: {work:?}"
        );
        assert!(work.markdown_source_bytes_reused > 0);
    }

    #[test]
    fn appending_an_entry_invalidates_the_previous_tail_link() {
        let mut transcript = Transcript::default();
        transcript.append_exchange("first".into());
        transcript.complete_message(1, "answer".into());
        let first_assistant = transcript.latest_assistant_entry().unwrap().id;
        let mut cache = TranscriptRowCache::default();
        let tail = cache.last_anchor(&transcript, transcript.entry(first_assistant).unwrap(), 80);
        assert!(cache.row_at(&transcript, tail, 80).unwrap().next.is_none());

        transcript.append_exchange("second".into());

        assert!(matches!(
            cache.row_at(&transcript, tail, 80).unwrap().next,
            Some(RowAnchor {
                position: RowPosition::Spacer,
                ..
            })
        ));
    }

    #[test]
    fn moving_historical_process_to_live_suffix_invalidates_cached_links() {
        let mut transcript = Transcript::default();
        let older = transcript.append_prompt("older".into());
        transcript.mark_history_entries(0, "older-entry");
        let process_start = transcript.entries().len();
        let process = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "poll-history".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"operation": "poll", "process_id": "process-live"}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
        });
        let mut completed = tool_result("poll-history", "historical output");
        completed.name = "bash".into();
        completed.process_id = Some("process-live".into());
        completed.process_state = Some("completed".into());
        completed.stdout = Some("historical output".into());
        completed.stdout_source_bytes = 17;
        transcript.observe_tool_result(completed);
        transcript.mark_history_entries(process_start, "process-entry");
        let newer_start = transcript.entries().len();
        let newer = transcript.append_prompt("newer".into());
        transcript.mark_history_entries(newer_start, "newer-entry");

        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 80, 40);
        viewport.reduce(TranscriptViewAction::Home, &transcript, &mut cache);
        let _ = viewport.visible_rows(&transcript, &mut cache);

        let reused = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "poll-live".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"operation": "poll", "process_id": "process-live"}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
        });
        assert_eq!(reused, process);
        let rows = viewport.visible_rows(&transcript, &mut cache);
        let mut rendered_order = Vec::new();
        for row in rows {
            if rendered_order.last() != Some(&row.anchor.entry_id) {
                rendered_order.push(row.anchor.entry_id);
            }
        }

        assert_eq!(
            transcript
                .entries()
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            vec![older, newer, process]
        );
        assert_eq!(rendered_order, vec![older, newer, process]);
    }

    #[test]
    fn large_messages_switch_to_complete_plain_text_without_an_omission() {
        let mut transcript = Transcript::default();
        transcript.append_exchange("prompt".into());
        let assistant = transcript.start_message(1);
        transcript.append_message_delta(1, &"x".repeat(MARKDOWN_SOURCE_MAX_BYTES - 1));
        let mut cache = TranscriptRowCache::default();
        let header = RowAnchor {
            entry_id: assistant,
            position: RowPosition::Header,
        };
        assert!(matches!(
            cache.row_at(&transcript, header, 80).unwrap().next,
            Some(RowAnchor {
                position: RowPosition::Markdown(MarkdownPosition {
                    output_offset: 0,
                    ..
                }),
                ..
            })
        ));

        transcript.append_message_delta(1, &"x".repeat(ENTRY_PRESENTATION_CHUNK_BYTES + 1));

        assert!(matches!(
            cache.row_at(&transcript, header, 80).unwrap().next,
            Some(RowAnchor {
                position: RowPosition::Content(0),
                ..
            })
        ));
    }

    #[test]
    fn scrolled_markdown_anchor_survives_switch_to_full_plain_text() {
        let mut transcript = Transcript::default();
        let assistant = transcript.start_message(1);
        transcript.append_message_delta(1, &"**界 heading**\n".repeat(1_000));
        let mut cache = TranscriptRowCache::default();
        let mut viewport = TranscriptViewport::default();
        viewport.set_geometry(&transcript, &mut cache, 80, 8);
        viewport.reduce(TranscriptViewAction::PageUp, &transcript, &mut cache);
        let old = viewport.top.unwrap();
        assert!(matches!(old.position, RowPosition::Markdown(_)));
        transcript.append_message_delta(1, &"界 tail\n".repeat(10_000));
        viewport.reduce(
            TranscriptViewAction::HistoryChanged,
            &transcript,
            &mut cache,
        );
        assert!(!viewport.follows_tail());
        let anchor = viewport.top.unwrap();
        assert_eq!(anchor.entry_id, assistant);
        assert!(matches!(anchor.position, RowPosition::Content(_)));
        let rows = viewport.visible_rows(&transcript, &mut cache);
        assert!(!rows.is_empty());
        assert!(rows.iter().any(|row| row.plain_text().contains("界")));
        viewport.reduce(TranscriptViewAction::Home, &transcript, &mut cache);
        let rows = viewport.visible_rows(&transcript, &mut cache);
        assert!(
            rows.iter()
                .any(|row| row.plain_text().contains("**界 heading**"))
        );
    }

    #[test]
    fn authoritative_completion_invalidates_cached_content() {
        let mut transcript = Transcript::default();
        transcript.append_exchange("prompt".into());
        transcript.append_message_delta(1, "streaming draft");
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 80, 6);
        assert!(
            viewport
                .visible_rows(&transcript, &mut cache)
                .iter()
                .any(|row| row.plain_text() == "streaming draft")
        );

        transcript.complete_message(1, "authoritative answer".into());
        let rows = viewport.visible_rows(&transcript, &mut cache);

        assert!(
            rows.iter()
                .any(|row| row.plain_text() == "authoritative answer")
        );
        assert!(rows.iter().all(|row| row.plain_text() != "streaming draft"));
    }

    #[test]
    fn markdown_code_blocks_preserve_blank_source_lines() {
        fn projected_content(source: &str, width: usize) -> Vec<String> {
            let mut transcript = Transcript::default();
            transcript.append_exchange("prompt".into());
            transcript.complete_message(1, source.into());
            let mut viewport = TranscriptViewport::default();
            let mut cache = TranscriptRowCache::default();
            viewport.set_geometry(&transcript, &mut cache, width, 10);
            viewport
                .visible_rows(&transcript, &mut cache)
                .into_iter()
                .filter(|row| {
                    row.kind == TranscriptRowKind::Content && row.role == TranscriptRole::Assistant
                })
                .map(|row| row.plain_text())
                .collect()
        }

        for source in ["```text\na\n\nb\n```", "    a\n\n    b"] {
            let content = projected_content(source, 20);
            assert!(
                content.windows(3).any(|rows| rows == ["a", "", "b"]),
                "missing blank code row for {source:?}: {content:?}"
            );
        }

        let exact_width = projected_content("```text\n1234\nnext\n```", 4);
        assert_eq!(&exact_width[..2], ["1234", "next"]);
        let exact_width_with_blank = projected_content("```text\n1234\n\nnext\n```", 4);
        assert_eq!(&exact_width_with_blank[..3], ["1234", "", "next"]);
    }

    #[test]
    fn exact_width_markdown_boundaries_keep_one_paragraph_gap() {
        let mut transcript = Transcript::default();
        transcript.append_exchange("prompt".into());
        transcript.complete_message(1, "1234\n\nnext".into());
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 4, 8);
        let content = viewport
            .visible_rows(&transcript, &mut cache)
            .into_iter()
            .filter(|row| {
                row.kind == TranscriptRowKind::Content && row.role == TranscriptRole::Assistant
            })
            .map(|row| row.plain_text())
            .collect::<Vec<_>>();

        assert_eq!(content, ["1234", "", "next"]);
    }

    #[test]
    fn markdown_resize_keeps_the_nearest_output_row() {
        let mut transcript = Transcript::default();
        transcript.append_exchange("prompt".into());
        transcript.complete_message(1, "abcdefghijklmnopqrstuvwxyz0123456789".into());
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 6, 2);
        viewport.reduce(TranscriptViewAction::PageUp, &transcript, &mut cache);
        let RowPosition::Markdown(before) = viewport.top.unwrap().position else {
            panic!("assistant Markdown must use a Markdown anchor");
        };

        viewport.set_geometry(&transcript, &mut cache, 5, 2);
        let RowPosition::Markdown(after) = viewport.top.unwrap().position else {
            panic!("assistant Markdown must retain a Markdown anchor");
        };

        assert!(after.output_offset <= before.output_offset);
        assert!(before.output_offset - after.output_offset < 5);
        assert!(after.output_offset > 0);
    }

    #[test]
    fn styled_markdown_wraps_on_grapheme_boundaries_across_spans() {
        let mut transcript = Transcript::default();
        transcript.append_exchange("prompt".into());
        transcript.complete_message(1, "**ab界**cd".into());
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 4, 4);
        let rows = viewport.visible_rows(&transcript, &mut cache);
        let content = rows
            .iter()
            .filter(|row| row.kind == TranscriptRowKind::Content)
            .collect::<Vec<_>>();

        assert_eq!(content[0].plain_text(), "ab界");
        assert!(content[0].spans.iter().all(|span| span.style.strong));
        assert_eq!(content[1].plain_text(), "cd");
        assert!(content[1].spans.iter().all(|span| !span.style.strong));
    }

    #[test]
    fn highlighted_tabs_keep_terminal_safe_text_and_source_affinity() {
        let source = "```rust\nfn\tmain() {}\n```";
        let mut transcript = Transcript::default();
        transcript.append_exchange("prompt".into());
        transcript.complete_message(1, source.into());
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 40, 8);
        let rows = viewport.visible_rows(&transcript, &mut cache);
        let code = rows
            .iter()
            .find(|row| {
                row.role == TranscriptRole::Assistant
                    && row.kind == TranscriptRowKind::Content
                    && row.plain_text().contains("main")
            })
            .unwrap();

        assert_eq!(code.plain_text(), "fn  main() {}");
        assert!(!code.plain_text().contains('\t'));
        assert!(
            code.spans
                .iter()
                .any(|span| span.style.syntax == crate::syntax::SyntaxClass::Keyword)
        );
        let expanded_tab = code.spans.iter().find(|span| span.text == "  ").unwrap();
        assert_eq!(
            &source[expanded_tab.affinity.source_offset..expanded_tab.affinity.source_end],
            "\t"
        );
    }

    #[test]
    fn closing_and_promoting_a_fence_invalidates_uniform_cached_rows() {
        let mut transcript = Transcript::default();
        let (_, assistant) = transcript.append_exchange("prompt".into());
        transcript.start_message(1);
        transcript.append_message_delta(1, "before\n\n```rust\nfn main() {}\n");
        let mut cache = TranscriptRowCache::default();
        let entry = transcript.entry(assistant).unwrap();
        let snapshot = cache.markdown_snapshot(entry, 80);
        let code_start = snapshot.output_for_source(entry.content.find("fn main").unwrap(), 0);
        let anchor = RowAnchor {
            entry_id: assistant,
            position: RowPosition::Markdown(snapshot.position_at(code_start)),
        };
        let uniform = cache.row_at(&transcript, anchor, 80).unwrap().row;
        assert!(
            uniform
                .spans
                .iter()
                .all(|span| span.style.syntax == crate::syntax::SyntaxClass::Plain)
        );

        transcript.append_message_delta(1, "```\n\nafter");
        cache.reset_work();
        let highlighted = cache.row_at(&transcript, anchor, 80).unwrap().row;
        assert!(
            highlighted
                .spans
                .iter()
                .any(|span| span.style.syntax != crate::syntax::SyntaxClass::Plain)
        );
        assert_eq!(cache.work().cache_hits, 0);
        assert_eq!(cache.work().syntax_fences_highlighted, 1);

        transcript.append_message_delta(1, " grows");
        cache.reset_work();
        let _ = cache.row_at(&transcript, anchor, 80).unwrap();
        assert_eq!(cache.work().syntax_fences_considered, 0);
        assert_eq!(cache.work().syntax_source_bytes, 0);
    }

    #[test]
    fn promoting_an_already_highlighted_fence_reuses_cached_rows() {
        let mut transcript = Transcript::default();
        let (_, assistant) = transcript.append_exchange("prompt".into());
        transcript.start_message(1);
        transcript.append_message_delta(1, "before\n\n```rust\nfn main() {}\n```");
        let mut cache = TranscriptRowCache::default();
        let entry = transcript.entry(assistant).unwrap();
        let snapshot = cache.markdown_snapshot(entry, 80);
        let code_start = snapshot.output_for_source(entry.content.find("fn main").unwrap(), 0);
        let anchor = RowAnchor {
            entry_id: assistant,
            position: RowPosition::Markdown(snapshot.position_at(code_start)),
        };
        let highlighted = cache.row_at(&transcript, anchor, 80).unwrap().row;
        assert!(
            highlighted
                .spans
                .iter()
                .any(|span| span.style.syntax != crate::syntax::SyntaxClass::Plain)
        );

        transcript.append_message_delta(1, "\n\nafter");
        cache.reset_work();
        let promoted = cache.row_at(&transcript, anchor, 80).unwrap().row;

        assert_eq!(promoted, highlighted);
        assert_eq!(cache.work().cache_hits, 1);
        assert_eq!(cache.work().syntax_fences_highlighted, 1);
    }

    #[test]
    fn markdown_checkpoint_transitions_invalidate_cached_rows() {
        let mut transcript = Transcript::default();
        let (_, assistant) = transcript.append_exchange("prompt".into());
        transcript.start_message(1);
        transcript.append_message_delta(1, &"**bold** ".repeat(800));
        let anchor = RowAnchor {
            entry_id: assistant,
            position: RowPosition::Markdown(MarkdownPosition {
                source_offset: 0,
                output_offset: 0,
                block_gap_offset: None,
            }),
        };
        let mut cache = TranscriptRowCache::default();

        let parsed = cache
            .row_at(&transcript, anchor, 80)
            .unwrap()
            .row
            .plain_text();
        assert!(!parsed.contains("**bold**"));

        transcript.append_message_delta(1, &"**bold** ".repeat(400));
        let checkpointed = cache
            .row_at(&transcript, anchor, 80)
            .unwrap()
            .row
            .plain_text();
        assert!(checkpointed.contains("**bold**"));

        let authoritative = transcript.entry(assistant).unwrap().content.clone();
        transcript.complete_message(1, authoritative);
        let settled = cache
            .row_at(&transcript, anchor, 80)
            .unwrap()
            .row
            .plain_text();
        assert!(!settled.contains("**bold**"));
    }

    #[test]
    fn markdown_state_eviction_cannot_reuse_a_checkpoint_identity() {
        let mut transcript = Transcript::default();
        let (_, assistant) = transcript.append_exchange("prompt".into());
        transcript.start_message(1);
        transcript.append_message_delta(1, &"**bold** ".repeat(1_200));
        let anchor = RowAnchor {
            entry_id: assistant,
            position: RowPosition::Markdown(MarkdownPosition {
                source_offset: 0,
                output_offset: 0,
                block_gap_offset: None,
            }),
        };
        let mut cache = TranscriptRowCache::default();
        let checkpointed = cache
            .row_at(&transcript, anchor, 80)
            .unwrap()
            .row
            .plain_text();
        assert!(checkpointed.contains("**bold**"));

        let markdown_key = MarkdownKey {
            entry_id: assistant,
            layout_epoch: transcript.entry(assistant).unwrap().layout_epoch(),
        };
        let removed = cache.markdown.remove(&markdown_key).unwrap();
        cache.markdown_retained_bytes = cache
            .markdown_retained_bytes
            .saturating_sub(removed.retained_bytes);
        cache
            .markdown_order
            .retain(|candidate| candidate != &markdown_key);
        cache.reset_work();
        let rebuilt = cache
            .row_at(&transcript, anchor, 80)
            .unwrap()
            .row
            .plain_text();
        assert!(rebuilt.contains("**bold**"));
        assert_eq!(cache.work().rows_built, 1);
        assert_eq!(cache.work().cache_hits, 0);

        transcript.append_message_delta(1, "\n\n[label]: /target\n\n[linked][label]");
        let authoritative = transcript.entry(assistant).unwrap().content.clone();
        transcript.complete_message(1, authoritative);
        let settled = cache
            .row_at(&transcript, anchor, 80)
            .unwrap()
            .row
            .plain_text();

        assert!(!settled.contains("**bold**"));
    }

    #[test]
    fn blank_block_rows_keep_their_scroll_anchor_after_updates_and_resize() {
        for source in [
            "before\n\nafter",
            "before\n\n| A long table heading | B |\n| - | - |\n| body | value |\n\nafter",
            "```text\ncode\n```\n\nafter",
        ] {
            let mut transcript = Transcript::default();
            transcript.start_message(1);
            transcript.append_message_delta(1, source);
            let mut cache = TranscriptRowCache::default();
            let mut viewport = TranscriptViewport::default();
            viewport.set_geometry(&transcript, &mut cache, 80, 200);
            viewport.reduce(TranscriptViewAction::Home, &transcript, &mut cache);
            let gaps = viewport
                .visible_rows(&transcript, &mut cache)
                .into_iter()
                .filter(|row| {
                    row.kind == TranscriptRowKind::Content
                        && row.plain_text().is_empty()
                        && matches!(row.anchor.position, RowPosition::Markdown(position)
                            if position.block_gap_offset.is_some())
                })
                .map(|row| row.anchor)
                .collect::<Vec<_>>();
            assert!(!gaps.is_empty(), "{source:?}");
            transcript.append_message_delta(1, "\n\nNew response");

            for gap in gaps {
                for action in [
                    TranscriptViewAction::OutputChanged,
                    TranscriptViewAction::HistoryChanged,
                ] {
                    let mut scrolled = viewport.clone();
                    scrolled.top = Some(gap);
                    scrolled.follow_tail = false;
                    scrolled.reduce(action, &transcript, &mut cache);
                    for width in [80, 12, 80] {
                        scrolled.set_geometry(&transcript, &mut cache, width, 200);
                        let rows = scrolled.visible_rows(&transcript, &mut cache);
                        assert_eq!(rows[0].kind, TranscriptRowKind::Content);
                        assert!(rows[0].plain_text().is_empty(), "{source:?}, width {width}");
                        let RowPosition::Markdown(position) = rows[0].anchor.position else {
                            panic!("expected a Markdown gap anchor");
                        };
                        assert_eq!(
                            position.source_offset,
                            match gap.position {
                                RowPosition::Markdown(original) => original.source_offset,
                                _ => unreachable!(),
                            }
                        );
                        assert!(position.block_gap_offset.is_some());
                        assert!(!scrolled.follows_tail());
                    }
                }
            }
        }
    }

    #[test]
    fn markdown_resize_rewraps_without_reparsing_source() {
        let mut transcript = Transcript::default();
        transcript.append_exchange("prompt".into());
        transcript.complete_message(
            1,
            "# Heading\n\nUse **bold text** and `inline code` across a long line.\n\n```rust\nfn demo() {}\n```".into(),
        );
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 40, 8);
        let _ = viewport.visible_rows(&transcript, &mut cache);
        cache.reset_work();

        viewport.set_geometry(&transcript, &mut cache, 20, 8);
        let rows = viewport.visible_rows(&transcript, &mut cache);
        let work = cache.work();

        assert!(!rows.is_empty());
        assert_eq!(work.markdown_source_bytes_parsed, 0);
        assert_eq!(work.markdown_blocks_built, 0);
        assert_eq!(work.syntax_fences_considered, 0);
        assert_eq!(work.syntax_source_bytes, 0);
    }

    #[test]
    fn widening_and_promoting_a_table_invalidates_cached_rows() {
        let mut transcript = Transcript::default();
        let (_, assistant) = transcript.append_exchange("prompt".into());
        transcript.start_message(1);
        transcript.append_message_delta(1, "| A | B |\n| --- | --- |\n| x | y |\n");
        let anchor = RowAnchor {
            entry_id: assistant,
            position: RowPosition::Markdown(MarkdownPosition {
                source_offset: 0,
                output_offset: 0,
                block_gap_offset: None,
            }),
        };
        let mut cache = TranscriptRowCache::default();
        assert_eq!(
            cache
                .row_at(&transcript, anchor, 80)
                .unwrap()
                .row
                .plain_text(),
            "┌───┬───┐"
        );
        transcript.append_message_delta(1, "| longer name | z |\n\nAfter");
        let warm = cache.row_at(&transcript, anchor, 80).unwrap().row;
        let fresh = TranscriptRowCache::default()
            .row_at(&transcript, anchor, 80)
            .unwrap()
            .row;
        assert_eq!(warm, fresh);
        assert_eq!(warm.plain_text(), "┌─────────────┬───┐");
    }

    #[test]
    fn narrow_tables_wrap_without_losing_cells_or_reparsing_on_resize() {
        let source = "| Name | Count |\n| --- | ---: |\n| 界界界 | 12345 |";
        let mut transcript = Transcript::default();
        transcript.append_exchange("prompt".into());
        transcript.complete_message(1, source.into());
        let mut expected = "NameCount界界界12345".chars().collect::<Vec<_>>();
        expected.sort_unstable();
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        for width in [80, 8, 12, 80] {
            viewport.set_geometry(&transcript, &mut cache, width, 40);
            let rows = viewport.visible_rows(&transcript, &mut cache);
            let content = rows
                .iter()
                .filter(|row| {
                    row.role == TranscriptRole::Assistant && row.kind == TranscriptRowKind::Content
                })
                .map(TranscriptRow::plain_text)
                .collect::<Vec<_>>();
            assert!(
                content
                    .iter()
                    .all(|row| unicode_width::UnicodeWidthStr::width(row.as_str()) <= width)
            );
            let mut letters = content
                .concat()
                .chars()
                .filter(|ch| ch.is_alphanumeric())
                .collect::<Vec<_>>();
            letters.sort_unstable();
            assert_eq!(letters, expected);
            let mut fresh_viewport = TranscriptViewport::default();
            let mut fresh_cache = TranscriptRowCache::default();
            fresh_viewport.set_geometry(&transcript, &mut fresh_cache, width, 40);
            assert_eq!(
                rows,
                fresh_viewport.visible_rows(&transcript, &mut fresh_cache)
            );
            if width != 80 {
                assert_eq!(cache.work().markdown_source_bytes_parsed, 0);
            }
            cache.reset_work();
        }
    }

    #[test]
    fn headerless_table_detection_and_promotion_refresh_cached_literal_rows() {
        let mut transcript = Transcript::default();
        transcript.append_exchange("prompt".into());
        transcript.start_message(1);
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        for (chunk, expected) in [
            ("| read | text |\n", "| read | text |"),
            ("| write | file |\n", "│ read  │ text │"),
            ("| longer name | more |\n\nAfter", "│ read        │ text │"),
        ] {
            transcript.append_message_delta(1, chunk);
            viewport.set_geometry(&transcript, &mut cache, 40, 20);
            let warm = viewport.visible_rows(&transcript, &mut cache);
            let mut fresh_viewport = TranscriptViewport::default();
            let mut fresh_cache = TranscriptRowCache::default();
            fresh_viewport.set_geometry(&transcript, &mut fresh_cache, 40, 20);
            assert_eq!(
                warm,
                fresh_viewport.visible_rows(&transcript, &mut fresh_cache)
            );
            assert!(
                warm.iter()
                    .any(|row| row.plain_text().trim_end() == expected)
            );
        }
        cache.reset_work();
        viewport.set_geometry(&transcript, &mut cache, 8, 20);
        let narrow = viewport.visible_rows(&transcript, &mut cache);
        let text = narrow
            .iter()
            .filter(|row| {
                row.role == TranscriptRole::Assistant && row.kind == TranscriptRowKind::Content
            })
            .map(TranscriptRow::plain_text)
            .collect::<String>();
        assert_eq!(
            text.chars()
                .filter(|ch| ch.is_alphanumeric())
                .collect::<String>(),
            "readtextwritefilelongernamemoreAfter"
        );
        assert_eq!(cache.work().markdown_source_bytes_parsed, 0);
    }

    #[test]
    fn markdown_rows_style_content_and_neutralize_untrusted_terminal_text() {
        let mut transcript = Transcript::default();
        transcript.append_exchange("prompt".into());
        transcript.complete_message(
            1,
            "# Plan\n\n[`safe`](https://secret.example) **bold** <b>raw\u{1b}]52;c;owned\u{7}</b>\n\n```sh\nprintf ok\n```".into(),
        );
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 100, 20);
        let rows = viewport.visible_rows(&transcript, &mut cache);
        let text = rows
            .iter()
            .map(TranscriptRow::plain_text)
            .collect::<String>();

        assert!(text.contains("Plan"));
        assert!(text.contains("safe"));
        assert!(text.contains("printf ok"));
        assert!(!text.contains("https://secret.example"));
        assert!(
            text.chars()
                .all(|character| !terminal_control_character(character))
        );
        assert!(
            rows.iter()
                .flat_map(|row| &row.spans)
                .any(|span| matches!(span.style.block, crate::markdown::BlockStyle::Heading(1)))
        );
        assert!(
            rows.iter()
                .flat_map(|row| &row.spans)
                .any(|span| span.style.inline == crate::markdown::InlineStyle::Code)
        );
    }

    #[test]
    fn prose_wraps_at_words_without_splitting_commands() {
        let mut transcript = Transcript::default();
        transcript.append_exchange("prompt".into());
        transcript.complete_message(
            1,
            "Runs tests and long-running commands. Retrieves their output.".into(),
        );
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 30, 20);
        let lines = viewport
            .visible_rows(&transcript, &mut cache)
            .into_iter()
            .filter(|row| {
                row.role == TranscriptRole::Assistant && row.kind == TranscriptRowKind::Content
            })
            .map(|row| row.plain_text())
            .collect::<Vec<_>>();
        assert_eq!(
            lines,
            [
                "Runs tests and long-running",
                "commands. Retrieves their",
                "output."
            ]
        );
    }

    #[test]
    fn resizing_a_wrapped_code_cell_keeps_the_visible_source_row() {
        let mut transcript = Transcript::default();
        transcript.append_exchange("prompt".into());
        transcript.complete_message(1, "| path | `alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu` |\n| other | value |".into());
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 30, 30);
        let rows = viewport.visible_rows(&transcript, &mut cache);
        let anchor = rows
            .iter()
            .find(|row| row.plain_text().contains("theta"))
            .unwrap()
            .anchor;
        let restored = normalize_anchor(
            &transcript,
            &mut cache,
            anchor,
            38,
            AnchorNormalization::Geometry { previous_width: 30 },
        )
        .unwrap();
        let text = cache
            .row_at(&transcript, restored, 38)
            .unwrap()
            .row
            .plain_text();
        assert!(text.contains("theta"), "{text}");
        assert!(!text.contains("alpha"), "{text}");
    }

    #[test]
    fn markdown_parser_cache_enforces_entry_and_byte_caps() {
        let mut transcript = Transcript::default();
        let mut assistant_ids = Vec::new();
        for turn in 0..200_u64 {
            let (_, assistant) = transcript.append_exchange(format!("prompt-{turn}"));
            transcript.complete_message(
                turn,
                format!("# Answer {turn}\n\n{}", "content ".repeat(2_500)),
            );
            assistant_ids.push(assistant);
        }
        let mut cache = TranscriptRowCache::default();
        for assistant in assistant_ids {
            let entry = transcript.entry(assistant).unwrap();
            let _ = cache.markdown_snapshot(entry, 80);
        }

        assert!(cache.markdown.len() <= MARKDOWN_CACHE_MAX_ENTRIES);
        assert!(cache.markdown_retained_bytes <= MARKDOWN_CACHE_MAX_BYTES);
        assert!(cache.markdown_order.len() <= MARKDOWN_CACHE_MAX_ENTRIES);
    }

    #[test]
    fn presentation_of_huge_content_is_bounded_and_safe() {
        let mut transcript = Transcript::default();
        transcript.append_exchange("prompt".into());
        transcript.complete_message(
            1,
            format!("HEAD{}\u{1b}]0;owned\u{7}TAIL", "x".repeat(1024 * 1024)),
        );
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 80, 8);
        let rows = viewport.visible_rows(&transcript, &mut cache);

        assert!(rows.iter().any(|row| row.plain_text().contains("TAIL")));
        assert!(rows.iter().all(|row| {
            row.plain_text()
                .chars()
                .all(|character| !terminal_control_character(character))
        }));
        let work = cache.work();
        assert!(
            work.bytes_scanned <= 2 * 1024 * 1024,
            "unbroken content was repeatedly rescanned: {work:?}"
        );
    }

    #[test]
    fn tail_projection_preserves_forward_wrap_boundaries() {
        let mut transcript = Transcript::default();
        transcript.append_exchange("prompt".into());
        transcript.complete_message(1, "abc界d".into());
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 4, 1);

        let rows = viewport.visible_rows(&transcript, &mut cache);

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].plain_text(), "界d");

        transcript.complete_message(2, "abc\td".into());
        let tab_rows = viewport.visible_rows(&transcript, &mut cache);
        assert_eq!(tab_rows.len(), 1);
        assert_eq!(tab_rows[0].plain_text(), "d");
    }

    #[test]
    fn tabs_and_wide_graphemes_wrap_by_terminal_width() {
        let mut transcript = Transcript::default();
        transcript.append_exchange("a\tb👨‍👩‍👧‍👦c".into());
        let mut viewport = TranscriptViewport::default();
        let mut cache = TranscriptRowCache::default();
        viewport.set_geometry(&transcript, &mut cache, 4, 8);
        let rows = viewport.visible_rows(&transcript, &mut cache);
        let content = rows
            .iter()
            .filter(|row| row.kind == TranscriptRowKind::Content)
            .map(TranscriptRow::plain_text)
            .collect::<Vec<_>>();

        assert!(content.iter().any(|row| row == "a   "));
        assert!(
            content
                .iter()
                .all(|row| UnicodeWidthStr::width(row.as_str()) <= 4)
        );
    }

    fn normalized(
        transcript: &Transcript,
        cache: &mut TranscriptRowCache,
        entry_id: TranscriptEntryId,
        position: RowPosition,
        width: usize,
    ) -> Option<RowAnchor> {
        normalize_anchor(
            transcript,
            cache,
            RowAnchor { entry_id, position },
            width,
            AnchorNormalization::Content,
        )
    }

    fn entry_rows(
        transcript: &Transcript,
        cache: &mut TranscriptRowCache,
        entry_id: TranscriptEntryId,
        width: usize,
    ) -> Vec<RowAnchor> {
        let top = RowAnchor {
            entry_id,
            position: RowPosition::Header,
        };
        collect_rows(transcript, cache, top, width, 200)
            .into_iter()
            .map(|row| row.anchor)
            .take_while(|anchor| anchor.entry_id == entry_id)
            .collect()
    }

    #[test]
    fn stale_gap_rows_find_neighbours() {
        let mut transcript = Transcript::default();
        let prompt = transcript.append_prompt("first".into());
        finished_read(&mut transcript, "a.rs");
        let reply = transcript.complete_message(1, "done".into()).unwrap();
        let mut cache = TranscriptRowCache::default();
        let end = cache.last_anchor(&transcript, transcript.entry(reply).unwrap(), 40);
        let lead_out = RowAnchor {
            entry_id: prompt,
            position: RowPosition::UserLeadOut,
        };
        assert_eq!(
            normalized(
                &transcript,
                &mut cache,
                prompt,
                RowPosition::UserLeadOut,
                40
            ),
            Some(lead_out)
        );
        for position in [
            RowPosition::UserLeadIn,
            RowPosition::UserLeadOut,
            RowPosition::RunSummary,
        ] {
            assert_eq!(
                normalized(&transcript, &mut cache, reply, position, 40),
                Some(end),
                "{position:?}"
            );
        }

        transcript.append_prompt("second".into());
        let lead_in = RowAnchor {
            entry_id: reply,
            position: RowPosition::UserLeadIn,
        };
        let spacer = RowAnchor {
            entry_id: reply,
            position: RowPosition::Spacer,
        };
        assert_eq!(
            normalized(&transcript, &mut cache, reply, RowPosition::UserLeadIn, 40),
            Some(lead_in)
        );
        for position in [RowPosition::UserLeadOut, RowPosition::RunSummary] {
            assert_eq!(
                normalized(&transcript, &mut cache, reply, position, 40),
                Some(spacer),
                "{position:?}"
            );
        }
    }

    #[test]
    fn mid_character_offset_keeps_row() {
        let mut transcript = Transcript::default();
        let prompt = transcript.append_prompt("é".repeat(40));
        let mut cache = TranscriptRowCache::default();
        let content = entry_rows(&transcript, &mut cache, prompt, 10)
            .into_iter()
            .filter(|anchor| matches!(anchor.position, RowPosition::Content(_)))
            .collect::<Vec<_>>();
        for row in [content[0], content[2]] {
            let RowPosition::Content(start) = row.position else {
                unreachable!()
            };
            assert_eq!(
                normalized(
                    &transcript,
                    &mut cache,
                    prompt,
                    RowPosition::Content(start + 1),
                    10
                ),
                Some(row)
            );
        }
    }

    #[test]
    fn card_rows_normalize_to_themselves() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("probe".into());
        let bash = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "bash-1".into(),
            name: "bash".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({"command": "cargo test --workspace --all-features"}),
        });
        let mut done = tool_result("bash-1", "one\ntwo");
        done.name = "bash".into();
        done.exit_code = Some(0);
        transcript.observe_tool_result(done);
        let failed = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "bash-2".into(),
            name: "bash".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({"command": "false"}),
        });
        let mut failure = tool_result("bash-2", "Command exited with code 1: boom\nmore");
        failure.name = "bash".into();
        failure.exit_code = Some(1);
        failure.is_error = true;
        failure.output_has_exit_status = true;
        transcript.observe_tool_result(failure);
        let crate::reducer::BackendEvent::ToolCall(call) =
            crate::reducer::BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.call", "call_id": "edit-1", "name": "edit",
                "arguments": {"path": "a.rs", "edits": [{"oldText": "old\n", "newText": "new\n"}]}
            }))
            .unwrap()
        else {
            panic!("tool call")
        };
        let edit = transcript.observe_tool_call(call);
        let crate::reducer::BackendEvent::ToolResult(edited) =
            crate::reducer::BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.result", "message_entry_id": null, "call_id": "edit-1",
                "name": "edit", "output": "Applied 1 edit", "is_error": false
            }))
            .unwrap()
        else {
            panic!("tool result")
        };
        transcript.observe_tool_result(*edited);
        let mut cache = TranscriptRowCache::medium();
        cache.fold_mut().expand(bash);
        cache.fold_mut().expand(failed);

        // The edit stays collapsed: its diff preview shows inline. The failed
        // command closes with an exit-status footer.
        for card in [bash, failed, edit] {
            let rows = entry_rows(&transcript, &mut cache, card, 12);
            assert!(
                rows.iter()
                    .any(|anchor| matches!(anchor.position, RowPosition::Card(_))),
                "{rows:?}"
            );
            for row in rows {
                assert_eq!(
                    normalized(&transcript, &mut cache, card, row.position, 12),
                    Some(row)
                );
            }
        }
        let header = |entry_id| RowAnchor {
            entry_id,
            position: RowPosition::Header,
        };
        let action_start = RowPosition::Card(CardPosition {
            section: CardSection::Action,
            absolute_byte_offset: 0,
        });
        assert_eq!(
            normalized(&transcript, &mut cache, bash, action_start, 12),
            Some(header(bash))
        );
        // The edit card shows no metadata, so a metadata anchor resumes at its header.
        let metadata = RowPosition::Card(CardPosition {
            section: CardSection::Metadata,
            absolute_byte_offset: 0,
        });
        assert_eq!(
            normalized(&transcript, &mut cache, edit, metadata, 12),
            Some(header(edit))
        );
    }

    #[test]
    fn markdown_past_end_keeps_last_row() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("probe".into());
        let reply = transcript
            .complete_message(1, "alpha beta gamma delta epsilon zeta eta theta".into())
            .unwrap();
        let mut cache = TranscriptRowCache::default();
        let last = *entry_rows(&transcript, &mut cache, reply, 12)
            .last()
            .unwrap();
        let past = RowAnchor {
            entry_id: reply,
            position: RowPosition::Markdown(MarkdownPosition {
                source_offset: 9999,
                output_offset: 9999,
                block_gap_offset: None,
            }),
        };
        for (label, mode) in [
            (
                "geometry",
                AnchorNormalization::Geometry { previous_width: 12 },
            ),
            ("content", AnchorNormalization::Content),
        ] {
            assert_eq!(
                normalize_anchor(&transcript, &mut cache, past, 12, mode),
                Some(last),
                "{label}"
            );
        }
    }

    #[test]
    fn markdown_source_between_blocks_maps_to_nearer_block() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("probe".into());
        let source = "alpha\n\n\n\n\nbeta";
        let reply = transcript.complete_message(1, source.into()).unwrap();
        let mut cache = TranscriptRowCache::default();
        let snapshot = cache.markdown_snapshot(transcript.entry(reply).unwrap(), 80);
        let alpha_end = snapshot.output_for_source("alpha".len(), 0);
        let beta_start = snapshot.output_for_source(source.find("beta").unwrap(), 0);
        assert!(alpha_end < beta_start);

        for (source_offset, expected) in [(6, alpha_end), (9, beta_start)] {
            assert_eq!(
                snapshot.output_for_source(source_offset, 0),
                expected,
                "source offset {source_offset}"
            );
        }
    }

    #[test]
    fn grouped_cards_resume_at_header() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("explore".into());
        let [first, second] = ["a.rs", "b.rs"].map(|path| {
            let id = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: path.into(),
                name: "read".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: serde_json::json!({ "path": path }),
            });
            transcript.observe_tool_result(tool_result(path, "contents"));
            id
        });
        let header = |entry_id| RowAnchor {
            entry_id,
            position: RowPosition::Header,
        };
        let detail = RowPosition::Card(CardPosition {
            section: CardSection::Detail,
            absolute_byte_offset: 0,
        });
        let action = RowPosition::Card(CardPosition {
            section: CardSection::Action,
            absolute_byte_offset: 0,
        });
        let mut cache = TranscriptRowCache::default();
        cache.fold_mut().expand(second);
        // A collapsed group draws every member from its header.
        assert_eq!(
            normalized(&transcript, &mut cache, second, detail, 60),
            Some(header(first))
        );
        assert_eq!(
            normalized(&transcript, &mut cache, second, RowPosition::UserLeadIn, 60),
            Some(header(first))
        );

        cache.fold_mut().expand_group(first);
        cache.fold_mut().expand(first);
        assert_eq!(
            normalized(&transcript, &mut cache, first, action, 60),
            Some(card_action_anchor(first))
        );
        assert_eq!(
            normalized(&transcript, &mut cache, second, action, 60),
            Some(header(second))
        );
    }

    #[test]
    fn nested_groups_scroll_both_ways() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("inspect".into());
        let first = finished_read(&mut transcript, "a.rs");
        finished_read(&mut transcript, "b.rs");
        let mut cache = TranscriptRowCache::default();
        cache.fold_mut().set_verbosity(Verbosity::Low);
        cache.fold_mut().expand_group(first);
        let reads = walked_rows(&transcript, &mut cache);
        assert!(reads.iter().any(|row| row.contains("Read a.rs")));
        assert!(!reads.iter().any(|row| row.contains("Explored")));

        transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "check".into(),
            name: "bash".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({"command": "git status"}),
        });
        let mut result = tool_result("check", "ok");
        result.name = "bash".into();
        transcript.observe_tool_result(result);
        let second = finished_read(&mut transcript, "c.rs");
        let last = finished_read(&mut transcript, "d.rs");
        let (anchors, rows) = walked(&transcript, &mut cache);
        assert_eq!(
            rows.iter()
                .filter(|s| s.contains("Explored 2 files"))
                .count(),
            2,
            "{rows:?}"
        );
        assert_eq!(anchors.last().unwrap().entry_id, second);
        assert!(
            anchors
                .iter()
                .any(|a| a.entry_id == first && a.position == RowPosition::Subgroup)
        );
        assert!(!rows.iter().any(|s| s.contains("• Read")), "{rows:?}");

        let mut viewport = TranscriptViewport::default();
        viewport.set_geometry(&transcript, &mut cache, 40, 10);
        viewport.reveal_match(
            &transcript,
            &mut cache,
            RowAnchor {
                entry_id: last,
                position: RowPosition::Header,
            },
        );
        assert!(
            viewport.visible_rows(&transcript, &mut cache)[0]
                .plain_text()
                .contains("Read d.rs")
        );
        let rows = walked_rows(&transcript, &mut cache);
        assert!(!rows.iter().any(|s| s.contains("Read a.rs")));
        assert!(rows.iter().any(|s| s.contains("Read c.rs")));
        assert!(rows.iter().any(|s| s.contains("Read d.rs")));
        cache.fold_mut().reveal_groups(&transcript, first);
        let rows = walked_rows(&transcript, &mut cache);
        assert_eq!(
            rows.iter().filter(|s| s.contains("• Read")).count(),
            4,
            "{rows:?}"
        );
    }

    #[test]
    fn low_folds_missing_reads() {
        let mut transcript = Transcript::default();
        let mut cache = TranscriptRowCache::default();
        let missing = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "missing".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "missing.rs"}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
        });
        let mut error = tool_result("missing", "File does not exist: missing.rs");
        error.failure_code = Some("not_found".into());
        error.is_error = true;
        transcript.observe_tool_result(error);
        assert_eq!(walked_rows(&transcript, &mut cache), ["1 missing file"]);
        finished_read(&mut transcript, "actual.rs");
        assert_eq!(
            walked_rows(&transcript, &mut cache),
            ["Read 1 file · 1 missing file"]
        );
        cache.fold_mut().expand_group(missing);
        let rows = walked_rows(&transcript, &mut cache);
        assert!(
            rows.iter()
                .any(|line| line.contains("File does not exist: missing.rs")),
            "{rows:?}"
        );
    }

    fn command_exit(
        transcript: &mut Transcript,
        id: &str,
        command: &str,
        code: i64,
    ) -> TranscriptEntryId {
        let entry = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: id.into(),
            name: "bash".into(),
            arguments: serde_json::json!({"command": command}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
        });
        let mut result = tool_result(id, &format!("Command exited with code {code}"));
        result.name = "bash".into();
        result.exit_code = Some(code);
        result.output_has_exit_status = true;
        transcript.observe_tool_result(result);
        entry
    }

    #[test]
    fn completed_turn_folds_between_prompt_and_answer() {
        for starts_with_tool in [true, false] {
            let mut transcript = Transcript::default();
            let mut cache = TranscriptRowCache::default();
            transcript.append_prompt("Check this".into());
            if starts_with_tool {
                finished_read(&mut transcript, "config.toml");
            }
            let progress = transcript
                .complete_message(1, "Tracing callers".into())
                .unwrap();
            let read = finished_read(&mut transcript, "lib.rs");
            let last = finished_read(&mut transcript, "main.rs");
            transcript.complete_message(2, "Answer".into());
            assert!(walked_rows(&transcript, &mut cache).contains(&"Tracing callers".into()));
            assert!(transcript.attach_run_summary(RunTotals::finished(1000, 3)));
            let (anchors, rows) = walked(&transcript, &mut cache);
            let turn = anchors
                .iter()
                .find(|a| a.position == RowPosition::TurnActivity)
                .unwrap();
            assert!(rows.contains(&"Check this".into()) && rows.contains(&"Answer".into()));
            assert!(!rows.contains(&"Tracing callers".into()));
            assert!(rows.iter().any(|s| s.starts_with("Activity · Read ")));
            assert_eq!(rows.last().unwrap(), "1.0s");
            let mut viewport = TranscriptViewport::default();
            viewport.set_geometry(&transcript, &mut cache, 32, 8);
            viewport.reveal_match(
                &transcript,
                &mut cache,
                RowAnchor {
                    entry_id: progress,
                    position: RowPosition::Content(0),
                },
            );
            assert_eq!(
                viewport.visible_rows(&transcript, &mut cache)[0].plain_text(),
                "Tracing callers"
            );
            cache.set_turn_open(turn.entry_id, false);
            viewport.reveal_match(
                &transcript,
                &mut cache,
                card_anchor(last, CardSection::Detail),
            );
            assert!(cache.turn_open(turn.entry_id));
            assert!(cache.fold().is_group_expanded(read));
            assert!(walked_rows(&transcript, &mut cache).contains(&"contents".into()));
            transcript.append_prompt("Next turn".into());
            cache.set_turn_open(turn.entry_id, false);
            let rows = walked_rows(&transcript, &mut cache);
            assert!(rows.contains(&"Answer".into()) && rows.contains(&"Next turn".into()));
            for verbosity in [Verbosity::Medium, Verbosity::High] {
                cache.fold_mut().set_verbosity(verbosity);
                assert!(walked_rows(&transcript, &mut cache).contains(&"Tracing callers".into()));
            }
        }
    }

    #[test]
    fn completed_turn_keeps_reader_and_explicit_expansion() {
        for reading in [false, true] {
            let mut transcript = Transcript::default();
            transcript.append_prompt("check".into());
            let progress = transcript.complete_message(1, "Working".into()).unwrap();
            let first = finished_read(&mut transcript, "lib.rs");
            finished_read(&mut transcript, "main.rs");
            let mut cache = TranscriptRowCache::default();
            let mut viewport = TranscriptViewport::default();
            viewport.set_geometry(&transcript, &mut cache, 80, 6);
            if reading {
                viewport.reveal_entry(first);
            } else {
                cache.fold_mut().expand_group(first);
            }
            viewport.visible_rows(&transcript, &mut cache);
            transcript.complete_message(2, "Answer".into());
            transcript.attach_run_summary(RunTotals::finished(1000, 2));
            viewport.reduce(TranscriptViewAction::OutputChanged, &transcript, &mut cache);
            viewport.set_geometry(&transcript, &mut cache, 32, 9);
            let rows = viewport.visible_rows(&transcript, &mut cache);
            if reading {
                assert_eq!(rows[0].anchor.entry_id, first);
            }
            assert!(cache.turn_open(progress));
            assert!(walked_rows(&transcript, &mut cache).contains(&"Working".into()));
        }
    }

    #[test]
    fn completed_turn_requires_clear_success() {
        for case in [
            "failed",
            "cancelled",
            "ambiguous",
            "approval",
            "denied",
            "background",
            "running",
            "failure",
            "card",
            "no prompt",
            "rerun",
        ] {
            let mut transcript = Transcript::default();
            transcript.set_tool_cwd("/project");
            if case != "no prompt" {
                transcript.append_prompt("check".into());
            }
            if case == "ambiguous" {
                transcript.complete_message(0, "Earlier answer".into());
            }
            transcript.complete_message(1, "Inspecting".into());
            finished_read(&mut transcript, "a.rs");
            match case {
                "background" => {
                    start_background(&mut transcript, "npm run dev");
                }
                "approval" | "denied" | "running" => {
                    let call = crate::tool_cards::ToolCallInput {
                        call_id: "test".into(),
                        name: "bash".into(),
                        arguments: serde_json::json!({"command":"cargo test"}),
                        detail_source: crate::tool_detail::ToolDetailSource::None,
                    };
                    if case == "running" {
                        transcript.observe_tool_call(call);
                    } else {
                        transcript.observe_approval_requested(call);
                        if case == "denied" {
                            transcript.observe_approval_resolved("test", false, None);
                        }
                    }
                }
                "failure" | "rerun" => {
                    command_exit(&mut transcript, "a", "cargo test", 101);
                    transcript.complete_message(2, "Retrying".into());
                    command_exit(
                        &mut transcript,
                        "b",
                        if case == "failure" {
                            "cargo test other"
                        } else {
                            "cargo test"
                        },
                        0,
                    );
                }
                _ => {}
            }
            if case != "card" {
                transcript.complete_message(3, "Answer".into());
            }
            let mut totals = RunTotals::finished(1000, 3);
            if matches!(case, "cancelled" | "failed") {
                totals.outcome = case.into();
            }
            transcript.attach_run_summary(totals);
            let mut cache = TranscriptRowCache::default();
            let (anchors, rows) = walked(&transcript, &mut cache);
            let turn = anchors
                .iter()
                .find(|a| a.position == RowPosition::TurnActivity);
            assert_eq!(turn.is_some(), case == "rerun", "{case} {rows:?}");
            if let Some(turn) = turn {
                assert!(
                    rows.iter()
                        .any(|s| s.starts_with("1 passed on rerun · Ran 2 commands")),
                    "{rows:?}"
                );
                cache.set_turn_open(turn.entry_id, true);
                let opened = walked_rows(&transcript, &mut cache);
                assert!(opened.iter().any(|s| s.contains("exit 101")), "{opened:?}");
            } else {
                assert!(rows.contains(&"Inspecting".into()), "{case} {rows:?}");
            }
        }
    }

    #[test]
    fn completed_turn_reopens_history_only_with_summary() {
        use serde_json::json;
        let mut messages = [
            json!({"entry_id":"p","role":"user","content":"Question","content_truncated":false,"tool_calls":[]}),
            json!({"entry_id":"a","role":"assistant","content":"Inspecting","content_truncated":false,
                "tool_calls":[{"name":"read","call_id":"r","arguments":{"path":"a.rs"},"arguments_truncated":false}]}),
            json!({"entry_id":"r","role":"tool","tool_name":"read","tool_call_id":"r","content":"body","content_truncated":false,"tool_calls":[],"tool_result":{"status":"done"}}),
            json!({"entry_id":"b","role":"assistant","content":"Answer","content_truncated":false,"tool_calls":[]}),
        ];
        for complete in [false, true] {
            if complete {
                messages[3]["run_completed"] =
                    json!({"outcome":"completed","duration_ms":1200,"tool_calls":1});
            }
            let t = crate::history::project_rpc_messages(&messages).unwrap();
            let (anchors, rows) = walked(&t, &mut TranscriptRowCache::default());
            assert_eq!(
                anchors
                    .iter()
                    .any(|a| a.position == RowPosition::TurnActivity),
                complete,
                "{rows:?}"
            );
            assert!(rows.contains(&"Answer".into()));
        }
        for (answer, truncated, failed_search) in [
            ("Answer", false, true),
            ("", false, false),
            ("", true, false),
            ("Partial", true, false),
        ] {
            messages[3]["content"] = json!(answer);
            messages[3]["content_truncated"] = json!(truncated);
            messages[1]["web_searches"] = if failed_search {
                json!([{"query":"docs","error":"timeout"}])
            } else {
                json!([])
            };
            let t = crate::history::project_rpc_messages(&messages).unwrap();
            let rows = walked_rows(&t, &mut TranscriptRowCache::default());
            assert!(rows.contains(&"Inspecting".into()), "{rows:?}");
        }
    }

    #[test]
    fn low_folds_confirmed_retries() {
        let mut transcript = Transcript::default();
        let mut cache = TranscriptRowCache::default();
        let first = command_exit(&mut transcript, "a", "cargo test", 101);
        command_exit(&mut transcript, "b", "cargo test", 101);
        let failures = walked_rows(&transcript, &mut cache);
        assert_eq!(failures.iter().filter(|s| s.starts_with('◦')).count(), 2);
        tool_only_reply(&mut transcript, 1);
        command_exit(&mut transcript, "c", "cargo test", 0);
        finished_read(&mut transcript, "log");
        let rows = walked_rows(&transcript, &mut cache);
        assert_eq!(
            rows,
            ["✓ Passed after 2 retries · cargo test", "• Read log"]
        );
        cache.fold_mut().expand_group(first);
        let rows = walked_rows(&transcript, &mut cache);
        assert_eq!(rows.iter().filter(|s| s.starts_with('◦')).count(), 2);
        assert!(rows.iter().any(|s| s.starts_with("✓ Ran cargo test")));
        for verbosity in [Verbosity::Medium, Verbosity::High] {
            cache.fold_mut().set_verbosity(verbosity);
            let rows = walked_rows(&transcript, &mut cache);
            assert_eq!(rows.iter().filter(|s| s.starts_with('◦')).count(), 2);
        }
    }

    #[test]
    fn unrelated_success_keeps_failure() {
        let long = "x".repeat(200);
        for (before, after) in [
            ("cargo test a", "cargo test b"),
            ("echo 'a  b'", "echo 'a b'"),
            (&format!("echo {long}a"), &format!("echo {long}b")),
            ("rg word | false", "rg word"),
        ] {
            let mut transcript = Transcript::default();
            command_exit(&mut transcript, "a", before, 1);
            command_exit(&mut transcript, "b", after, 0);
            let rows = walked_rows(&transcript, &mut TranscriptRowCache::default());
            assert!(
                rows[0].starts_with('✗') || rows[0].starts_with('◦'),
                "{rows:?}"
            );
            assert!(!rows[0].starts_with('✓'), "{rows:?}");
        }
    }

    #[test]
    fn warnings_and_empty_searches_are_not_successful_retries() {
        for (cmd, first, second) in [
            ("grep 'x' f", Some("No matches"), None),
            ("pytest | tail", None, Some("Check pipeline")),
        ] {
            let mut t = Transcript::default();
            for (id, code, label) in [("a", 1, first), ("b", 0, second)] {
                t.observe_tool_call(crate::tool_cards::ToolCallInput {
                    call_id: id.into(),
                    name: "bash".into(),
                    detail_source: crate::tool_detail::ToolDetailSource::None,
                    arguments: serde_json::json!({"command":cmd}),
                });
                let mut done = tool_result(id, "retained output");
                done.name = "bash".into();
                done.exit_code = Some(code);
                done.output_has_exit_status = true;
                done.summary = label.map(str::to_owned);
                t.observe_tool_result(done);
            }
            let entries = t.entries();
            assert!(!groups::retry_follows(&entries[0], &entries[1]));
            if second.is_some() {
                for mode in [Verbosity::Low, Verbosity::Medium] {
                    assert!(card_group_key(&t, None, &entries[1], mode).is_none());
                }
            }
        }
    }

    #[test]
    fn low_groups_empty_searches() {
        let mut transcript = Transcript::default();
        let search = command_exit(&mut transcript, "a", "rg -n needle src", 1);
        finished_read(&mut transcript, "lib.rs");
        let mut cache = TranscriptRowCache::default();
        assert_eq!(
            walked_rows(&transcript, &mut cache),
            ["Read 1 file · 1 empty search"]
        );
        cache.fold_mut().expand_group(search);
        let rows = walked_rows(&transcript, &mut cache);
        assert!(
            rows.iter()
                .any(|s| s.contains("rg -n needle src") && s.contains("exit 1")),
            "{rows:?}"
        );
    }

    #[test]
    fn history_preserves_retry_details() {
        use serde_json::json;

        let history = |cwd: &str, clipped: bool| {
            let mut messages = Vec::new();
            for (id, command, folder, exit, output) in [
                ("one", "make", "src", 2, "build failed"),
                ("two", "make", cwd, 0, "built"),
                ("three", "rg needle", "src", 1, "permission error"),
            ] {
                messages.push(json!({
                    "entry_id": format!("{id}-call"), "role": "assistant",
                    "content": "", "content_truncated": false,
                    "tool_calls": [{"name":"bash", "call_id":id,
                        "arguments":{"command":command, "cwd":folder},
                        "arguments_truncated": clipped && id == "two"}]
                }));
                messages.push(json!({
                    "entry_id":id, "role":"tool", "tool_name":"bash", "tool_call_id":id,
                    "content":format!("Command exited with code {exit}\n{output}"),
                    "content_truncated":false, "tool_calls":[],
                    "tool_result":{"status": if exit == 0 {"done"} else {"error"},
                        "exit_code":exit, "output_has_exit_status":true}
                }));
            }
            crate::history::project_rpc_messages(&messages).unwrap()
        };
        let transcript = history("src", false);
        let mut cache = TranscriptRowCache::default();
        let rows = rows_of(&transcript, &mut cache);
        assert_eq!(
            rows[0].plain_text(),
            "• Exit 0 after 1 retry · (cwd: src) make"
        );
        assert!(
            rows.iter()
                .any(|row| row.plain_text() == "permission error")
        );
        cache.fold_mut().expand_group(rows[0].anchor.entry_id);
        assert!(
            walked_rows(&transcript, &mut cache)
                .iter()
                .any(|text| text == "build failed")
        );
        for transcript in [history("tests", false), history("src", true)] {
            let rows = walked_rows(&transcript, &mut TranscriptRowCache::default());
            assert!(rows.iter().any(|line| line == "build failed"), "{rows:?}");
        }
    }

    #[test]
    fn restored_misses_keep_denials_visible() {
        use serde_json::json;

        let mut messages = Vec::new();
        for (id, status, output) in [
            (
                "one",
                "error",
                "File does not exist: lib.rs\nRecovery: Check the path with find or ls, then retry.",
            ),
            ("two", "denied", "denied"),
            ("three", "error", "File does not exist: unexpected error"),
        ] {
            messages.push(json!({
                "entry_id": format!("{id}-call"), "role":"assistant", "content":"",
                "content_truncated":false, "tool_calls":[{"name":"read", "call_id":id, "arguments":{"path":"lib.rs"}}]
            }));
            messages.push(json!({
                "entry_id":id, "role":"tool", "tool_name":"read", "tool_call_id":id,
                "content":output, "content_truncated":false, "tool_calls":[],
                "is_error":true, "tool_result":{"status":status}
            }));
        }
        let transcript = crate::history::project_rpc_messages(&messages).unwrap();
        let rows = walked_rows(&transcript, &mut TranscriptRowCache::default());
        assert_eq!(rows[0], "1 missing file");
        assert!(rows.iter().any(|line| line.starts_with('⊘')), "{rows:?}");
        assert!(rows.iter().any(|line| line.starts_with('✗')), "{rows:?}");
    }

    #[test]
    fn coalesced_poll_breaks_retry() {
        let mut transcript = Transcript::default();
        let process = process_cards(&mut transcript, &[("running", None)])[0];
        command_exit(&mut transcript, "fail", "cargo test", 1);
        let poll = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "poll-again".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"operation":"poll", "process_id":"process-0"}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
        });
        assert_eq!(poll, process);
        command_exit(&mut transcript, "pass", "cargo test", 0);
        let rows = walked_rows(&transcript, &mut TranscriptRowCache::default());
        assert!(
            rows.iter().any(|line| line.starts_with("◦ Ran cargo test")),
            "{rows:?}"
        );
    }

    #[test]
    fn retries_respect_turn_boundaries() {
        let mut transcript = Transcript::default();
        command_exit(&mut transcript, "a", "cargo test", 101);
        assert!(transcript.attach_run_summary(RunTotals::finished(1000, 1)));
        command_exit(&mut transcript, "b", "cargo test", 0);
        command_exit(&mut transcript, "c", "cargo test", 101);
        transcript.complete_message(1, "Checking the setup.".into());
        command_exit(&mut transcript, "d", "cargo test", 0);
        let rows = walked_rows(&transcript, &mut TranscriptRowCache::default());
        assert_eq!(
            rows.iter().filter(|s| s.starts_with('◦')).count(),
            2,
            "{rows:?}"
        );
        assert_eq!(
            rows.iter().filter(|s| s.starts_with('✓')).count(),
            2,
            "{rows:?}"
        );
    }

    #[test]
    fn scoped_checks_fold_when_wider_check_passes_and_keep_real_errors_red() {
        let mut transcript = Transcript::default();
        let mut cache = TranscriptRowCache::default();
        command_exit(&mut transcript, "c1", "ty check src/data", 1);
        command_exit(&mut transcript, "c2", "ty check src", 0);
        let rows = walked_rows(&transcript, &mut cache);
        assert_eq!(rows, ["✓ Passed · 1 earlier check resolved · ty check src"]);

        let fail_with_diag = |t: &mut Transcript, id: &str, cmd: &str, diag: &str| {
            let entry_id = t.observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: id.into(),
                name: "bash".into(),
                arguments: serde_json::json!({"command": cmd}),
                detail_source: crate::tool_detail::ToolDetailSource::None,
            });
            let mut res = tool_result(id, &format!("Command exited with code 1\n{diag}"));
            res.name = "bash".into();
            res.exit_code = Some(1);
            res.output_has_exit_status = true;
            t.observe_tool_result(res);
            entry_id
        };

        // Edit-check-fix cycle in the same turn dims superseded failures and folds once green.
        let mut cycle = Transcript::default();
        let mut cycle_cache = TranscriptRowCache::default();
        let first_fail = fail_with_diag(
            &mut cycle,
            "f1",
            "ty check src/data",
            "provider.py:97: error[no-matching-overload]",
        );
        cycle.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "e1".into(),
            name: "edit".into(),
            arguments: serde_json::json!({
                "path": "src/data/provider.py",
                "edits": [{"oldText": "a", "newText": "b"}]
            }),
            detail_source: crate::tool_detail::ToolDetailSource::None,
        });
        let mut edit_done = tool_result("e1", "ok");
        edit_done.name = "edit".into();
        cycle.observe_tool_result(edit_done);
        let second_fail = fail_with_diag(
            &mut cycle,
            "f2",
            "ty check src/data",
            "provider.py:87: error[no-matching-overload]",
        );

        // Before the passing run: first failure is superseded (dimmed, no peek), second is active.
        let first_rows = card_rows(&cycle, &mut cycle_cache, first_fail, 100);
        assert_eq!(first_rows.len(), 1);
        assert_eq!(
            first_rows[0].tone,
            TranscriptRowTone::Action(ActionFamily::Verification, ActionMark::CheckSuperseded)
        );
        let second_rows = card_rows(&cycle, &mut cycle_cache, second_fail, 100);
        assert_eq!(second_rows.len(), 2, "active check should show muted peek");
        assert_eq!(
            second_rows[0].tone,
            TranscriptRowTone::Action(ActionFamily::Verification, ActionMark::CheckFailed)
        );
        assert_eq!(second_rows[1].tone, TranscriptRowTone::Muted);

        // Once the wider check passes, earlier checks fold into Low Activity and annotate in Medium.
        let passed = command_exit(&mut cycle, "p1", "ty check src", 0);
        let low_rows = walked_rows(&cycle, &mut cycle_cache);
        assert!(
            low_rows
                .iter()
                .all(|row| !row.starts_with('✗') && !row.starts_with('◦')),
            "{low_rows:?}"
        );
        cycle_cache.fold_mut().set_verbosity(Verbosity::Medium);
        let medium_passed = card_rows(&cycle, &mut cycle_cache, passed, 120);
        assert!(
            medium_passed[0]
                .plain_text()
                .contains("2 earlier checks resolved"),
            "{:?}",
            medium_passed[0].plain_text()
        );
        // Non-check command failures still keep Failed (`✗`) tone and Error peek.
        let real_fail = fail_with_diag(&mut cycle, "bad", "python run.py", "RuntimeError: boom");
        let bad_rows = card_rows(&cycle, &mut cycle_cache, real_fail, 100);
        assert_eq!(
            bad_rows[0].tone,
            TranscriptRowTone::Action(ActionFamily::Execution, ActionMark::Failed)
        );
        assert_eq!(bad_rows[1].tone, TranscriptRowTone::Error);

        // Undercount check: narrower pass between failure and matching pass does not hide count.
        let mut nested = Transcript::default();
        command_exit(&mut nested, "u1", "ty check src/data", 1);
        command_exit(&mut nested, "u2", "ty check src/data/sub", 0);
        let u3 = command_exit(&mut nested, "u3", "ty check src/data", 0);
        assert_eq!(
            check_context(&nested, nested.entry(u3).unwrap()),
            CheckContext::ResolvedEarlier(1)
        );

        // Double-count check: an already-resolved failure is not recounted by a later pass.
        let mut double = Transcript::default();
        command_exit(&mut double, "d1", "ty check src/data", 1);
        command_exit(&mut double, "d2", "ty check src", 0);
        command_exit(&mut double, "d3", "ty check src/data", 1);
        let d4 = command_exit(&mut double, "d4", "ty check src/data", 0);
        assert_eq!(
            check_context(&double, double.entry(d4).unwrap()),
            CheckContext::ResolvedEarlier(1)
        );
    }

    #[test]
    fn low_activity_respects_conversation_boundaries() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("inspect".into());
        finished_read(&mut transcript, "first.rs");
        tool_only_reply(&mut transcript, 1);
        finished_read(&mut transcript, "second.rs");
        transcript.complete_message(2, "Checking the tests.".into());
        finished_read(&mut transcript, "tests.rs");
        finished_read(&mut transcript, "lib.rs");
        transcript.append_prompt("check the build too".into());
        finished_read(&mut transcript, "build.rs");
        finished_read(&mut transcript, "Cargo.toml");

        let mut cache = TranscriptRowCache::default();
        cache.fold_mut().set_verbosity(Verbosity::Low);
        let rows = walked_rows(&transcript, &mut cache);
        let conversation: Vec<_> = rows
            .iter()
            .map(String::as_str)
            .filter(|text| !matches!(*text, "" | "✦ Wisp"))
            .collect();
        assert_eq!(
            conversation,
            [
                "inspect",
                "Read 2 files",
                "Checking the tests.",
                "Read 2 files",
                "check the build too",
                "Read 2 files",
            ]
        );
    }

    #[test]
    fn low_counts_distinct_targets_as_activity_grows() {
        let mut transcript = Transcript::default();
        let mut cache = TranscriptRowCache::default();
        for (id, name) in [
            ("a", "write"),
            ("b", "edit"),
            ("c", "edit"),
            ("d", "read"),
            ("e", "read"),
        ] {
            transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: id.into(),
                name: name.into(),
                arguments: serde_json::json!({"path":"same.rs"}),
                detail_source: crate::tool_detail::ToolDetailSource::None,
            });
            let mut result = tool_result(id, "ok");
            result.name = name.into();
            result.created = name == "write";
            transcript.observe_tool_result(result);
            let rows = walked_rows(&transcript, &mut cache);
            assert_eq!(rows.len(), 1);
            if name == "read" {
                assert_eq!(rows, ["Edited 1 file · Read 1 file"]);
            }
        }
    }

    #[test]
    fn mixed_writes_keep_accurate_headers() {
        let mut transcript = Transcript::default();
        for (path, created) in [("a.rs", true), ("b.rs", false)] {
            transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: path.into(),
                name: "write".into(),
                arguments: serde_json::json!({"path":path}),
                detail_source: crate::tool_detail::ToolDetailSource::None,
            });
            let mut result = tool_result(path, "ok");
            result.name = "write".into();
            result.created = created;
            transcript.observe_tool_result(result);
        }
        let mut cache = TranscriptRowCache::medium();
        assert_eq!(
            walked_rows(&transcript, &mut cache),
            ["• Wrote 2 files · a.rs, b.rs"]
        );
        cache.fold_mut().set_verbosity(Verbosity::Low);
        assert_eq!(walked_rows(&transcript, &mut cache), ["Wrote 2 files"]);
    }

    fn start_background(transcript: &mut Transcript, command: &str) -> TranscriptEntryId {
        let start = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "start".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"operation":"start","command":command}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
        });
        let mut result = tool_result("start", "");
        result.name = "bash".into();
        result.process_id = Some(crate::tool_cards::bounded_identity("proc"));
        result.process_state = Some("running".into());
        transcript.observe_tool_result(result);
        start
    }

    #[test]
    fn checks_refresh_summary_after_background_exit() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("Verify".into());
        start_background(&mut transcript, "cargo test");
        transcript.complete_message(1, "Launched".into());
        transcript.attach_run_summary(RunTotals::finished(1000, 1));
        let mut cache = TranscriptRowCache::default();
        let summary = |cache: &mut TranscriptRowCache, transcript: &Transcript| {
            let rows = rows_of(transcript, cache);
            row_text(&rows).join(" ")
        };
        assert!(summary(&mut cache, &transcript).contains("0/1 check passed"));
        transcript.observe_process_ended(
            "proc",
            "cargo test",
            ProcessDisplayState::Completed,
            Some(0),
            2000,
        );
        assert!(summary(&mut cache, &transcript).contains("1/1 check passed"));
    }

    #[test]
    fn background_launch_and_exit_count_once_each() {
        let mut transcript = Transcript::default();
        finished_read(&mut transcript, "tests.rs");
        start_background(&mut transcript, "uv run pytest -q");
        let mut cache = TranscriptRowCache::default();
        let launched = rows_of(&transcript, &mut cache);
        assert!(
            row_text(&launched) == ["Read 1 file · Started 1 shell"],
            "{:?}",
            row_text(&launched)
        );
        let poll = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "poll".into(),
            name: "bash".into(),
            arguments: crate::tool_cards::bounded_tool_arguments(
                "bash",
                &serde_json::json!({"operation": "poll", "process_id": "proc"}),
            ),
            detail_source: crate::tool_detail::ToolDetailSource::None,
        });
        let exit = transcript
            .observe_process_ended(
                "proc",
                "uv run pytest -q",
                ProcessDisplayState::Completed,
                Some(0),
                5000,
            )
            .unwrap();
        assert_eq!(exit, poll);
        finished_read(&mut transcript, "results.txt");
        let rows = rows_of(&transcript, &mut cache);
        assert!(
            row_text(&rows) == ["Read 2 files · Finished 1 shell · Started 1 shell"],
            "{:?}",
            row_text(&rows)
        );
    }

    #[test]
    fn restored_exits_stay_visible() {
        use serde_json::json;

        let mut transcript = crate::history::project_rpc_messages(&[
            json!({
                "entry_id": "a", "role": "assistant", "content": "", "content_truncated": false,
                "tool_calls": [{
                    "name": "bash", "call_id": "poll",
                    "arguments": {"operation": "poll", "process_id": "proc"}
                }]
            }),
            json!({
                "entry_id": "b", "role": "tool", "tool_name": "bash", "tool_call_id": "poll",
                "content": "Process proc completed with exit code 0", "content_truncated": false,
                "tool_calls": [], "tool_result": {"status": "done"}
            }),
        ])
        .unwrap();
        finished_read(&mut transcript, "results.txt");
        let rows = rows_of(&transcript, &mut TranscriptRowCache::default());
        assert!(
            rows.iter()
                .any(|row| row.plain_text().contains("Background command · exit 0")),
            "{:?}",
            row_text(&rows)
        );
    }

    #[test]
    fn checks_require_confirmed_exits() {
        let mut transcript = Transcript::default();
        let mut cache = TranscriptRowCache::medium();
        for (id, command, exit, header) in [
            ("test", "cargo test", Some(0), "✓ Ran cargo test"),
            ("lint", "cargo clippy", Some(0), "✓ Ran 2 commands"),
            ("unknown", "cargo test", None, "• Ran 3 commands"),
            ("build", "cargo build", Some(0), "• Ran 4 commands"),
            ("fix", "cargo fmt", Some(0), "• Ran 5 commands"),
        ] {
            transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
                call_id: id.into(),
                name: "bash".into(),
                arguments: serde_json::json!({"command":command}),
                detail_source: crate::tool_detail::ToolDetailSource::None,
            });
            let mut result = tool_result(id, "ok");
            result.name = "bash".into();
            result.exit_code = exit;
            result.output_has_exit_status = exit.is_some();
            transcript.observe_tool_result(result);
            let rows = rows_of(&transcript, &mut cache);
            assert!(rows[0].plain_text().starts_with(header), "{rows:?}");
        }
        cache.fold_mut().set_verbosity(Verbosity::Low);
        assert_eq!(
            walked_rows(&transcript, &mut cache),
            ["Ran 2 commands", "• Ran cargo test", "Ran 2 commands"]
        );
        cache.fold_mut().expand_group(transcript.entries()[0].id);
        cache.fold_mut().expand_group(transcript.entries()[3].id);
        let actions = rows_of(&transcript, &mut cache)
            .into_iter()
            .filter(|row| row.kind == TranscriptRowKind::CardAction)
            .map(|row| row.plain_text())
            .collect::<Vec<_>>();
        assert_eq!(
            actions,
            [
                "✓ Ran cargo test",
                "✓ Ran cargo clippy",
                "• Ran cargo test",
                "• Ran cargo build",
                "• Ran cargo fmt",
            ]
        );
    }

    #[test]
    fn activity_counts_recognized_actions() {
        use serde_json::json;

        for (calls, expected) in [
            (
                vec![
                    ("tool_search", json!({"query":""})),
                    ("mcp_search", json!({"query":"docs"})),
                    ("tool_describe", json!({"name":"read"})),
                    ("mcp__linear__list_issues", json!({"query":"open"})),
                    (
                        "mcp__exa__web_fetch_exa",
                        json!({"url":"https://example.org"}),
                    ),
                ],
                vec!["2 searches · 2 reads · 1 listing"],
            ),
            (
                vec![
                    ("bash", json!({"command":"cargo test && cargo clippy"})),
                    ("bash", json!({"command":"git diff --check"})),
                    ("bash", json!({"command":"cargo build"})),
                    ("bash", json!({"command":"uv run ruff check --fix"})),
                    ("bash", json!({"command":"cargo test && deploy"})),
                ],
                vec![
                    "• Ran cargo test && cargo clippy",
                    "• Ran git diff --check",
                    "Ran 3 commands",
                ],
            ),
            (
                vec![
                    ("skill", json!({"name":"dev"})),
                    ("skill", json!({"name":"dev","resource":"test.md"})),
                    ("mcp__playwright__browser_click", json!({"ref":"e1"})),
                    ("browser_screenshot", json!({})),
                ],
                vec!["1 read · 2 browser actions · Loaded 1 skill"],
            ),
            (
                vec![
                    ("propose_mcp_server", json!({"name":"docs"})),
                    ("mcp__custom__get_issue", json!({})),
                    ("get_extension_data", json!({})),
                ],
                vec!["1 proposal · 1 MCP call · 1 other tool"],
            ),
        ] {
            let mut transcript = Transcript::default();
            for (index, (name, arguments)) in calls.into_iter().enumerate() {
                let id = index.to_string();
                transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
                    call_id: id.clone(),
                    name: name.into(),
                    arguments,
                    detail_source: crate::tool_detail::ToolDetailSource::None,
                });
                let mut result = tool_result(&id, "ok");
                result.name = name.into();
                transcript.observe_tool_result(result);
            }
            let mut cache = TranscriptRowCache::default();
            assert_eq!(row_text(&rows_of(&transcript, &mut cache)), expected);
        }
    }

    #[test]
    fn low_activity_keeps_decisions_visible() {
        let mut transcript = Transcript::default();
        start_background(&mut transcript, "echo ok");
        transcript.append_prompt("inspect".into());
        let exit = transcript
            .observe_process_ended(
                "proc",
                "echo ok",
                ProcessDisplayState::Completed,
                Some(0),
                10,
            )
            .unwrap();
        finished_read(&mut transcript, "lib.rs");
        let pending = transcript.observe_approval_requested(crate::tool_cards::ToolCallInput {
            call_id: "check".into(),
            name: "bash".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({"command": "cargo test"}),
        });
        let mut cache = TranscriptRowCache::default();
        cache.fold_mut().set_verbosity(Verbosity::Low);
        for status in ["awaiting approval", "denied"] {
            let rows = rows_of(&transcript, &mut cache);
            assert!(rows.iter().any(|row| row.anchor.entry_id == exit
                && row.plain_text() == "Read 1 file · Finished 1 shell"));
            assert!(
                rows.iter().any(|row| row.anchor.entry_id == pending
                    && row.kind == TranscriptRowKind::CardAction
                    && row.plain_text().contains(status)),
                "{:?}",
                row_text(&rows)
            );
            if status == "awaiting approval" {
                transcript.observe_approval_resolved("check", false, None);
            }
        }
    }

    #[test]
    fn low_folds_edits_and_passed_checks_but_keeps_failures_visible() {
        use crate::tool_cards::{ToolCallInput, ToolResultInput};
        use crate::tool_detail::{EditDetailHunk, EditDetailSource, ToolDetailSource};

        let mut transcript = Transcript::default();
        transcript.append_prompt("fix retry".into());
        transcript.begin_message(1);
        transcript.append_thinking_delta(1, "Checking transport.rs before editing");
        transcript.complete_message(1, String::new());

        let read_id = transcript.observe_tool_call(ToolCallInput {
            call_id: "call-read".into(),
            name: "read".into(),
            detail_source: ToolDetailSource::None,
            arguments: serde_json::json!({ "path": "src/lib.rs" }),
        });
        transcript.observe_tool_result(tool_result("call-read", "fn main() {}"));

        let edit_id = transcript.observe_tool_call(ToolCallInput {
            call_id: "call-edit".into(),
            name: "edit".into(),
            detail_source: ToolDetailSource::Edit(EditDetailSource {
                path: "src/lib.rs".into(),
                hunks: vec![EditDetailHunk {
                    old_text: "old_a\nold_b\nold_c\nold_d".into(),
                    new_text: "new_a\nnew_b\nnew_c\nnew_d".into(),
                }],
            }),
            arguments: serde_json::json!({ "path": "src/lib.rs" }),
        });
        let mut edit_res = tool_result("call-edit", "updated");
        edit_res.name = "edit".into();
        transcript.observe_tool_result(edit_res);

        let pass_bash = transcript.observe_tool_call(ToolCallInput {
            call_id: "call-pass".into(),
            name: "bash".into(),
            detail_source: ToolDetailSource::None,
            arguments: serde_json::json!({ "command": "cargo check" }),
        });
        let mut pass_res = tool_result("call-pass", "Finished ok");
        pass_res.name = "bash".into();
        pass_res.exit_code = Some(0);
        pass_res.output_has_exit_status = true;
        transcript.observe_tool_result(pass_res);

        let fail_bash = transcript.observe_tool_call(ToolCallInput {
            call_id: "call-fail".into(),
            name: "bash".into(),
            detail_source: ToolDetailSource::None,
            arguments: serde_json::json!({ "command": "cargo test" }),
        });
        let mut fail_res = ToolResultInput {
            call_id: "call-fail".into(),
            name: "bash".into(),
            output: "running 1 test\nassertion failed: expected 1".into(),
            is_error: true,
            exit_code: Some(101),
            ..tool_result("call-fail", "")
        };
        fail_res.output = "running 1 test\nassertion failed: expected 1".into();
        transcript.observe_tool_result(fail_res);

        transcript.complete_message(2, "Fixed it.".into());
        assert!(transcript.attach_run_summary(RunTotals {
            outcome: "completed".into(),
            duration_ms: Some(12_000),
            tool_calls: 4,
            output_tokens: Some(300),
            model_ms: Some(5_000),
            mode: Some("build".into()),
            model: Some("claude-sonnet-4".into()),
            effort: Some("high".into()),
        }));

        // Live thinking stays visible even under Low until the reply finishes.
        let mut live = Transcript::default();
        live.append_prompt("think".into());
        live.begin_message(1);
        live.append_thinking_delta(1, "Still reasoning live");
        let mut live_cache = TranscriptRowCache::default();
        live_cache.fold_mut().set_verbosity(Verbosity::Low);
        let mut live_vp = TranscriptViewport::default();
        live_vp.set_geometry(&live, &mut live_cache, 80, 40);
        let live_rows = live_vp.visible_rows(&live, &mut live_cache);
        assert!(
            live_rows
                .iter()
                .any(|row| row.kind == TranscriptRowKind::Thought),
            "live thinking must stay visible in low verbosity"
        );

        let mut cache = TranscriptRowCache::default();
        cache.fold_mut().set_verbosity(Verbosity::Low);
        let mut viewport = TranscriptViewport::default();
        viewport.set_geometry(&transcript, &mut cache, 100, 100);
        let rows = viewport.visible_rows(&transcript, &mut cache);
        let texts = row_text(&rows);

        assert!(
            !rows
                .iter()
                .any(|row| row.kind == TranscriptRowKind::Thought),
            "completed thought should be hidden in low verbosity: {texts:?}"
        );
        let actions: Vec<_> = rows
            .iter()
            .filter(|row| row.kind == TranscriptRowKind::CardAction)
            .map(|row| row.anchor.entry_id)
            .collect();
        assert_eq!(actions, [fail_bash]);
        assert!(
            texts
                .iter()
                .any(|s| s == "Edited 1 file · Ran 1 command · Read 1 file"),
            "{texts:?}"
        );
        assert!(!texts.iter().any(|s| s.contains("Edited src/lib.rs")));
        cache.fold_mut().expand_group(read_id);
        let rows = viewport.visible_rows(&transcript, &mut cache);
        let texts = row_text(&rows);
        let actions: Vec<_> = rows
            .iter()
            .filter(|row| row.kind == TranscriptRowKind::CardAction)
            .map(|row| row.anchor.entry_id)
            .collect();
        assert_eq!(actions, [read_id, edit_id, pass_bash, fail_bash]);
        assert!(
            texts
                .iter()
                .any(|s| s.contains("Edited src/lib.rs") && s.ends_with("+4 -4"))
        );
        assert!(
            texts.iter().any(|s| s.contains("✓ Ran cargo check")),
            "{texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|line| line.contains("assertion failed: expected 1")),
            "failed bash ErrorPeek must stay visible in low verbosity: {texts:?}"
        );
        assert!(
            !texts.iter().any(|line| line.contains("new_a")),
            "inline diff hunks should be omitted in low verbosity: {texts:?}"
        );
        let summary = rows
            .iter()
            .find(|row| row.kind == TranscriptRowKind::RunSummary)
            .unwrap()
            .plain_text();
        assert!(!summary.contains("Build"), "{summary:?}");
        assert!(!summary.contains("tok/s"), "{summary:?}");
        assert!(summary.contains("12s"), "{summary:?}");
        assert_eq!(summary, "+4 −4 in 1 file · 1/2 checks passed · 12s");
        cache.fold_mut().set_verbosity(Verbosity::Medium);
        let rows = viewport.visible_rows(&transcript, &mut cache);
        let summary = rows
            .iter()
            .find(|row| row.kind == TranscriptRowKind::RunSummary)
            .unwrap();
        assert_eq!(
            summary.plain_text(),
            "Build · +4 −4 in 1 file · 1/2 checks passed · 12s · 4 tools · claude-sonnet-4 · high"
        );
    }

    #[test]
    fn timed_edit_keeps_counts() {
        let mut transcript = Transcript::default();
        let arguments = serde_json::json!({
            "path": "src/long/path/to/options/configuration.txt",
            "edits": [{
                "oldText": format!("{}\n", "a".repeat(150)).repeat(10),
                "newText": format!("{}\n", "b".repeat(150)).repeat(10)
            }]
        });
        let id = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "edit".into(),
            name: "edit".into(),
            detail_source: crate::tool_detail::project_tool_detail_source(
                "edit",
                arguments.as_object().unwrap(),
            ),
            arguments,
        });
        let mut result = tool_result("edit", "ok");
        result.name = "edit".into();
        result.duration_ms = Some(100);
        transcript.observe_tool_result(result);
        let mut cache = TranscriptRowCache::medium();
        cache.fold_mut().set_click_hints(true);
        let rows = card_rows(&transcript, &mut cache, id, 50);
        assert!(
            rows[0].plain_text().ends_with("+10 -10"),
            "{:?}",
            row_text(&rows)
        );
    }

    #[test]
    fn long_live_edit_click_hint_matches_the_fold_action() {
        let mut transcript = Transcript::default();
        let args = serde_json::json!({
            "path":"src/really/long/path/to/changed/file.rs",
            "edits":[{"oldText":"old\n","newText":"new\n"}]
        });
        let id = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "edit".into(),
            name: "edit".into(),
            detail_source: crate::tool_detail::project_tool_detail_source(
                "edit",
                args.as_object().unwrap(),
            ),
            arguments: args,
        });
        let mut result = tool_result("edit", "ok");
        result.name = "edit".into();
        transcript.observe_tool_result(result);
        let mut cache = TranscriptRowCache::default();
        cache.fold_mut().set_click_hints(true);
        cache.fold_mut().sync_active_edit(transcript.entries());
        let rows = card_rows(&transcript, &mut cache, id, 44);
        assert_eq!(rows[0].fold_hint, FoldHint::ClickCollapse);
        assert!(
            cache
                .fold()
                .is_entry_expanded(transcript.entry(id).unwrap())
        );
        cache.fold_mut().collapse(id);
        let rows = card_rows(&transcript, &mut cache, id, 44);
        assert_eq!(rows[0].fold_hint, FoldHint::ClickExpand);
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn resize_keeps_visible_deletion() {
        let mut transcript = Transcript::default();
        let context = "x".repeat(90);
        let arguments = serde_json::json!({
            "path": "file.txt",
            "edits": [{"oldText": format!("{context}\nold\n"), "newText": format!("{context}\nnew\n")}]
        });
        let id = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "edit".into(),
            name: "edit".into(),
            detail_source: crate::tool_detail::project_tool_detail_source(
                "edit",
                arguments.as_object().unwrap(),
            ),
            arguments,
        });
        let mut result = tool_result("edit", "ok");
        result.name = "edit".into();
        transcript.observe_tool_result(result);
        let mut cache = TranscriptRowCache::medium();
        let mut viewport = TranscriptViewport::default();
        viewport.set_geometry(&transcript, &mut cache, 100, 2);
        viewport.follow_tail = false;
        viewport.top = Some(entry_rows(&transcript, &mut cache, id, 100)[2]);
        for width in [100, 30, 100] {
            viewport.set_geometry(&transcript, &mut cache, width, 2);
            let rows = viewport.visible_rows(&transcript, &mut cache);
            assert!(
                rows[0].plain_text().contains("− old"),
                "{width}: {:?}",
                row_text(&rows)
            );
        }
    }

    #[test]
    fn diff_budget_tracks_terminal_width() {
        use crate::tool_detail::{EditDetailHunk, EditDetailSource, ToolDetailSource};

        let mut transcript = Transcript::default();
        let lines = |side: &str| {
            (1..=4)
                .map(|n| format!("{side}{n}\t{}\n", "界".repeat(10)))
                .collect()
        };
        let id = transcript.observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: "edit".into(),
            name: "edit".into(),
            detail_source: ToolDetailSource::Edit(EditDetailSource {
                path: "test.txt".into(),
                hunks: vec![EditDetailHunk {
                    old_text: lines("old"),
                    new_text: lines("new"),
                }],
            }),
            arguments: serde_json::json!({"path": "test.txt"}),
        });
        let mut result = tool_result("edit", "ok");
        result.name = "edit".into();
        transcript.observe_tool_result(result);
        let mut cache = TranscriptRowCache::medium();
        for (width, pairs, rendered) in [(80, 3, 6), (30, 1, 4), (12, 0, 0), (81, 3, 6)] {
            let rows = card_rows(&transcript, &mut cache, id, width);
            let code = rows
                .iter()
                .filter(|r| {
                    matches!(
                        r.tone,
                        TranscriptRowTone::DiffAddition | TranscriptRowTone::DiffDeletion
                    )
                })
                .count();
            let text = row_text(&rows).join("");
            assert_eq!(code, rendered, "{width}: {text}");
            for n in 1..=4 {
                for side in ["old", "new"] {
                    assert_eq!(
                        text.contains(&format!("{side}{n}")),
                        n <= pairs,
                        "{width}: {text}"
                    );
                }
            }
            assert!(text.contains(&format!("{} more", 8 - 2 * pairs)), "{text}");
        }
        // A scrolled top that used to show the last addition must land on a
        // real row after narrowing, so scrolling up can reach its predecessor.
        let wide = entry_rows(&transcript, &mut cache, id, 80);
        let narrow = entry_rows(&transcript, &mut cache, id, 30);
        let resumed = normalized(&transcript, &mut cache, id, wide[6].position, 30).unwrap();
        assert_eq!(resumed, narrow[5]);
        assert_eq!(
            cache.previous_anchor(&transcript, resumed, 30),
            Some(narrow[4])
        );
    }

    #[test]
    fn high_opens_exploration_and_details() {
        use crate::tool_cards::ToolCallInput;
        use crate::tool_detail::{EditDetailHunk, EditDetailSource, ToolDetailSource};

        let mut transcript = Transcript::default();
        transcript.append_prompt("audit".into());
        transcript.begin_message(1);
        transcript.append_thinking_delta(1, "Line one of thought\nLine two of thought");
        let thought_id = transcript.complete_message(1, String::new()).unwrap();

        let read_a = transcript.observe_tool_call(ToolCallInput {
            call_id: "r1".into(),
            name: "read".into(),
            detail_source: ToolDetailSource::None,
            arguments: serde_json::json!({ "path": "a.rs" }),
        });
        transcript.observe_tool_result(tool_result("r1", "a"));
        let read_b = transcript.observe_tool_call(ToolCallInput {
            call_id: "r2".into(),
            name: "read".into(),
            detail_source: ToolDetailSource::None,
            arguments: serde_json::json!({ "path": "b.rs" }),
        });
        transcript.observe_tool_result(tool_result("r2", "b"));

        transcript.observe_tool_call(ToolCallInput {
            call_id: "e1".into(),
            name: "edit".into(),
            detail_source: ToolDetailSource::Edit(EditDetailSource {
                path: "src/lib.rs".into(),
                hunks: vec![EditDetailHunk {
                    old_text: "o1\no2\no3\no4\no5".into(),
                    new_text: "n1\nn2\nn3\nn4\nn5".into(),
                }],
            }),
            arguments: serde_json::json!({ "path": "src/lib.rs" }),
        });
        let mut edit_res = tool_result("e1", "ok");
        edit_res.name = "edit".into();
        transcript.observe_tool_result(edit_res);

        let bash_id = transcript.observe_tool_call(ToolCallInput {
            call_id: "b1".into(),
            name: "bash".into(),
            detail_source: ToolDetailSource::None,
            arguments: serde_json::json!({ "command": "cargo test" }),
        });
        let mut bash_res = tool_result("b1", "test one ... ok\ntest result: ok");
        bash_res.name = "bash".into();
        bash_res.exit_code = Some(0);
        bash_res.output_has_exit_status = true;
        transcript.observe_tool_result(bash_res);

        let cost = crate::web_search::message_cost(&serde_json::json!({
            "content": "Done.",
            "cost": {"estimated_usd": "0.04"},
        }));
        transcript.complete_message_with_cost(2, "Done.".into(), cost);
        assert!(transcript.attach_run_summary(RunTotals {
            outcome: "completed".into(),
            duration_ms: Some(4_000),
            tool_calls: 4,
            mode: Some("build".into()),
            model: Some("claude-sonnet-4".into()),
            effort: Some("high".into()),
            ..RunTotals::default()
        }));

        let mut cache = TranscriptRowCache::medium();
        let mut viewport = TranscriptViewport::default();
        viewport.set_geometry(&transcript, &mut cache, 100, 100);
        // Start at Medium so we also verify switching verbosity invalidates cached rows.
        let medium_rows = row_text(&viewport.visible_rows(&transcript, &mut cache));
        assert!(medium_rows.iter().any(|l| l.contains("Explored 2 files")));
        assert!(
            !medium_rows
                .iter()
                .any(|l| l.contains("Line two of thought"))
        );
        assert!(!medium_rows.iter().any(|l| l.contains("n5")));

        cache.fold_mut().set_verbosity(Verbosity::High);
        let rows = viewport.visible_rows(&transcript, &mut cache);
        let texts = row_text(&rows);

        assert!(texts.iter().any(|l| l.contains("Line two of thought")));
        let groups: Vec<_> = rows
            .iter()
            .filter(|r| r.kind == TranscriptRowKind::CardGroup)
            .collect();
        assert_eq!(groups.len(), 1, "{texts:?}");
        assert_eq!(groups[0].plain_text(), "• Explored 2 files");
        assert_eq!(groups[0].fold_hint, FoldHint::Collapse);
        for id in [read_a, read_b] {
            assert!(
                rows.iter()
                    .any(|r| r.anchor.entry_id == id && r.kind == TranscriptRowKind::CardAction)
            );
        }
        assert!(
            texts.iter().any(|l| l.contains("n5")),
            "full diff preview should show all changed lines: {texts:?}"
        );
        assert!(
            !texts.iter().any(|l| l.contains("more changed")),
            "full diff preview should not truncate: {texts:?}"
        );
        assert!(
            texts.iter().any(|l| l.contains("test result: ok"))
                && texts.iter().any(|l| l.contains("exit 0")),
            "bash output and exit footer should render inline in high verbosity: {texts:?}"
        );
        let summary = rows
            .iter()
            .find(|r| r.kind == TranscriptRowKind::RunSummary)
            .unwrap()
            .plain_text();
        assert!(summary.contains("$0.04"), "{summary:?}");

        // Explicit collapse still overrides High defaults for both thoughts and bash cards.
        cache.fold_mut().collapse(thought_id);
        cache.fold_mut().collapse(bash_id);
        let collapsed_texts = row_text(&viewport.visible_rows(&transcript, &mut cache));
        assert!(
            !collapsed_texts
                .iter()
                .any(|l| l.contains("Line two of thought"))
        );
        assert!(
            !collapsed_texts
                .iter()
                .any(|l| l.contains("test result: ok"))
        );
    }

    #[test]
    fn switching_verbosity_while_scrolled_back_reanchors_cleanly() {
        use crate::tool_cards::ToolCallInput;
        use crate::tool_detail::ToolDetailSource;

        let mut transcript = Transcript::default();
        transcript.append_prompt("probe".into());
        transcript.begin_message(1);
        transcript.append_thinking_delta(1, "First thought line\nSecond thought line");
        let thought_only = transcript.complete_message(1, String::new()).unwrap();

        let read_a = transcript.observe_tool_call(ToolCallInput {
            call_id: "r1".into(),
            name: "read".into(),
            detail_source: ToolDetailSource::None,
            arguments: serde_json::json!({ "path": "a.rs" }),
        });
        transcript.observe_tool_result(tool_result("r1", "a"));
        let read_b = transcript.observe_tool_call(ToolCallInput {
            call_id: "r2".into(),
            name: "read".into(),
            detail_source: ToolDetailSource::None,
            arguments: serde_json::json!({ "path": "b.rs" }),
        });
        transcript.observe_tool_result(tool_result("r2", "b"));
        transcript.complete_message(2, "All done.".into());

        let mut cache = TranscriptRowCache::default();
        cache.fold_mut().set_verbosity(Verbosity::High);
        let mut viewport = TranscriptViewport::default();
        viewport.set_geometry(&transcript, &mut cache, 80, 6);

        // Anchor scrolled view onto ThoughtContent of the thought-only entry, then drop to Low.
        let thought_content_offset = "First thought line\n".len();
        viewport.reveal_match(
            &transcript,
            &mut cache,
            RowAnchor {
                entry_id: thought_only,
                position: RowPosition::ThoughtContent(thought_content_offset),
            },
        );
        assert!(!viewport.follows_tail());
        cache.fold_mut().set_verbosity(Verbosity::Low);
        viewport.reanchor(&transcript, &mut cache);
        let rows = viewport.visible_rows(&transcript, &mut cache);
        assert!(!rows.is_empty());
        assert!(
            rows.first().unwrap().plain_text().contains("Read 2 files"),
            "hidden thought-only anchor should advance to the grouped tool row: {:?}",
            row_text(&rows)
        );
        assert!(
            rows.iter().all(|row| row.anchor.entry_id != thought_only),
            "must not emit phantom row for hidden reply: {:?}",
            row_text(&rows)
        );

        // Anchor scrolled view onto 2nd member's Header in High, then switch to Medium (grouped).
        cache.fold_mut().set_verbosity(Verbosity::High);
        viewport.reanchor(&transcript, &mut cache);
        viewport.reveal_entry(read_b);
        cache.fold_mut().set_verbosity(Verbosity::Medium);
        viewport.reanchor(&transcript, &mut cache);
        let rows = viewport.visible_rows(&transcript, &mut cache);
        assert!(!rows.is_empty());
        assert_eq!(rows[0].anchor.entry_id, read_a);
        assert_eq!(rows[0].kind, TranscriptRowKind::CardGroup);
        assert!(viewport.scroll_down(&transcript, &mut cache, 1, true) > 0);
    }
}
