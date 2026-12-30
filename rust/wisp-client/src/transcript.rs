//! Terminal-independent transcript state for the native TUI.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::time::Instant;

mod checks;
pub use checks::{Check, CheckAttempt, CheckOutcome, TurnChecks};
mod recovery;
pub use recovery::LiveHistoryGap;

const MAX_CALL_INDEX_ENTRIES: usize = 1_024;
const MAX_CALL_INDEX_BYTES: usize = 1024 * 1024;
const MAX_PROCESS_INDEX_ENTRIES: usize = 128;
const MAX_PROCESS_INDEX_BYTES: usize = 256 * 1024;
const MAX_TRACKED_PROCESS_ID_BYTES: usize = 4 * 1024;
const MAX_PENDING_DETAIL_SOURCES: usize = 128;
const MAX_PENDING_DETAIL_SOURCE_BYTES: usize = 1024 * 1024;
const MAX_LOCAL_DISPLAY_ENTRIES: usize = 32;
const MAX_LOCAL_DISPLAY_BYTES: usize = 4 * 1024 * 1024;
const THINKING_MAX_BYTES: usize = 64 * 1024;
#[cfg(any(test, feature = "test-support"))]
const LIVE_TRANSCRIPT_ENTRY_LIMIT: usize = 1_200;
#[cfg(any(test, feature = "test-support"))]
const LIVE_TRANSCRIPT_BYTE_LIMIT: usize = 16 * 1024 * 1024;
#[cfg(any(test, feature = "test-support"))]
const LIVE_RETENTION_OMISSION_MARKER: &str = "[earlier live transcript entries omitted]";

use crate::tool_cards::{
    INTERRUPTED_TOOL_RESULT_TEXT, ProcessCallIdentity, ProcessCardSnapshot, ProcessDisplayState,
    ProcessOperation, ToolCallInput, ToolCardSnapshot, ToolProgressInput, ToolResultInput,
    ToolStatus, bounded_identity, identity_for_display, process_call_identity,
};
use crate::tool_detail::{
    DetailAvailability, DetailUnavailableReason, ToolDetailPresentation, ToolDetailSource,
};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SharedTranscript(Arc<Transcript>);

impl SharedTranscript {
    #[cfg(test)]
    fn shares_storage_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Deref for SharedTranscript {
    type Target = Transcript;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for SharedTranscript {
    fn deref_mut(&mut self) -> &mut Self::Target {
        Arc::make_mut(&mut self.0)
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct TranscriptEntryId(u64);

impl TranscriptEntryId {
    pub fn get(self) -> u64 {
        self.0
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn from_raw(value: u64) -> Self {
        Self(value)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TranscriptRole {
    User,
    Assistant,
    Tool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TranscriptEntryState {
    Pending,
    Streaming,
    Complete,
}

/// Box both card types so ordinary messages don't reserve space for the larger card.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TranscriptEntryKind {
    Message,
    Tool(Box<ToolCardSnapshot>),
    Process(Box<ProcessCardSnapshot>),
}

/// A finished run's totals, as `agent.completed` reports them live and a page of history
/// returns them for a reopened session. Both build the same summary line from them.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RunTotals {
    pub outcome: String,
    pub duration_ms: Option<u64>,
    pub tool_calls: u64,
    pub output_tokens: Option<u64>,
    /// Time the run's model responses spent streaming, which throughput uses.
    pub model_ms: Option<u64>,
    /// The mode, model and effort the run ended with.
    pub mode: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

impl RunTotals {
    /// The line closing the run's last entry, such as
    /// `Build · gpt-6 · high · 6m 41s · 14 tools · 31 tok/s`; empty when the run
    /// reported nothing to total. The turn's rail draws the leading `╰`.
    ///
    /// Without `with_settings` the mode, model and effort are left out, unless
    /// nothing else would show.
    #[cfg(test)]
    pub(crate) fn summary_line(&self, with_settings: bool) -> String {
        let mut settings = Vec::new();
        if let Some(mode) = &self.mode {
            settings.push(mode_label(mode).to_owned());
        }
        settings.extend(self.model.iter().cloned());
        settings.extend(self.effort.iter().cloned());
        let mut parts = Vec::new();
        if let Some(duration_ms) = self.duration_ms {
            parts.push(crate::tool_cards::format_duration(duration_ms));
        }
        match self.tool_calls {
            0 => {}
            1 => parts.push("1 tool".to_owned()),
            count => parts.push(format!("{count} tools")),
        }
        // Throughput over the time the model streamed, so tool time does not dilute it.
        if let (Some(tokens), Some(model_ms)) = (
            self.output_tokens.filter(|tokens| *tokens > 0),
            self.model_ms.filter(|milliseconds| *milliseconds > 0),
        ) {
            parts.push(format!("{} tok/s", tokens_per_second(tokens, model_ms)));
        }
        if self.outcome != "completed" {
            parts.push(self.outcome.clone());
        }
        if with_settings || parts.is_empty() {
            settings.append(&mut parts);
            parts = settings;
        }
        parts.join(" · ")
    }

    fn same_settings(&self, other: &Self) -> bool {
        self.mode == other.mode && self.model == other.model && self.effort == other.effort
    }
}

#[cfg(any(test, feature = "test-support"))]
impl RunTotals {
    /// A completed run that took `duration_ms` and called `tool_calls` tools.
    pub fn finished(duration_ms: u64, tool_calls: u64) -> Self {
        Self {
            outcome: "completed".into(),
            duration_ms: Some(duration_ms),
            tool_calls,
            ..Self::default()
        }
    }
}

/// File edits completed during one turn, summed from its successful `edit` and `write` cards.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TurnChanges {
    pub files: usize,
    pub additions: u64,
    pub deletions: u64,
}

impl TurnChanges {
    pub fn is_empty(self) -> bool {
        self.files == 0
    }

    /// Plain text summary of this turn's edits, such as `+42 −7 in 2 files` or `2 files edited`.
    /// When `compact_files` is true, uses `2f` instead of `in 2 files` to fit narrow widths.
    pub(crate) fn format_text(self, compact_files: bool) -> String {
        if self.is_empty() {
            return String::new();
        }
        let mut counts = String::new();
        if self.additions > 0 {
            counts.push_str(&format!("+{}", self.additions));
        }
        if self.deletions > 0 {
            if !counts.is_empty() {
                counts.push(' ');
            }
            counts.push_str(&format!("−{}", self.deletions));
        }
        let files = if compact_files {
            format!("{}f", self.files)
        } else if self.files == 1 {
            "1 file".to_owned()
        } else {
            format!("{} files", self.files)
        };
        if counts.is_empty() {
            format!("{files} edited")
        } else if compact_files {
            format!("{counts} {files}")
        } else {
            format!("{counts} in {files}")
        }
    }
}

fn is_completed_file_edit(card: &ToolCardSnapshot) -> bool {
    card.status == ToolStatus::Done && matches!(card.name.as_str(), "edit" | "write")
}

/// Lexically normalize `.` and `..` components without touching the filesystem.
pub fn normalize_lexical_path(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::{Component, PathBuf};

    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(
                    normalized.components().next_back(),
                    Some(Component::Normal(_))
                ) {
                    normalized.pop();
                } else if !normalized.is_absolute() {
                    normalized.push(component.as_os_str());
                }
            }
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::Normal(part) => normalized.push(part),
        }
    }
    normalized
}

/// Normalize the file identity of a completed `edit` or `write` card so relative,
/// absolute, and `..`-containing paths pointing to the same file resolve to one key.
pub fn edited_file_key(card: &ToolCardSnapshot) -> Option<std::path::PathBuf> {
    let raw = match &card.detail_source {
        ToolDetailSource::Edit(source) => source.path.as_str(),
        ToolDetailSource::Write(source) => source.path.as_str(),
        _ => card.action_arguments.as_str(),
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = std::path::Path::new(trimmed);
    let combined = if path.is_absolute() {
        path.to_path_buf()
    } else if let Some(base) = card.display_base.as_deref() {
        std::path::Path::new(base).join(path)
    } else {
        path.to_path_buf()
    };
    let normalized = normalize_lexical_path(&combined);
    (!normalized.as_os_str().is_empty()).then_some(normalized)
}

/// Aggregate completed file edits in the turn segment ending at `summary_index`.
fn turn_changes_ending_at(entries: &[TranscriptEntry], summary_index: usize) -> TurnChanges {
    let turn_start = entries[..=summary_index]
        .iter()
        .rposition(|entry| entry.role == TranscriptRole::User)
        .map_or(0, |index| index + 1);
    let mut files = HashSet::new();
    let mut additions = 0u64;
    let mut deletions = 0u64;
    for entry in &entries[turn_start..=summary_index] {
        let Some(card) = entry
            .tool_card()
            .filter(|card| is_completed_file_edit(card))
        else {
            continue;
        };
        if let Some(key) = edited_file_key(card) {
            files.insert(key);
        }
        if let DetailAvailability::LiveRetained(detail) = &card.structured_detail {
            additions = additions.saturating_add(detail.additions);
            deletions = deletions.saturating_add(detail.deletions);
        }
    }
    TurnChanges {
        files: files.len(),
        additions,
        deletions,
    }
}

/// The parts that compose one closing `RunSummary` row so the projector can style the
/// mode and `+N`/`−M` counts separately and shed lower-priority tail fields on narrow widths.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RunSummaryParts {
    pub settings: Vec<String>,
    pub changes: TurnChanges,
    pub telemetry: Vec<String>,
}

/// The row closing a finished run. It names the run's settings only when they differ
/// from the previous summary row's, which [`Transcript::refresh_run_summaries`]
/// decides again whenever entry order changes.
#[derive(Clone, Debug, Eq, PartialEq)]
struct RunSummary {
    totals: RunTotals,
    changes: TurnChanges,
    with_settings: bool,
    /// Combined plain text, kept so callers and copy do not rebuild it.
    line: String,
}

impl RunSummary {
    fn build_line(totals: &RunTotals, changes: TurnChanges, with_settings: bool) -> String {
        let parts = Self::parts_of(totals, changes, with_settings);
        let mut segments = parts.settings;
        if !parts.changes.is_empty() {
            segments.push(parts.changes.format_text(false));
        }
        segments.extend(parts.telemetry);
        segments.join(" · ")
    }

    fn parts_of(totals: &RunTotals, changes: TurnChanges, with_settings: bool) -> RunSummaryParts {
        let mut settings = Vec::new();
        if let Some(mode) = &totals.mode {
            settings.push(mode_label(mode).to_owned());
        }
        settings.extend(totals.model.iter().cloned());
        settings.extend(totals.effort.iter().cloned());

        let mut telemetry = Vec::new();
        if let Some(duration_ms) = totals.duration_ms {
            telemetry.push(crate::tool_cards::format_duration(duration_ms));
        }
        match totals.tool_calls {
            0 => {}
            1 => telemetry.push("1 tool".to_owned()),
            count => telemetry.push(format!("{count} tools")),
        }
        if let (Some(tokens), Some(model_ms)) = (
            totals.output_tokens.filter(|tokens| *tokens > 0),
            totals.model_ms.filter(|milliseconds| *milliseconds > 0),
        ) {
            telemetry.push(format!("{} tok/s", tokens_per_second(tokens, model_ms)));
        }
        if totals.outcome != "completed" {
            telemetry.push(totals.outcome.clone());
        }
        let include_settings = with_settings || (changes.is_empty() && telemetry.is_empty());
        RunSummaryParts {
            settings: if include_settings {
                settings
            } else {
                Vec::new()
            },
            changes,
            telemetry,
        }
    }
}

/// How a summary row names a mode: `Build` and `Plan` capitalized, others as sent.
fn mode_label(mode: &str) -> &str {
    match mode {
        "build" => "Build",
        "plan" => "Plan",
        other => other,
    }
}

/// `31`, or `8.4` below ten, so a slow rate keeps a meaningful digit.
pub fn tokens_per_second(tokens: u64, model_ms: u64) -> String {
    let rate = tokens as f64 * 1000.0 / model_ms as f64;
    if rate < 10.0 {
        format!("{rate:.1}")
    } else {
        format!("{rate:.0}")
    }
}

/// How a finished run ended and how long it took, kept on the prompt that started it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RunResult {
    pub duration_ms: Option<u64>,
    pub outcome: RunOutcome,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunOutcome {
    Completed,
    Failed,
    Cancelled,
}

impl RunOutcome {
    /// Read the backend's outcome word; anything unrecognised counts as a failure.
    pub(crate) fn parse(outcome: &str) -> Self {
        match outcome {
            "completed" => Self::Completed,
            "cancelled" => Self::Cancelled,
            _ => Self::Failed,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TranscriptEntry {
    pub id: TranscriptEntryId,
    pub role: TranscriptRole,
    /// Message source. Tool/process entries keep structured content in `kind`.
    pub content: String,
    /// Ephemeral text used only to render a locally submitted user message.
    local_display: Option<String>,
    /// Images attached to a user message, retained for inline thumbnail rendering.
    images: Vec<crate::composer_images::TranscriptImage>,
    /// Display-only reasoning streamed for this assistant turn.
    thinking: String,
    /// When this reply's first reasoning arrived, until its first answer text.
    thinking_started: Option<Instant>,
    /// How long the reply reasoned before answering. Live replies only: reasoning is
    /// not kept in session history.
    thinking_ms: Option<u32>,
    /// When this live call started running: when it was called, or when its approval
    /// was granted, so time spent waiting for the user is left out. Drives the live
    /// timer of a call still in progress.
    running_since: Option<Instant>,
    /// Display-only web searches the provider ran for this reply, at most 32.
    searches: Vec<crate::web_search::WebSearch>,
    called_tools: bool,
    cost: Option<crate::web_search::MessageCost>,
    /// Only the closing entry of a finished run needs storage for its summary.
    run_summary: Option<Box<RunSummary>>,
    /// The folder the session moved to after this entry, drawn as a divider below it.
    moved_to: Option<String>,
    /// The folder the first of those moves left, when known.
    moved_from: Option<String>,
    /// How the run this prompt started ended, for the side panel's turn list.
    run_result: Option<RunResult>,
    /// True when this user entry was injected mid-run via steering rather than starting a run.
    injected_in_run: bool,
    pub state: TranscriptEntryState,
    pub kind: TranscriptEntryKind,
    revision: u64,
    layout_epoch: u64,
    history_group: Option<u64>,
    live_retention_omission: bool,
    durable_entry_ids: Vec<String>,
    live_message_origins: Vec<String>,
    history_detail_source: Option<ToolDetailSource>,
    history_result_projection_truncated: bool,
    history_calls: Vec<HistoricalCall>,
    history_pending_result: Option<Box<ToolResultInput>>,
    /// Streamed reply text that has arrived but is not shown yet. The live terminal paces
    /// it into `content`; see the frontend's stream pacer.
    unrevealed: String,
    /// The reply has completed, but the entry stays `Streaming` until `unrevealed` drains.
    completes_after_reveal: bool,
}

impl TranscriptEntry {
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn layout_epoch(&self) -> u64 {
        self.layout_epoch
    }

    /// Return the text projected by the transcript view for this entry.
    ///
    /// The authoritative message remains in [`Self::content`]. Historical
    /// entries and messages without local presentation metadata display that
    /// source verbatim.
    pub fn display_content(&self) -> &str {
        self.local_display.as_deref().unwrap_or(&self.content)
    }

    /// Image payloads associated with this entry (user attachments or tool outputs).
    pub fn preview_images(&self) -> &[crate::composer_images::TranscriptImage] {
        match &self.kind {
            TranscriptEntryKind::Message => &self.images,
            TranscriptEntryKind::Tool(card) => &card.image_parts,
            TranscriptEntryKind::Process(_) => &[],
        }
    }

    /// The web searches this reply ran, which the transcript view draws as tool rows
    /// above the reply text.
    pub fn searches(&self) -> &[crate::web_search::WebSearch] {
        &self.searches
    }

    /// A complete reply with retained text, excluding display-only history placeholders.
    pub fn has_complete_reply_text(&self) -> bool {
        self.role == TranscriptRole::Assistant
            && self.state == TranscriptEntryState::Complete
            && !self.content.trim().is_empty()
            && (self.history_group.is_none()
                || (self.content != crate::history::EMPTY_ASSISTANT_MESSAGE
                    && !self
                        .content
                        .ends_with(crate::history::CONTENT_TRUNCATED_MARKER)))
    }

    /// Whether this reply led to a tool call, even one folded into an earlier process card.
    pub fn called_tools(&self) -> bool {
        self.called_tools
    }

    /// The totals that close this entry's turn, once the entry is fully shown. The
    /// transcript view draws them as the row that ends the turn's rail.
    pub fn run_summary(&self) -> Option<&str> {
        self.run_summary
            .as_ref()
            .map(|summary| summary.line.as_str())
            .filter(|_| self.unrevealed.is_empty())
    }

    /// The mode this entry's summary row opens with, when the row names its settings.
    pub fn run_summary_mode(&self) -> Option<&str> {
        let summary = self.run_summary.as_ref()?;
        let label = mode_label(summary.totals.mode.as_deref()?);
        summary.line.starts_with(label).then_some(label)
    }

    /// Structured summary segments for styled rendering of this entry's closing row.
    pub fn run_summary_parts(&self) -> Option<RunSummaryParts> {
        let summary = self
            .run_summary
            .as_ref()
            .filter(|_| self.unrevealed.is_empty())?;
        Some(RunSummary::parts_of(
            &summary.totals,
            summary.changes,
            summary.with_settings,
        ))
    }

    /// Raw totals of the run ending on this entry, regardless of reveal progress.
    pub fn run_totals(&self) -> Option<&RunTotals> {
        self.run_summary.as_ref().map(|summary| &summary.totals)
    }

    /// Per-turn edit totals attached to this summary row, when the turn edited at least one file.
    pub fn run_summary_changes(&self) -> Option<TurnChanges> {
        self.run_summary
            .as_ref()
            .filter(|_| self.unrevealed.is_empty())
            .map(|summary| summary.changes)
            .filter(|changes| !changes.is_empty())
    }

    /// The folder the session moved to after this entry, once the entry is fully
    /// shown. The transcript view draws it as a divider after the turn's summary.
    pub fn moved_to(&self) -> Option<&str> {
        self.moved_to
            .as_deref()
            .filter(|_| self.unrevealed.is_empty())
    }

    /// How the run that started at this prompt ended, when recorded.
    pub fn run_result(&self) -> Option<RunResult> {
        self.run_result
    }

    /// The cost the backend reported for this reply, if any.
    pub fn cost(&self) -> Option<&crate::web_search::MessageCost> {
        self.cost.as_ref()
    }

    pub fn thinking(&self) -> &str {
        &self.thinking
    }

    pub fn thinking_ms(&self) -> Option<u32> {
        self.thinking_ms
    }

    /// Whether this live reply is currently streaming reasoning before answer text arrives.
    pub fn is_thinking(&self) -> bool {
        self.state == TranscriptEntryState::Streaming && self.thinking_started.is_some()
    }

    /// Whether this live reply has moved past reasoning and is streaming or revealing answer text.
    pub fn is_responding(&self) -> bool {
        self.state == TranscriptEntryState::Streaming
            && self.thinking_started.is_none()
            && (!self.content.is_empty() || !self.unrevealed.is_empty())
    }

    /// How long this live call has run so far, or `None` for history and calls that
    /// never started.
    pub fn running_elapsed(&self) -> Option<std::time::Duration> {
        self.running_since.map(|started| started.elapsed())
    }

    pub fn running_since(&self) -> Option<Instant> {
        self.running_since
    }

    /// How long live reasoning has been streaming on this entry, or `None` once finished.
    pub fn thinking_elapsed(&self) -> Option<std::time::Duration> {
        self.thinking_started.map(|started| started.elapsed())
    }

    /// Whether this user entry was injected into an active run (steering/follow-up)
    /// rather than starting a new run.
    pub fn is_injected_in_run(&self) -> bool {
        self.injected_in_run
            || self
                .run_result
                .is_some_and(|result| result.duration_ms.is_none())
    }

    /// Stop the reasoning clock once answer text arrives or the reply completes.
    /// Returns whether the entry changed.
    fn finish_thinking(&mut self) -> bool {
        let Some(started) = self.thinking_started.take() else {
            return false;
        };
        let elapsed = started.elapsed().as_millis();
        self.thinking_ms = Some(u32::try_from(elapsed).unwrap_or(u32::MAX));
        true
    }

    pub fn tool_card(&self) -> Option<&ToolCardSnapshot> {
        match &self.kind {
            TranscriptEntryKind::Tool(card) => Some(card),
            TranscriptEntryKind::Message | TranscriptEntryKind::Process(_) => None,
        }
    }

    pub fn process_card(&self) -> Option<&ProcessCardSnapshot> {
        match &self.kind {
            TranscriptEntryKind::Process(card) => Some(card),
            TranscriptEntryKind::Message | TranscriptEntryKind::Tool(_) => None,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    fn retained_bytes(&self) -> usize {
        let kind_bytes = match &self.kind {
            TranscriptEntryKind::Message => 0,
            TranscriptEntryKind::Tool(card) => card
                .call_id
                .len()
                .saturating_add(card.name.len())
                .saturating_add(card.action_arguments.len())
                .saturating_add(
                    card.action_label
                        .as_ref()
                        .map_or(0, |label| label.subject.len()),
                )
                .saturating_add(card.process_id.as_ref().map_or(0, String::len))
                .saturating_add(card.detail.len())
                .saturating_add(card.retained_output.text.len())
                .saturating_add(card.detail_source.retained_bytes())
                .saturating_add(card.structured_detail.retained_bytes()),
            TranscriptEntryKind::Process(card) => card
                .process_id
                .len()
                .saturating_add(card.task_label.as_ref().map_or(0, String::len))
                .saturating_add(card.retained_output.text.len()),
        };
        self.content
            .len()
            .saturating_add(self.local_display.as_ref().map_or(0, String::len))
            .saturating_add(self.thinking.len())
            .saturating_add(
                self.searches
                    .iter()
                    .map(|search| {
                        search.argument.len() + search.hosts.iter().map(String::len).sum::<usize>()
                    })
                    .sum::<usize>(),
            )
            .saturating_add(self.cost.as_ref().map_or(0, |cost| cost.label.len()))
            .saturating_add(kind_bytes)
            .saturating_add(
                self.live_message_origins
                    .iter()
                    .chain(&self.durable_entry_ids)
                    .map(|id| id.len() + std::mem::size_of::<String>())
                    .sum::<usize>(),
            )
            .saturating_add(
                self.history_calls
                    .iter()
                    .map(|call| call.call_id.len() + std::mem::size_of::<HistoricalCall>())
                    .sum::<usize>(),
            )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ToolBindingKind {
    Tool,
    Process(ProcessOperation),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ToolCallSource {
    Live,
    Historical,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ToolBinding {
    entry_id: TranscriptEntryId,
    kind: ToolBindingKind,
    resolved: bool,
    sequence: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct HistoricalCall {
    call_id: String,
    kind: ToolBindingKind,
    sequence: u64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Transcript {
    entries: Vec<TranscriptEntry>,
    /// The folder the backend last said tools run in; each new tool card keeps it so
    /// its paths read against the folder its own run used.
    tool_cwd: Option<Arc<str>>,
    // Append-only transcripts have sequential IDs equal to their positions.
    // Only reordered or sparse transcripts need an explicit index.
    entry_indexes: Option<HashMap<TranscriptEntryId, usize>>,
    next_entry_id: u64,
    next_history_group: u64,
    generation: u64,
    pending_response: Option<TranscriptEntryId>,
    started_turn: Option<u64>,
    active_response: Option<(u64, TranscriptEntryId)>,
    // Keep a completed reply visible until the next response/tool/prompt boundary,
    // including when a tool updates an older process card rather than appending.
    completed_response: Option<TranscriptEntryId>,
    call_entries: HashMap<String, ToolBinding>,
    resolved_call_order: VecDeque<String>,
    call_index_bytes: usize,
    process_entries: HashMap<String, TranscriptEntryId>,
    history_projection_processes: Option<HashMap<String, TranscriptEntryId>>,
    process_order: VecDeque<String>,
    process_index_bytes: usize,
    pending_detail_sources: HashMap<TranscriptEntryId, usize>,
    pending_detail_order: VecDeque<TranscriptEntryId>,
    pending_detail_source_bytes: usize,
    next_tool_sequence: u64,
    live_origin_sequence: u64,
    live_origins: HashMap<String, u64>,
    pending_call_origins: HashMap<String, String>,
    live_history_gap: Option<LiveHistoryGap>,
    /// The reply whose text is still being revealed, if any.
    revealing: Option<TranscriptEntryId>,
}

impl Transcript {
    pub fn entries(&self) -> &[TranscriptEntry] {
        &self.entries
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Append a user prompt without creating an out-of-order assistant placeholder.
    pub fn append_prompt(&mut self, prompt: String) -> TranscriptEntryId {
        self.append_prompt_with_display(prompt, None)
    }

    /// Append a user prompt with optional display-only local presentation text.
    pub fn append_prompt_with_display(
        &mut self,
        prompt: String,
        display: Option<String>,
    ) -> TranscriptEntryId {
        self.append_prompt_with_images(prompt, display, Vec::new())
    }

    /// Append a user prompt with optional display-only text and thumbnail images.
    pub fn append_prompt_with_images(
        &mut self,
        prompt: String,
        display: Option<String>,
        images: Vec<crate::composer_images::TranscriptImage>,
    ) -> TranscriptEntryId {
        self.finish_active_response();
        let display = display.filter(|candidate| !candidate.is_empty() && candidate != &prompt);
        self.push_message_with_images(
            TranscriptRole::User,
            prompt,
            display,
            images,
            TranscriptEntryState::Complete,
        )
    }

    /// Append an injected mid-run steering message without starting a new turn in timelines.
    pub fn append_injected_prompt(
        &mut self,
        prompt: String,
        display: Option<String>,
        images: Vec<crate::composer_images::TranscriptImage>,
    ) -> TranscriptEntryId {
        let id = self.append_prompt_with_images(prompt, display, images);
        self.entry_mut(id).injected_in_run = true;
        id
    }

    /// Convenience used by presentation tests that explicitly exercise pending rows.
    pub fn append_exchange(&mut self, prompt: String) -> (TranscriptEntryId, TranscriptEntryId) {
        let user = self.append_prompt(prompt);
        let assistant = self.push_message(
            TranscriptRole::Assistant,
            String::new(),
            TranscriptEntryState::Pending,
        );
        self.pending_response = Some(assistant);
        (user, assistant)
    }

    /// Record the provider response boundary without allocating an empty message row.
    pub fn begin_message(&mut self, turn: u64) {
        if self
            .active_response
            .is_some_and(|(active_turn, _)| active_turn == turn)
            || self.started_turn == Some(turn)
        {
            return;
        }
        if self.active_response.is_some() {
            self.finish_active_response();
        } else {
            self.started_turn = None;
        }
        self.completed_response = None;
        self.started_turn = Some(turn);
    }

    /// Ensure an assistant row immediately. Tests use this to inspect streaming state.
    pub fn start_message(&mut self, turn: u64) -> TranscriptEntryId {
        self.begin_message(turn);
        self.response_for_turn(turn)
    }

    pub fn append_message_delta(&mut self, turn: u64, delta: &str) -> TranscriptEntryId {
        let entry_id = self.response_for_turn(turn);
        if !delta.is_empty() {
            let entry = self.entry_mut(entry_id);
            entry.finish_thinking();
            entry.content.push_str(delta);
            Self::bump_revision(entry);
            self.bump_generation();
        }
        entry_id
    }

    /// Queue streamed reply text to be revealed by [`Self::reveal`] rather than shown at
    /// once, so the terminal can show it at an even pace instead of in network bursts.
    pub fn append_paced_message_delta(&mut self, turn: u64, delta: &str) -> TranscriptEntryId {
        let entry_id = self.response_for_turn(turn);
        if !delta.is_empty() {
            let entry = self.entry_mut(entry_id);
            if entry.finish_thinking() {
                Self::bump_revision(entry);
            }
            entry.unrevealed.push_str(delta);
            self.revealing = Some(entry_id);
        }
        entry_id
    }

    /// The reply being revealed: its shown text and the text still waiting, and whether
    /// the reply has completed, so what is waiting is all there will be.
    pub fn unrevealed(&self) -> Option<(TranscriptEntryId, &str, &str, bool)> {
        let entry = self.entry(self.revealing?)?;
        Some((
            entry.id,
            &entry.content,
            &entry.unrevealed,
            entry.completes_after_reveal,
        ))
    }

    /// Show the next `bytes` of the revealing reply's waiting text. A completed reply
    /// becomes `Complete` once nothing is left waiting.
    ///
    /// Args:
    ///     bytes (usize): How much waiting text to show; clamped to a character boundary
    ///         at or below the waiting length.
    pub fn reveal(&mut self, bytes: usize) {
        let Some(entry_id) = self.revealing else {
            return;
        };
        let entry = self.entry_mut(entry_id);
        let mut bytes = bytes.min(entry.unrevealed.len());
        while !entry.unrevealed.is_char_boundary(bytes) {
            bytes -= 1;
        }
        if bytes == 0 && !entry.unrevealed.is_empty() {
            return;
        }
        let shown = entry.unrevealed.drain(..bytes).collect::<String>();
        entry.content.push_str(&shown);
        let drained = entry.unrevealed.is_empty();
        if drained && entry.completes_after_reveal {
            entry.completes_after_reveal = false;
            entry.state = TranscriptEntryState::Complete;
        }
        Self::bump_revision(entry);
        if drained {
            self.revealing = None;
        }
        self.bump_generation();
    }

    /// Show all waiting reply text now. Anything that follows the reply in the transcript
    /// calls this first, so a later card or prompt never appears above unshown text.
    pub fn flush_reveal(&mut self) {
        if let Some((_, _, waiting, _)) = self.unrevealed() {
            let bytes = waiting.len();
            self.reveal(bytes);
        }
    }

    pub fn append_thinking_delta(&mut self, turn: u64, delta: &str) -> TranscriptEntryId {
        let entry_id = self.response_for_turn(turn);
        if !delta.is_empty() {
            let entry = self.entry_mut(entry_id);
            let remaining = THINKING_MAX_BYTES.saturating_sub(entry.thinking.len());
            if remaining > 0 {
                let mut take = remaining.min(delta.len());
                while take > 0 && !delta.is_char_boundary(take) {
                    take -= 1;
                }
                if take > 0 {
                    if entry.thinking.is_empty() && entry.thinking_ms.is_none() {
                        entry.thinking_started = Some(Instant::now());
                    }
                    entry.thinking.push_str(&delta[..take]);
                    Self::bump_revision(entry);
                    self.bump_generation();
                }
            }
        }
        entry_id
    }

    pub fn observe_search(&mut self, turn: u64, search: crate::web_search::WebSearch) {
        let id = self.response_for_turn(turn);
        let entry = self.entry_mut(id);
        if entry.searches.len() < 32 {
            entry.searches.push(search);
            Self::bump_revision(entry);
            self.bump_generation();
        }
    }

    /// Record where tools run from now on, as the backend reported it.
    pub fn set_tool_cwd(&mut self, cwd: &str) {
        self.tool_cwd = Some(Arc::from(cwd));
    }

    /// Close the run with its summary on the turn's last entry, whether a reply or a
    /// card, as after a cancelled call. Returns false when the run reported nothing to
    /// total or the turn shows nothing to close.
    pub fn attach_run_summary(&mut self, totals: RunTotals) -> bool {
        let prompt = self.latest_user_entry();
        let last = self
            .entries
            .iter()
            .rev()
            .take_while(|entry| Some(entry.id) != prompt)
            .find(|entry| {
                !(entry.role == TranscriptRole::Assistant
                    && matches!(entry.kind, TranscriptEntryKind::Message)
                    && entry.content.is_empty()
                    && entry.searches.is_empty()
                    && entry.unrevealed.is_empty())
            })
            .filter(|entry| entry.role != TranscriptRole::User)
            .map(|entry| entry.id);
        let Some(id) = last else {
            return false;
        };
        let summary_index = self.entry_index(id).expect("summary entry exists");
        let changes = turn_changes_ending_at(&self.entries, summary_index);
        let line = RunSummary::build_line(&totals, changes, true);
        if line.is_empty() {
            return false;
        }
        let entry = self.entry_mut(id);
        entry.run_summary = Some(Box::new(RunSummary {
            totals,
            changes,
            with_settings: true,
            line,
        }));
        // The entry's last row now leads to the summary row, so cached rows rebuild.
        Self::bump_revision(entry);
        self.bump_generation();
        self.refresh_run_summaries();
        true
    }

    /// Show a move from `previous` to `cwd` below the last entry, replacing an earlier
    /// move shown there, as the next prompt follows both. Moves that end where the
    /// first of them started show nothing, as a resumed session's history does.
    /// `previous` is None for a move from history, which reports only where its moves
    /// ended. Returns false when no reply or card shows yet, or the last entry is a
    /// prompt, whose highlighted surface a divider must not split from its reply.
    pub fn attach_directory_change(&mut self, previous: Option<String>, cwd: String) -> bool {
        let last = self
            .entries
            .iter()
            .rev()
            .find(|entry| {
                !(entry.role == TranscriptRole::Assistant
                    && matches!(entry.kind, TranscriptEntryKind::Message)
                    && entry.content.is_empty()
                    && entry.searches.is_empty()
                    && entry.unrevealed.is_empty())
            })
            .filter(|entry| entry.role != TranscriptRole::User)
            .map(|entry| entry.id);
        let Some(id) = last else {
            return false;
        };
        let entry = self.entry_mut(id);
        if entry.moved_to.is_none() {
            entry.moved_from = previous;
        }
        if entry.moved_from.as_ref() == Some(&cwd) {
            entry.moved_to = None;
            entry.moved_from = None;
        } else {
            entry.moved_to = Some(cwd);
        }
        // The entry's last row now leads to or away from the divider, so cached rows
        // rebuild.
        Self::bump_revision(entry);
        self.bump_generation();
        true
    }

    /// Decide again which summary rows name their run's settings and recompute each
    /// turn's edit totals: the first summary names settings, and each later one does
    /// when its settings differ from the previous row's. A row whose text changes gets
    /// a new revision, so its cached layout rebuilds; when an older history page arrives,
    /// affected summary rows update automatically.
    fn refresh_run_summaries(&mut self) {
        let changes_by_index: Vec<(usize, TurnChanges)> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.run_summary.is_some())
            .map(|(index, _)| (index, turn_changes_ending_at(&self.entries, index)))
            .collect();
        let mut previous: Option<RunTotals> = None;
        for (index, changes) in changes_by_index {
            let entry = &mut self.entries[index];
            let Some(summary) = entry.run_summary.as_mut() else {
                continue;
            };
            let with_settings = previous
                .as_ref()
                .is_none_or(|previous| !previous.same_settings(&summary.totals));
            previous = Some(summary.totals.clone());
            let line = RunSummary::build_line(&summary.totals, changes, with_settings);
            if summary.with_settings == with_settings
                && summary.changes == changes
                && summary.line == line
            {
                continue;
            }
            summary.with_settings = with_settings;
            summary.changes = changes;
            summary.line = line;
            Self::bump_revision(entry);
        }
    }

    /// 1-based turn number of `target`, counting `User` prompts from the start of the
    /// transcript (matching the side panel's turn list and `/diff` attribution).
    pub fn turn_number_of_entry(&self, target: TranscriptEntryId) -> Option<usize> {
        let mut turn = 0;
        for entry in &self.entries {
            if entry.role == TranscriptRole::User {
                turn += 1;
            }
            if entry.id == target {
                return (turn > 0).then_some(turn);
            }
        }
        None
    }

    /// The latest 1-based turn in the transcript that completed at least one `edit` or
    /// `write` tool call.
    pub fn latest_editing_turn(&self) -> Option<usize> {
        let mut turn = 0;
        let mut latest = None;
        for entry in &self.entries {
            if entry.role == TranscriptRole::User {
                turn += 1;
            } else if turn > 0 && entry.tool_card().is_some_and(is_completed_file_edit) {
                latest = Some(turn);
            }
        }
        latest
    }

    /// Map each normalized edited file path to every 1-based turn in the retained
    /// transcript that completed an `edit` or `write` on that file.
    pub fn edited_file_turns(
        &self,
    ) -> HashMap<std::path::PathBuf, std::collections::BTreeSet<usize>> {
        let mut turn = 0;
        let mut by_file: HashMap<std::path::PathBuf, std::collections::BTreeSet<usize>> =
            HashMap::new();
        for entry in &self.entries {
            if entry.role == TranscriptRole::User {
                turn += 1;
            } else if turn > 0
                && let Some(card) = entry
                    .tool_card()
                    .filter(|card| is_completed_file_edit(card))
                && let Some(key) = edited_file_key(card)
            {
                by_file.entry(key).or_default().insert(turn);
            }
        }
        by_file
    }

    /// Record how the run that `prompt` started ended. Steers and follow-ups the run
    /// took in share its outcome but not its time, which belongs to the prompt. Only
    /// the side panel reads it, so the entries' own rows stay cached.
    pub fn attach_run_result(&mut self, prompt: TranscriptEntryId, result: RunResult) -> bool {
        let Some(start) = self
            .entry_index(prompt)
            .filter(|index| self.entries[*index].role == TranscriptRole::User)
        else {
            return false;
        };
        for (offset, entry) in self.entries[start..].iter_mut().enumerate() {
            if entry.role == TranscriptRole::User {
                entry.run_result = Some(RunResult {
                    duration_ms: result.duration_ms.filter(|_| offset == 0),
                    ..result
                });
            }
        }
        true
    }

    pub fn complete_message_with_cost(
        &mut self,
        turn: u64,
        content: String,
        cost: Option<crate::web_search::MessageCost>,
    ) -> Option<TranscriptEntryId> {
        if cost.is_some() {
            let id = self.response_for_turn(turn);
            let entry = self.entry_mut(id);
            entry.cost = cost;
            Self::bump_revision(entry);
        }
        self.complete_message(turn, content)
    }

    pub fn complete_message(&mut self, turn: u64, content: String) -> Option<TranscriptEntryId> {
        self.completed_response = None;
        if content.is_empty()
            && self.active_response.is_none()
            && (self.started_turn == Some(turn) || self.started_turn.is_none())
            && self.pending_response.is_none()
        {
            if self.started_turn == Some(turn) {
                self.started_turn = None;
            }
            return None;
        }
        let entry_id = self.response_for_turn(turn);
        let entry = self.entry_mut(entry_id);
        if entry.finish_thinking() {
            Self::bump_revision(entry);
        }
        // A paced reply keeps revealing the final text after its shown prefix, and becomes
        // `Complete` once it is all shown. A final text that rewrites the shown prefix is
        // shown whole at once instead.
        if !entry.unrevealed.is_empty()
            && content.len() > entry.content.len()
            && content.starts_with(entry.content.as_str())
        {
            entry.unrevealed = content[entry.content.len()..].to_owned();
            entry.completes_after_reveal = true;
            Self::bump_revision(entry);
            self.revealing = Some(entry_id);
            self.bump_generation();
        } else if entry.content != content || entry.state != TranscriptEntryState::Complete {
            entry.unrevealed.clear();
            entry.completes_after_reveal = false;
            if entry.content != content {
                entry.layout_epoch = entry
                    .layout_epoch
                    .checked_add(1)
                    .expect("transcript layout epoch exhausted");
            }
            entry.content = content;
            entry.state = TranscriptEntryState::Complete;
            Self::bump_revision(entry);
            if self.revealing == Some(entry_id) {
                self.revealing = None;
            }
            self.bump_generation();
        }
        self.completed_response = Some(entry_id);
        if self.active_response == Some((turn, entry_id)) {
            self.active_response = None;
        }
        if self.started_turn == Some(turn) {
            self.started_turn = None;
        }
        Some(entry_id)
    }

    pub(crate) fn has_unresolved_tool_call(&self, call_id: &str) -> bool {
        self.call_entries
            .get(call_id)
            .is_some_and(|binding| !binding.resolved)
    }

    #[cfg(test)]
    pub(crate) fn has_unresolved_tool_calls(&self) -> bool {
        self.call_entries.values().any(|binding| !binding.resolved)
    }

    /// The tool card a persisted message was drawn into, live or from history.
    pub fn tool_entry_with_origin(&self, durable_entry_id: &str) -> Option<TranscriptEntryId> {
        self.entries
            .iter()
            .find(|entry| {
                entry.tool_card().is_some()
                    && entry
                        .live_message_origins
                        .iter()
                        .chain(&entry.durable_entry_ids)
                        .any(|origin| origin == durable_entry_id)
            })
            .map(|entry| entry.id)
    }

    pub fn tool_entry_for_call(&self, call_id: &str) -> Option<TranscriptEntryId> {
        self.call_entries
            .get(call_id)
            .map(|binding| binding.entry_id)
    }

    pub fn observe_tool_call(&mut self, input: ToolCallInput) -> TranscriptEntryId {
        self.observe_tool_call_from(input, ToolCallSource::Live)
    }

    pub(crate) fn observe_historical_tool_call(
        &mut self,
        input: ToolCallInput,
    ) -> TranscriptEntryId {
        self.observe_tool_call_from(input, ToolCallSource::Historical)
    }

    fn observe_tool_call_from(
        &mut self,
        input: ToolCallInput,
        source: ToolCallSource,
    ) -> TranscriptEntryId {
        let entry_id = self.ensure_tool_entry(&input, ToolStatus::Requested, source);
        if source == ToolCallSource::Live {
            let entry = self.entry_mut(entry_id);
            entry.running_since.get_or_insert_with(Instant::now);
        }
        self.update_pending_detail_tracking(entry_id);
        entry_id
    }

    /// Show a proxied call's card as the tool the backend resolved it to. Returns
    /// whether the card changed; a call with no open card is left alone.
    pub fn observe_tool_target(&mut self, resolved: &ToolCallInput) -> bool {
        let Some(binding) = self.call_entries.get(&resolved.call_id).copied() else {
            return false;
        };
        if binding.resolved || binding.kind != ToolBindingKind::Tool {
            return false;
        }
        let changed = match &mut self.entry_mut(binding.entry_id).kind {
            TranscriptEntryKind::Tool(card) => card.adopt_target(resolved),
            _ => unreachable!("tool binding must target a tool card"),
        };
        if changed {
            self.update_pending_detail_tracking(binding.entry_id);
            self.bump_card(binding.entry_id);
        }
        changed
    }

    pub fn observe_approval_requested(&mut self, input: ToolCallInput) -> TranscriptEntryId {
        let entry_id =
            self.ensure_tool_entry(&input, ToolStatus::AwaitingApproval, ToolCallSource::Live);
        // The wait for the user is timed from here, or from the call if it came first;
        // granting the approval restarts the clock for the run itself.
        self.entry_mut(entry_id)
            .running_since
            .get_or_insert_with(Instant::now);
        self.update_pending_detail_tracking(entry_id);
        let Some(binding) = self.call_entries.get(&input.call_id).copied() else {
            return entry_id;
        };
        if binding.resolved {
            self.touch_resolved_tool_binding(&input.call_id);
            return entry_id;
        }
        let changed = match self.entry_mut(entry_id).kind {
            TranscriptEntryKind::Tool(ref mut card) => card.approval_requested(),
            TranscriptEntryKind::Process(ref mut card) => {
                let ToolBindingKind::Process(operation) = binding.kind else {
                    unreachable!("process card binding must target a process operation")
                };
                card.approval_requested(operation, binding.sequence)
            }
            TranscriptEntryKind::Message => unreachable!("tool binding must target a card"),
        };
        if changed {
            self.bump_card(entry_id);
        }
        entry_id
    }

    /// Mark the call's audit without changing any human approval state.
    pub fn observe_auto_approved(&mut self, call_id: &str) {
        let Some(binding) = self.call_entries.get(call_id).copied() else {
            return;
        };
        if let TranscriptEntryKind::Tool(card) = &mut self.entry_mut(binding.entry_id).kind {
            card.auto_approved = true;
            self.bump_card(binding.entry_id);
        }
    }

    /// Preserve the backend's bounded assessment without changing approval state.
    pub fn observe_approval_note(&mut self, call_id: &str, note: Option<&str>) {
        let Some(note) = note else {
            return;
        };
        let Some(binding) = self.call_entries.get(call_id).copied() else {
            return;
        };
        if let TranscriptEntryKind::Tool(card) = &mut self.entry_mut(binding.entry_id).kind {
            let note = crate::text_sanitize::sanitize_control_text(note);
            card.approval_note = Some(crate::tool_cards::BoundedText::head(&note, 2_000, 1).text);
            self.bump_card(binding.entry_id);
        }
    }

    pub fn observe_approval_resolved(
        &mut self,
        call_id: &str,
        approved: bool,
        reason: Option<&str>,
    ) -> Option<TranscriptEntryId> {
        let binding = *self.call_entries.get(call_id)?;
        if binding.resolved {
            self.touch_resolved_tool_binding(call_id);
            return Some(binding.entry_id);
        }
        let changed = match binding.kind {
            ToolBindingKind::Tool => {
                let entry = self.entry_mut(binding.entry_id);
                let TranscriptEntryKind::Tool(card) = &mut entry.kind else {
                    unreachable!("tool binding must target a tool card")
                };
                card.approval_resolved(approved, reason)
            }
            ToolBindingKind::Process(operation) => {
                let entry = self.entry_mut(binding.entry_id);
                let TranscriptEntryKind::Process(card) = &mut entry.kind else {
                    unreachable!("process binding must target a process card")
                };
                if approved {
                    card.approve(operation, binding.sequence)
                } else {
                    card.deny(operation, reason, binding.sequence)
                }
            }
        };
        if changed {
            if approved {
                self.entry_mut(binding.entry_id).running_since = Some(Instant::now());
            }
            self.bump_card(binding.entry_id);
        }
        self.update_pending_detail_tracking(binding.entry_id);
        if !approved && changed {
            self.mark_tool_binding_resolved(call_id);
        }
        Some(binding.entry_id)
    }

    /// Shows a running call's latest output on its card; returns whether it changed.
    pub fn observe_tool_progress(&mut self, call_id: &str, progress: &ToolProgressInput) -> bool {
        let Some(binding) = self.call_entries.get(call_id).copied() else {
            return false;
        };
        if binding.resolved || binding.kind != ToolBindingKind::Tool {
            return false;
        }
        let entry = self.entry_mut(binding.entry_id);
        let TranscriptEntryKind::Tool(card) = &mut entry.kind else {
            unreachable!("tool binding must target a tool card")
        };
        let changed = card.apply_progress(progress);
        if changed {
            self.bump_card(binding.entry_id);
        }
        changed
    }

    pub fn append_user_shell_command(
        &mut self,
        command_id: &str,
        command: &str,
    ) -> TranscriptEntryId {
        self.prepare_non_message_entry();
        let entry_id = self.push_card(TranscriptEntryKind::Tool(Box::new(
            ToolCardSnapshot::user_shell(command_id, command),
        )));
        self.entry_mut(entry_id).running_since = Some(Instant::now());
        entry_id
    }

    pub fn observe_user_shell_progress(
        &mut self,
        entry_id: TranscriptEntryId,
        progress: &ToolProgressInput,
    ) -> bool {
        if self.entry_index(entry_id).is_none() {
            return false;
        }
        let changed = {
            let entry = self.entry_mut(entry_id);
            let TranscriptEntryKind::Tool(card) = &mut entry.kind else {
                return false;
            };
            card.apply_progress(progress)
        };
        if changed {
            self.bump_card(entry_id);
        }
        changed
    }

    #[allow(clippy::too_many_arguments)]
    pub fn observe_user_shell_completed(
        &mut self,
        entry_id: TranscriptEntryId,
        exit_code: Option<i64>,
        output: &str,
        truncated: bool,
        timed_out: bool,
        cancelled: bool,
        duration_ms: u64,
        error: Option<&str>,
    ) -> bool {
        if self.entry_index(entry_id).is_none() {
            return false;
        }
        let changed = {
            let entry = self.entry_mut(entry_id);
            let TranscriptEntryKind::Tool(card) = &mut entry.kind else {
                return false;
            };
            card.apply_user_shell_result(
                exit_code,
                output,
                truncated,
                timed_out,
                cancelled,
                duration_ms,
                error,
            )
        };
        if changed {
            self.bump_card(entry_id);
        }
        changed
    }

    pub fn set_user_shell_attached(&mut self, entry_id: TranscriptEntryId, attached: bool) -> bool {
        if self.entry_index(entry_id).is_none() {
            return false;
        }
        let changed = {
            let entry = self.entry_mut(entry_id);
            let TranscriptEntryKind::Tool(card) = &mut entry.kind else {
                return false;
            };
            if !card.user_shell || card.attached_to_prompt == attached {
                false
            } else {
                card.attached_to_prompt = attached;
                true
            }
        };
        if changed {
            self.bump_card(entry_id);
        }
        changed
    }

    /// Apply a live update from a running codemode script to its card.
    ///
    /// `parent_call_id` names the script's own call; its child calls are displayed
    /// inside that card rather than bound to entries. An update for
    /// a script that is unknown, not a script, or already finished is ignored.
    /// Returns whether the card changed.
    pub fn observe_script_call(
        &mut self,
        parent_call_id: &str,
        update: impl FnOnce(&mut crate::script_card::ScriptCard) -> bool,
    ) -> bool {
        let Some(binding) = self.call_entries.get(parent_call_id).copied() else {
            return false;
        };
        if binding.resolved || binding.kind != ToolBindingKind::Tool {
            return false;
        }
        let entry = self.entry_mut(binding.entry_id);
        let TranscriptEntryKind::Tool(card) = &mut entry.kind else {
            unreachable!("tool binding must target a tool card")
        };
        if card.status.terminal() {
            return false;
        }
        let Some(script) = card.script.as_deref_mut() else {
            return false;
        };
        let changed = update(script);
        if changed {
            self.bump_card(binding.entry_id);
        }
        changed
    }

    /// Whether a live script card already displays this child call's raw id.
    pub(crate) fn has_live_script_call(&self, call_id: &str) -> bool {
        self.entries.iter().any(|entry| {
            entry.tool_card().is_some_and(|card| {
                !card.status.terminal()
                    && card.script.as_ref().is_some_and(|script| {
                        script.calls.iter().any(|call| call.call_id == call_id)
                    })
            })
        })
    }

    /// Whether this live parent card displays the child call's raw id.
    pub(crate) fn has_live_script_child(&self, parent_call_id: &str, call_id: &str) -> bool {
        self.tool_entry_for_call(parent_call_id)
            .and_then(|id| self.entry(id))
            .and_then(|entry| entry.tool_card())
            .is_some_and(|card| {
                !card.status.terminal()
                    && card.script.as_ref().is_some_and(|script| {
                        script.calls.iter().any(|call| call.call_id == call_id)
                    })
            })
    }

    /// Close a background process's card when the backend says it stopped on its own.
    ///
    /// The card is created when nothing polled the process, so the exit still shows
    /// as a row, labelled from the call that started it. A card that call did not
    /// label takes `command_label`, the command the backend reported with the exit,
    /// unless it is empty. Returns None when the process cannot be tracked.
    pub fn observe_process_ended(
        &mut self,
        process_id: &str,
        command_label: &str,
        ended: ProcessDisplayState,
        exit_code: Option<i32>,
        duration_ms: u64,
    ) -> Option<TranscriptEntryId> {
        // A process ends on its own clock, often while the model is replying, so this
        // leaves the active response open: its next delta must not start a new row.
        //
        // History keys a card by the identity its result carried and a live call by
        // the raw id, so a session reopened while the process ran may hold either.
        let historical = self
            .process_entries
            .get(&bounded_identity(process_id))
            .copied();
        let live = if historical.is_none() || self.process_entries.contains_key(process_id) {
            self.process_entry_for(process_id)
        } else {
            None
        };
        for entry_id in [live, historical].into_iter().flatten() {
            let TranscriptEntryKind::Process(card) = &mut self.entry_mut(entry_id).kind else {
                unreachable!("process index must target a process card")
            };
            card.display_state = ended;
            card.exit_code = exit_code;
            card.elapsed_ms = Some(duration_ms);
            if card.task_label.is_none() && !command_label.is_empty() {
                card.task_label = Some(command_label.to_owned());
            }
            self.bump_card(entry_id);
        }
        live.or(historical)
    }

    /// Close every process card still reading running whose process `is_running`
    /// says the backend no longer runs, as after a restart.
    pub fn close_stopped_process_cards(&mut self, is_running: impl Fn(&str) -> bool) {
        let stopped: Vec<TranscriptEntryId> = self
            .entries
            .iter()
            .filter_map(|entry| match &entry.kind {
                TranscriptEntryKind::Process(card)
                    if card.display_state == ProcessDisplayState::Running
                        && !is_running(&card.process_id) =>
                {
                    Some(entry.id)
                }
                _ => None,
            })
            .collect();
        for entry_id in stopped {
            let TranscriptEntryKind::Process(card) = &mut self.entry_mut(entry_id).kind else {
                unreachable!("the entry was just read as a process card")
            };
            card.display_state = ProcessDisplayState::Gone;
            self.bump_card(entry_id);
        }
    }

    pub fn observe_tool_result(&mut self, input: ToolResultInput) -> TranscriptEntryId {
        self.apply_tool_result(&input)
    }

    pub(crate) fn apply_tool_result(&mut self, input: &ToolResultInput) -> TranscriptEntryId {
        let Some(binding) = self.call_entries.get(&input.call_id).copied() else {
            self.prepare_non_message_entry();
            let card = ToolCardSnapshot::result_without_request(input);
            let entry_id = self.push_card(TranscriptEntryKind::Tool(Box::new(card)));
            let binding = self.new_tool_binding(entry_id, ToolBindingKind::Tool, true);
            self.insert_tool_binding(input.call_id.clone(), binding);
            return entry_id;
        };
        if binding.resolved {
            self.touch_resolved_tool_binding(&input.call_id);
            return binding.entry_id;
        }
        let changed = match binding.kind {
            ToolBindingKind::Tool => {
                let entry = self.entry_mut(binding.entry_id);
                let TranscriptEntryKind::Tool(card) = &mut entry.kind else {
                    unreachable!("tool binding must target a tool card")
                };
                card.apply_result(input)
            }
            ToolBindingKind::Process(operation) => {
                let entry = self.entry_mut(binding.entry_id);
                let TranscriptEntryKind::Process(card) = &mut entry.kind else {
                    unreachable!("process binding must target a process card")
                };
                if input.process_id.is_none()
                    && input.process_state.as_deref() == Some("cancelled")
                    && input.output == INTERRUPTED_TOOL_RESULT_TEXT
                {
                    card.interrupt(operation, binding.sequence)
                } else if input
                    .process_id
                    .as_deref()
                    .is_some_and(|process_id| process_id != card.process_id)
                {
                    card.observe(
                        operation,
                        &ToolResultInput {
                            output: String::new(),
                            output_source_bytes: 0,
                            output_source_lines: 0,
                            output_projection_cut_mid_line: false,
                            process_state: None,
                            process_error: Some(
                                "tool result referenced a different process".into(),
                            ),
                            recovery_hint: None,
                            stdout: None,
                            stdout_source_bytes: 0,
                            stderr: None,
                            stderr_source_bytes: 0,
                            truncated: false,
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
                            is_error: true,
                            ..input.clone()
                        },
                        binding.sequence,
                    )
                } else if input.process_id.is_none() {
                    let preserve_bound_error = input.is_error
                        && (!input.output.is_empty()
                            || input
                                .process_error
                                .as_deref()
                                .is_some_and(|error| !error.is_empty())
                            || input
                                .recovery_hint
                                .as_deref()
                                .is_some_and(|hint| !hint.is_empty()));
                    let promoted_recovery_hint = preserve_bound_error
                        && input.process_error.is_none()
                        && input.output.is_empty()
                        && input.recovery_hint.is_some();
                    let process_error = if preserve_bound_error {
                        input.process_error.clone().or_else(|| {
                            promoted_recovery_hint
                                .then(|| input.recovery_hint.clone())
                                .flatten()
                        })
                    } else {
                        Some("tool result did not identify its process".into())
                    };
                    card.observe(
                        operation,
                        &ToolResultInput {
                            output: if preserve_bound_error {
                                input.output.clone()
                            } else {
                                String::new()
                            },
                            output_source_bytes: if preserve_bound_error {
                                input.output_source_bytes
                            } else {
                                0
                            },
                            output_source_lines: if preserve_bound_error {
                                input.output_source_lines
                            } else {
                                0
                            },
                            output_projection_cut_mid_line: preserve_bound_error
                                && input.output_projection_cut_mid_line,
                            process_state: None,
                            process_error,
                            recovery_hint: (preserve_bound_error && !promoted_recovery_hint)
                                .then(|| input.recovery_hint.clone())
                                .flatten(),
                            stdout: None,
                            stdout_source_bytes: 0,
                            stderr: None,
                            stderr_source_bytes: 0,
                            truncated: preserve_bound_error && input.truncated,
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
                            is_error: true,
                            ..input.clone()
                        },
                        binding.sequence,
                    )
                } else {
                    card.observe(operation, input, binding.sequence)
                }
            }
        };
        if changed {
            self.bump_card(binding.entry_id);
        }
        self.update_pending_detail_tracking(binding.entry_id);
        self.mark_tool_binding_resolved(&input.call_id);
        binding.entry_id
    }

    pub fn settle_unresolved_tools(&mut self, reason: &str) {
        let mut unresolved = self
            .call_entries
            .iter()
            .filter(|(_, binding)| !binding.resolved)
            .map(|(call_id, binding)| (binding.sequence, call_id.clone()))
            .collect::<Vec<_>>();
        unresolved.sort_unstable_by_key(|(sequence, _)| *sequence);
        for (_, call_id) in unresolved {
            let binding = *self.call_entries.get(&call_id).expect("binding exists");
            let changed = match binding.kind {
                ToolBindingKind::Tool => {
                    let entry = self.entry_mut(binding.entry_id);
                    let TranscriptEntryKind::Tool(card) = &mut entry.kind else {
                        unreachable!("tool binding must target a tool card")
                    };
                    card.cancel(reason)
                }
                ToolBindingKind::Process(operation) => {
                    let entry = self.entry_mut(binding.entry_id);
                    let TranscriptEntryKind::Process(card) = &mut entry.kind else {
                        unreachable!("process binding must target a process card")
                    };
                    card.interrupt(operation, binding.sequence)
                }
            };
            if changed {
                self.bump_card(binding.entry_id);
            }
            self.update_pending_detail_tracking(binding.entry_id);
            self.mark_tool_binding_resolved(&call_id);
        }
    }

    pub fn finish_active_response(&mut self) {
        // A finished run shows its whole reply, so the idle footer never sits beside a
        // reply that is still being revealed.
        self.flush_reveal();
        self.completed_response = None;
        self.started_turn = None;
        let entry_id = self
            .active_response
            .take()
            .map(|(_, entry_id)| entry_id)
            .or_else(|| self.pending_response.take());
        if let Some(entry_id) = entry_id {
            self.set_entry_state(entry_id, TranscriptEntryState::Complete);
        }
    }

    pub fn is_streaming_text(&self) -> bool {
        self.active_response.is_some_and(|(_, entry_id)| {
            self.entry(entry_id)
                .is_some_and(|entry| entry.state == TranscriptEntryState::Streaming)
        })
    }

    pub fn latest_user_text(&self) -> Option<&str> {
        self.entries
            .iter()
            .rev()
            .find(|entry| {
                entry.role == TranscriptRole::User
                    && matches!(entry.kind, TranscriptEntryKind::Message)
            })
            .map(|entry| entry.content.as_str())
    }

    pub fn latest_assistant_entry(&self) -> Option<&TranscriptEntry> {
        self.entries.iter().rev().find(|entry| {
            entry.role == TranscriptRole::Assistant
                && matches!(entry.kind, TranscriptEntryKind::Message)
        })
    }

    pub fn latest_assistant_text(&self) -> Option<&str> {
        self.latest_assistant_entry()
            .map(|entry| entry.content.as_str())
    }

    fn ensure_tool_entry(
        &mut self,
        input: &ToolCallInput,
        initial_status: ToolStatus,
        source: ToolCallSource,
    ) -> TranscriptEntryId {
        if let Some(binding) = self.call_entries.get(&input.call_id).copied() {
            if binding.resolved {
                self.touch_resolved_tool_binding(&input.call_id);
                self.prepare_non_message_entry();
                let mut card = ToolCardSnapshot::requested(input, initial_status);
                card.cancel("call ID was reused; result correlation is ambiguous");
                return self.push_card(TranscriptEntryKind::Tool(Box::new(card)));
            } else {
                if binding.kind == ToolBindingKind::Tool {
                    let changed = {
                        let entry = self.entry_mut(binding.entry_id);
                        let TranscriptEntryKind::Tool(card) = &mut entry.kind else {
                            unreachable!("tool binding must target a tool card")
                        };
                        card.enrich_call(input)
                    };
                    if changed {
                        self.bump_card(binding.entry_id);
                    }
                } else {
                    let ToolBindingKind::Process(operation) = binding.kind else {
                        unreachable!("non-tool binding must target a process operation")
                    };
                    let incoming = process_call_identity(&input.name, &input.arguments);
                    let (conflicts, changed) = {
                        let entry = self.entry_mut(binding.entry_id);
                        let TranscriptEntryKind::Process(card) = &mut entry.kind else {
                            unreachable!("process binding must target a process card")
                        };
                        let conflicts = incoming.as_ref().is_none_or(|identity| {
                            identity.operation != operation
                                || identity.process_id != card.process_id
                        });
                        let changed = conflicts && card.conflict(operation, binding.sequence);
                        (conflicts, changed)
                    };
                    if changed {
                        self.bump_card(binding.entry_id);
                    }
                    if conflicts {
                        self.mark_tool_binding_resolved(&input.call_id);
                    }
                }
                return binding.entry_id;
            }
        }

        // Record the response boundary before a poll can reuse an earlier card.
        // Enrichment and late results for existing calls must leave newer replies alone.
        if let Some(id) = self
            .active_response
            .map(|(_, id)| id)
            .or(self.completed_response)
        {
            let reply = self.entry_mut(id);
            reply.called_tools = true;
            Self::bump_revision(reply);
        }
        self.prepare_non_message_entry();
        if !self.prepare_unresolved_tool_binding(&input.call_id) {
            let mut card = ToolCardSnapshot::requested(input, initial_status);
            card.cancel("too many concurrent tool calls to track");
            return self.push_card(TranscriptEntryKind::Tool(Box::new(card)));
        }
        if let Some(ProcessCallIdentity {
            process_id,
            operation,
        }) = process_call_identity(&input.name, &input.arguments)
        {
            if let Some(entry_id) = self.process_entry_for(&process_id) {
                let historical_sequence = self.entry(entry_id).and_then(|entry| {
                    entry.history_group.and_then(|_| {
                        entry.process_card().map(|card| {
                            (
                                card.next_historical_sequence(),
                                entry.history_calls.is_empty(),
                            )
                        })
                    })
                });
                if let Some((sequence, history_calls_resolved)) = historical_sequence {
                    if history_calls_resolved {
                        let entry = self.entry_mut(entry_id);
                        let TranscriptEntryKind::Process(card) = &mut entry.kind else {
                            unreachable!("process index must target a process card")
                        };
                        card.release_historical_sequence();
                    } else {
                        self.next_tool_sequence = self.next_tool_sequence.max(sequence);
                    }
                    if source == ToolCallSource::Live {
                        self.promote_history_entry_to_live(entry_id);
                    }
                }
                let binding =
                    self.new_tool_binding(entry_id, ToolBindingKind::Process(operation), false);
                let changed = {
                    let entry = self.entry_mut(entry_id);
                    let TranscriptEntryKind::Process(card) = &mut entry.kind else {
                        unreachable!("process index must target a process card")
                    };
                    card.begin(operation, binding.sequence)
                };
                if changed {
                    self.bump_card(entry_id);
                }
                self.insert_tool_binding(input.call_id.clone(), binding);
                return entry_id;
            }
        }

        let mut card = ToolCardSnapshot::requested(input, initial_status);
        card.call_sequence = self.next_tool_sequence;
        let entry_id = self.push_card(TranscriptEntryKind::Tool(Box::new(card)));
        let binding = self.new_tool_binding(entry_id, ToolBindingKind::Tool, false);
        self.insert_tool_binding(input.call_id.clone(), binding);
        entry_id
    }

    fn update_pending_detail_tracking(&mut self, entry_id: TranscriptEntryId) {
        if let Some(previous) = self.pending_detail_sources.remove(&entry_id) {
            self.pending_detail_source_bytes =
                self.pending_detail_source_bytes.saturating_sub(previous);
            self.pending_detail_order
                .retain(|candidate| *candidate != entry_id);
        }
        let source_bytes = self
            .entry(entry_id)
            .and_then(TranscriptEntry::tool_card)
            .filter(|card| card.detail_source.is_pending_payload())
            .map_or(0, |card| card.detail_source.retained_bytes());
        if source_bytes > 0 {
            self.pending_detail_sources.insert(entry_id, source_bytes);
            self.pending_detail_order.push_back(entry_id);
            self.pending_detail_source_bytes = self
                .pending_detail_source_bytes
                .saturating_add(source_bytes);
        }

        while self.pending_detail_sources.len() > MAX_PENDING_DETAIL_SOURCES
            || self.pending_detail_source_bytes > MAX_PENDING_DETAIL_SOURCE_BYTES
        {
            let Some(oldest) = self.pending_detail_order.pop_front() else {
                break;
            };
            let Some(removed_bytes) = self.pending_detail_sources.remove(&oldest) else {
                continue;
            };
            self.pending_detail_source_bytes = self
                .pending_detail_source_bytes
                .saturating_sub(removed_bytes);
            {
                let entry = self.entry_mut(oldest);
                let TranscriptEntryKind::Tool(card) = &mut entry.kind else {
                    unreachable!("pending detail source must belong to a tool card")
                };
                card.detail_source =
                    ToolDetailSource::Unavailable(DetailUnavailableReason::RetentionPressure);
            }
            self.bump_card(oldest);
        }
        debug_assert!(self.pending_detail_sources.len() <= MAX_PENDING_DETAIL_SOURCES);
        debug_assert!(self.pending_detail_source_bytes <= MAX_PENDING_DETAIL_SOURCE_BYTES);
    }

    fn new_tool_binding(
        &mut self,
        entry_id: TranscriptEntryId,
        kind: ToolBindingKind,
        resolved: bool,
    ) -> ToolBinding {
        let sequence = self.next_tool_sequence;
        self.next_tool_sequence = self
            .next_tool_sequence
            .checked_add(1)
            .expect("tool lifecycle sequence exhausted");
        ToolBinding {
            entry_id,
            kind,
            resolved,
            sequence,
        }
    }

    fn insert_tool_binding(&mut self, call_id: String, binding: ToolBinding) {
        self.call_index_bytes = self.call_index_bytes.saturating_add(call_id.len());
        if binding.resolved {
            self.resolved_call_order.push_back(call_id.clone());
        }
        self.call_entries.insert(call_id, binding);
        self.evict_resolved_tool_bindings();
        debug_assert!(
            self.history_projection_processes.is_some()
                || self.call_entries.len() <= MAX_CALL_INDEX_ENTRIES
        );
        debug_assert!(
            self.history_projection_processes.is_some()
                || self.call_index_bytes <= MAX_CALL_INDEX_BYTES
        );
    }

    fn prepare_unresolved_tool_binding(&mut self, call_id: &str) -> bool {
        if self.history_projection_processes.is_some() {
            return true;
        }
        while self.call_entries.len().saturating_add(1) > MAX_CALL_INDEX_ENTRIES
            || self.call_index_bytes.saturating_add(call_id.len()) > MAX_CALL_INDEX_BYTES
        {
            if !self.evict_oldest_resolved_tool_binding() {
                return false;
            }
        }
        true
    }

    fn mark_tool_binding_resolved(&mut self, call_id: &str) {
        let Some(binding) = self.call_entries.get_mut(call_id) else {
            return;
        };
        if binding.resolved {
            return;
        }
        binding.resolved = true;
        let entry_id = binding.entry_id;
        let next_sequence = self.next_tool_sequence;
        if let TranscriptEntryKind::Tool(card) = &mut self.entry_mut(entry_id).kind {
            card.finished_before = Some(next_sequence);
        }
        self.resolved_call_order.push_back(call_id.to_owned());
        self.evict_resolved_tool_bindings();
    }

    fn touch_resolved_tool_binding(&mut self, call_id: &str) {
        if self.history_projection_processes.is_some() {
            return;
        }
        self.resolved_call_order
            .retain(|candidate| candidate != call_id);
        self.resolved_call_order.push_back(call_id.to_owned());
    }

    fn evict_resolved_tool_bindings(&mut self) {
        if self.history_projection_processes.is_some() {
            return;
        }
        while self.call_entries.len() > MAX_CALL_INDEX_ENTRIES
            || self.call_index_bytes > MAX_CALL_INDEX_BYTES
        {
            if !self.evict_oldest_resolved_tool_binding() {
                break;
            }
        }
    }

    fn evict_oldest_resolved_tool_binding(&mut self) -> bool {
        while let Some(call_id) = self.resolved_call_order.pop_front() {
            if self
                .call_entries
                .get(&call_id)
                .is_some_and(|binding| binding.resolved)
            {
                self.remove_tool_binding(&call_id);
                return true;
            }
        }
        false
    }

    fn remove_tool_binding(&mut self, call_id: &str) {
        if self.call_entries.remove(call_id).is_some() {
            self.call_index_bytes = self.call_index_bytes.saturating_sub(call_id.len());
        }
        self.resolved_call_order
            .retain(|candidate| candidate != call_id);
    }

    /// The card that shows a background process: its process card once the agent
    /// has polled it, otherwise the `bash` call that started it. Cards name the
    /// process raw or as an identity.
    pub fn process_card(&self, process_id: &str) -> Option<TranscriptEntryId> {
        let names = |id: &str| id == process_id || identity_for_display(id) == process_id;
        let polled = self.entries.iter().find_map(|entry| match &entry.kind {
            TranscriptEntryKind::Process(card) if names(&card.process_id) => Some(entry.id),
            _ => None,
        });
        polled.or_else(|| {
            self.entries.iter().find_map(|entry| {
                let card = entry.tool_card()?;
                card.process_id
                    .as_deref()
                    .is_some_and(names)
                    .then_some(entry.id)
            })
        })
    }

    fn process_launch(&self, process_id: &str) -> Option<&ToolCardSnapshot> {
        self.entries.iter().rev().find_map(|entry| {
            let card = entry.tool_card()?;
            // Projected polls carry the bounded identity; exit events carry the raw id.
            let id = card.process_id.as_deref()?;
            (id == process_id || identity_for_display(id) == process_id).then_some(card)
        })
    }

    fn push_process_card(&mut self, process_id: &str) -> TranscriptEntryId {
        let mut card = ProcessCardSnapshot::new(process_id.to_owned());
        if let Some(launch) = self.process_launch(process_id) {
            card.task_label = Some(launch.display_arguments());
            card.launch_kind = Some(launch.activity_kind());
            card.launch_sequence = Some(launch.call_sequence);
        }
        self.push_card(TranscriptEntryKind::Process(Box::new(card)))
    }

    fn process_entry_for(&mut self, process_id: &str) -> Option<TranscriptEntryId> {
        if let Some(processes) = &self.history_projection_processes {
            let entry_id = if let Some(entry_id) = processes.get(process_id) {
                *entry_id
            } else {
                if identity_for_display(process_id).len() > MAX_TRACKED_PROCESS_ID_BYTES {
                    return None;
                }
                let entry_id = self.push_process_card(process_id);
                self.history_projection_processes
                    .as_mut()
                    .expect("history projection is active")
                    .insert(process_id.to_owned(), entry_id);
                entry_id
            };
            // Only this bounded recency queue survives projection; all historical cards
            // remain addressable in the temporary map regardless of their last activity.
            self.process_order
                .retain(|candidate| candidate != process_id);
            self.process_order.push_back(process_id.to_owned());
            if self.process_order.len() > MAX_PROCESS_INDEX_ENTRIES {
                self.process_order.pop_front();
            }
            return Some(entry_id);
        }

        if let Some(entry_id) = self.process_entries.get(process_id).copied() {
            self.process_order
                .retain(|candidate| candidate != process_id);
            self.process_order.push_back(process_id.to_owned());
            return Some(entry_id);
        }
        if identity_for_display(process_id).len() > MAX_TRACKED_PROCESS_ID_BYTES {
            return None;
        }
        while self.process_entries.len().saturating_add(1) > MAX_PROCESS_INDEX_ENTRIES
            || self.process_index_bytes.saturating_add(process_id.len()) > MAX_PROCESS_INDEX_BYTES
        {
            if !self.evict_oldest_terminal_process() {
                return None;
            }
        }
        let entry_id = self.push_process_card(process_id);
        self.process_entries.insert(process_id.to_owned(), entry_id);
        self.process_order.push_back(process_id.to_owned());
        self.process_index_bytes = self.process_index_bytes.saturating_add(process_id.len());
        Some(entry_id)
    }

    fn evict_oldest_terminal_process(&mut self) -> bool {
        let candidates = self.process_order.len();
        for _ in 0..candidates {
            let Some(process_id) = self.process_order.pop_front() else {
                return false;
            };
            let Some(entry_id) = self.process_entries.get(&process_id).copied() else {
                continue;
            };
            let has_unresolved_call = self.call_entries.values().any(|binding| {
                binding.entry_id == entry_id
                    && matches!(binding.kind, ToolBindingKind::Process(_))
                    && !binding.resolved
            });
            let terminal = self
                .entry(entry_id)
                .and_then(TranscriptEntry::process_card)
                .is_some_and(|card| card.display_state.evictable());
            if terminal && !has_unresolved_call {
                self.process_entries.remove(&process_id);
                self.process_index_bytes =
                    self.process_index_bytes.saturating_sub(process_id.len());
                return true;
            }
            self.process_order.push_back(process_id);
        }
        false
    }

    fn prepare_non_message_entry(&mut self) {
        self.finish_active_response();
    }

    fn response_for_turn(&mut self, turn: u64) -> TranscriptEntryId {
        match self.active_response {
            Some((active_turn, entry_id)) if active_turn == turn => entry_id,
            Some(_) => {
                self.finish_active_response();
                self.allocate_response(turn)
            }
            None => self.allocate_response(turn),
        }
    }

    fn allocate_response(&mut self, turn: u64) -> TranscriptEntryId {
        let entry_id = self.pending_response.take().unwrap_or_else(|| {
            self.push_message(
                TranscriptRole::Assistant,
                String::new(),
                TranscriptEntryState::Pending,
            )
        });
        self.started_turn = None;
        self.active_response = Some((turn, entry_id));
        self.set_entry_state(entry_id, TranscriptEntryState::Streaming);
        entry_id
    }

    /// Keep all historical processes addressable while projecting the saved transcript.
    pub(crate) fn begin_history_projection(&mut self, count: usize) {
        // Match normal Vec growth so a live reply after resume still has room.
        self.entries.reserve(count.next_power_of_two());
        debug_assert!(self.entries.is_empty());
        self.history_projection_processes = Some(HashMap::new());
    }

    /// Release the temporary history index and restore bounded live process tracking.
    pub(crate) fn finish_history_projection(&mut self, missing_result: &str) {
        // Record only calls still missing results, once. Keeping/removing a growing
        // per-process Vec on every call would make large parallel histories quadratic.
        let mut unresolved = self
            .call_entries
            .iter()
            .filter(|(_, binding)| !binding.resolved)
            .map(|(call_id, binding)| (call_id.clone(), *binding))
            .collect::<Vec<_>>();
        unresolved.sort_unstable_by_key(|(_, binding)| binding.sequence);
        for (call_id, binding) in unresolved {
            self.entry_mut(binding.entry_id)
                .history_calls
                .push(HistoricalCall {
                    call_id,
                    kind: binding.kind,
                    sequence: binding.sequence,
                });
        }
        self.settle_unresolved_tools(missing_result);
        self.complete_history_entries();
        // Polls can collapse many pages into a few cards. Release excess storage
        // while leaving space for the first live entry after resume.
        if self.entries.len() < self.entries.capacity() / 2 {
            self.entries
                .shrink_to((self.entries.len() + 1).next_power_of_two());
        }
        // All bindings are now resolved. Prune directly from the ordered queue rather
        // than repeatedly scanning an unbounded queue through live-cache eviction.
        while self.call_entries.len() > MAX_CALL_INDEX_ENTRIES
            || self.call_index_bytes > MAX_CALL_INDEX_BYTES
        {
            let call_id = self
                .resolved_call_order
                .pop_front()
                .expect("all historical calls are resolved");
            if self.call_entries.remove(&call_id).is_some() {
                self.call_index_bytes = self.call_index_bytes.saturating_sub(call_id.len());
            }
        }
        let processes = self
            .history_projection_processes
            .take()
            .expect("history projection is active");
        // Seed live tracking by recent activity, not a card's first position in history.
        for process_id in self.process_order.iter().rev() {
            if self.process_index_bytes.saturating_add(process_id.len()) > MAX_PROCESS_INDEX_BYTES {
                continue;
            }
            self.process_index_bytes += process_id.len();
            self.process_entries
                .insert(process_id.clone(), processes[process_id]);
        }
        self.process_order
            .retain(|process_id| self.process_entries.contains_key(process_id));
    }

    pub fn mark_history_entries(&mut self, start: usize, durable_entry_id: &str) {
        let group = self.next_history_group;
        self.next_history_group = self
            .next_history_group
            .checked_add(1)
            .expect("history group identifiers exhausted");
        for entry in &mut self.entries[start..] {
            entry.history_group = Some(group);
            if entry.durable_entry_ids.is_empty() {
                let origins = if entry.role == TranscriptRole::Tool {
                    2
                } else {
                    1
                };
                entry.durable_entry_ids.reserve_exact(origins);
            }
            if !entry
                .durable_entry_ids
                .iter()
                .any(|id| id == durable_entry_id)
            {
                entry.durable_entry_ids.push(durable_entry_id.to_owned());
            }
            if let Some(card) = entry.tool_card() {
                entry.history_detail_source = Some(card.detail_source.clone());
            }
        }
    }

    /// Add origins while projecting unique persisted messages in chronological order.
    /// Repeated additions for one message are adjacent, including multi-call messages.
    pub(crate) fn add_history_origin(
        &mut self,
        entry_id: TranscriptEntryId,
        durable_entry_id: &str,
    ) {
        let entry = self.entry_mut(entry_id);
        if entry.durable_entry_ids.last().map(String::as_str) != Some(durable_entry_id) {
            entry.durable_entry_ids.push(durable_entry_id.to_owned());
        }
    }

    pub(crate) fn mark_history_result_projection(
        &mut self,
        entry_id: TranscriptEntryId,
        truncated: bool,
    ) {
        self.entry_mut(entry_id).history_result_projection_truncated = truncated;
    }

    pub(crate) fn record_history_call(&mut self, entry_id: TranscriptEntryId, call_id: &str) {
        let Some(binding) = self.call_entries.get(call_id).copied() else {
            return;
        };
        if binding.entry_id != entry_id {
            return;
        }
        let entry = self.entry_mut(entry_id);
        if !entry
            .history_calls
            .iter()
            .any(|call| call.call_id == call_id)
        {
            entry.history_calls.push(HistoricalCall {
                call_id: call_id.to_owned(),
                kind: binding.kind,
                sequence: binding.sequence,
            });
        }
    }

    pub(crate) fn resolve_history_call(&mut self, entry_id: TranscriptEntryId, call_id: &str) {
        self.entry_mut(entry_id)
            .history_calls
            .retain(|call| call.call_id != call_id);
    }

    pub(crate) fn record_history_pending_result(
        &mut self,
        entry_id: TranscriptEntryId,
        result: ToolResultInput,
    ) {
        self.entry_mut(entry_id).history_pending_result = Some(Box::new(result));
    }

    pub(crate) fn complete_history_entries(&mut self) {
        for entry in &mut self.entries {
            if entry.history_group.is_some() {
                entry.state = TranscriptEntryState::Complete;
            }
        }
    }

    pub(crate) fn durable_entry_id(&self, entry_id: TranscriptEntryId) -> Option<&str> {
        self.entry(entry_id)
            .and_then(|entry| entry.durable_entry_ids.last())
            .map(String::as_str)
    }

    pub(crate) fn has_live_entries(&self) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.history_group.is_none())
    }

    pub fn exact_historical_detail_target(
        &self,
        entry_id: TranscriptEntryId,
    ) -> Option<TranscriptEntryId> {
        let entry = self.entry(entry_id)?;
        entry.tool_card()?;
        let usable_source = matches!(
            entry.history_detail_source,
            Some(
                ToolDetailSource::Edit(_)
                    | ToolDetailSource::Write(_)
                    | ToolDetailSource::Read(_)
                    | ToolDetailSource::Grep(_)
                    | ToolDetailSource::Find
            )
        );
        (usable_source
            && entry.history_result_projection_truncated
            && entry.durable_entry_ids.len() > 1)
            .then_some(entry_id)
    }

    #[cfg(test)]
    pub(crate) fn historical_durable_entry_ids(&self) -> std::collections::BTreeSet<String> {
        self.entries
            .iter()
            .filter(|entry| entry.history_group.is_some())
            .flat_map(|entry| entry.durable_entry_ids.iter().cloned())
            .collect()
    }

    pub(crate) fn represented_durable_entry_ids(&self) -> std::collections::BTreeSet<String> {
        self.entries
            .iter()
            .flat_map(|entry| entry.durable_entry_ids.iter().cloned())
            .collect()
    }

    pub(crate) fn exact_historical_detail(
        &self,
        entry_id: TranscriptEntryId,
        result: &ToolResultInput,
    ) -> Option<ToolDetailPresentation> {
        self.exact_historical_detail_target(entry_id)?;
        let entry = self.entry(entry_id)?;
        let mut card = entry.tool_card()?.clone();
        card.detail_source = entry.history_detail_source.clone()?;
        card.status = ToolStatus::Requested;
        card.apply_result(result);
        let DetailAvailability::LiveRetained(detail) = card.structured_detail else {
            return None;
        };
        Some(detail)
    }

    pub fn prepend_history_page(&mut self, page: &Transcript) -> bool {
        self.insert_history_page(page, 0)
    }

    pub fn append_history_page(&mut self, page: &Transcript) -> bool {
        let index = self
            .entries
            .iter()
            .rposition(|entry| entry.history_group.is_some())
            .map_or(0, |index| index + 1);
        self.insert_history_page(page, index)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn enforce_live_retention(&mut self, protected_entry: Option<TranscriptEntryId>) -> bool {
        let mut removed = false;
        let mut first_removed_index = self.entries.len();
        while self.live_retained_entry_count() > LIVE_TRANSCRIPT_ENTRY_LIMIT
            || self.live_retained_bytes() > LIVE_TRANSCRIPT_BYTE_LIMIT
        {
            let Some(index) = self.entries.iter().position(|entry| {
                let unresolved = self
                    .call_entries
                    .values()
                    .any(|binding| binding.entry_id == entry.id && !binding.resolved);
                entry.history_group.is_none()
                    && !entry.live_retention_omission
                    && entry.state == TranscriptEntryState::Complete
                    && !unresolved
                    && protected_entry != Some(entry.id)
            }) else {
                break;
            };
            self.record_live_eviction(index);
            first_removed_index = first_removed_index.min(index);
            self.entries.remove(index);
            removed = true;
        }
        if !removed {
            return false;
        }

        // Retain the marker identity while it is a reader anchor.
        if self
            .entries
            .iter()
            .any(|entry| entry.live_retention_omission)
        {
            self.rebuild_entry_indexes();
            self.prune_live_origins();
            self.bump_generation();
            return true;
        }
        let index = first_removed_index.min(self.entries.len());
        let id = TranscriptEntryId(self.next_entry_id);
        self.next_entry_id = self
            .next_entry_id
            .checked_add(1)
            .expect("transcript entry identifiers exhausted");
        self.entries.insert(
            index,
            TranscriptEntry {
                id,
                role: TranscriptRole::Assistant,
                content: LIVE_RETENTION_OMISSION_MARKER.into(),
                local_display: None,
                images: Vec::new(),
                thinking: String::new(),
                searches: Vec::new(),
                called_tools: false,
                cost: None,
                run_summary: None,
                moved_to: None,
                moved_from: None,
                run_result: None,
                injected_in_run: false,
                thinking_started: None,
                running_since: None,
                thinking_ms: None,
                state: TranscriptEntryState::Complete,
                kind: TranscriptEntryKind::Message,
                revision: 0,
                layout_epoch: 0,
                history_group: None,
                live_retention_omission: true,
                durable_entry_ids: Vec::new(),
                live_message_origins: Vec::new(),
                history_detail_source: None,
                history_result_projection_truncated: false,
                history_calls: Vec::new(),
                history_pending_result: None,
                unrevealed: String::new(),
                completes_after_reveal: false,
            },
        );
        self.rebuild_entry_indexes();
        self.prune_live_origins();
        self.bump_generation();
        true
    }

    #[cfg(any(test, feature = "test-support"))]
    fn live_retained_entry_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.history_group.is_none() && !entry.live_retention_omission)
            .map(|entry| entry.live_message_origins.len().max(1))
            .sum()
    }

    #[cfg(any(test, feature = "test-support"))]
    fn live_retained_bytes(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.history_group.is_none() && !entry.live_retention_omission)
            .map(TranscriptEntry::retained_bytes)
            .fold(0usize, usize::saturating_add)
            .saturating_add(
                self.live_origins
                    .keys()
                    .map(|origin| {
                        origin
                            .len()
                            .saturating_add(std::mem::size_of::<(String, u64)>())
                    })
                    .sum::<usize>(),
            )
            .saturating_add(
                self.pending_call_origins
                    .iter()
                    .map(|(call, origin)| {
                        call.len()
                            .saturating_add(origin.len())
                            .saturating_add(std::mem::size_of::<(String, String)>())
                    })
                    .sum::<usize>(),
            )
    }

    fn insert_history_page(&mut self, page: &Transcript, index: usize) -> bool {
        if page
            .entries
            .iter()
            .any(|entry| entry.state != TranscriptEntryState::Complete)
        {
            return false;
        }
        self.next_tool_sequence = self.next_tool_sequence.max(page.next_tool_sequence);
        let mut groups = HashMap::new();
        let mut inserted = Vec::with_capacity(page.entries.len());
        for source in &page.entries {
            let mut entry = source.clone();
            entry.local_display = None;
            entry.id = TranscriptEntryId(self.next_entry_id);
            self.next_entry_id = self
                .next_entry_id
                .checked_add(1)
                .expect("transcript entry identifiers exhausted");
            if let Some(source_group) = entry.history_group {
                let group = *groups.entry(source_group).or_insert_with(|| {
                    let next = self.next_history_group;
                    self.next_history_group = self
                        .next_history_group
                        .checked_add(1)
                        .expect("history group identifiers exhausted");
                    next
                });
                entry.history_group = Some(group);
            }
            inserted.push(entry);
        }
        if inserted.is_empty() {
            return true;
        }
        let inserted_ids = inserted
            .iter()
            .map(|entry| entry.id)
            .collect::<HashSet<_>>();
        self.entries.splice(index..index, inserted);
        self.reconcile_history_boundaries(&inserted_ids);
        self.rebuild_entry_indexes();
        self.index_historical_process_entries();
        self.bump_generation();
        true
    }

    fn reconcile_history_boundaries(&mut self, inserted_ids: &HashSet<TranscriptEntryId>) {
        let pending = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                entry
                    .history_pending_result
                    .as_ref()
                    .map(|result| (index, result.call_id.clone()))
            })
            .collect::<Vec<_>>();
        let mut removed = 0;
        for (original_result_index, call_id) in pending {
            let result_index = original_result_index.saturating_sub(removed);
            if result_index >= self.entries.len() {
                continue;
            }
            let preceding = self.entries[..result_index]
                .iter()
                .enumerate()
                .rev()
                .find_map(|(index, entry)| {
                    entry
                        .history_calls
                        .iter()
                        .find(|call| call.call_id == call_id)
                        .cloned()
                        .map(|call| (index, call))
                });
            let following = || {
                self.entries[result_index.saturating_add(1)..]
                    .iter()
                    .enumerate()
                    .find_map(|(offset, entry)| {
                        // A historical process card moves to the live suffix when a
                        // resumed operation reuses it, so a newly fetched persisted
                        // result can temporarily precede its original call card.
                        if entry.history_group.is_some() {
                            return None;
                        }
                        entry
                            .history_calls
                            .iter()
                            .find(|call| call.call_id == call_id)
                            .cloned()
                            .map(|call| {
                                (result_index.saturating_add(offset.saturating_add(1)), call)
                            })
                    })
            };
            let Some((call_index, call)) = preceding.or_else(following) else {
                continue;
            };
            let result = self.entries[result_index]
                .history_pending_result
                .as_deref()
                .expect("pending result exists")
                .clone();
            let result_card = self.entries[result_index].tool_card().cloned();
            let durable_entry_ids = self.entries[result_index].durable_entry_ids.clone();
            let projection_truncated =
                self.entries[result_index].history_result_projection_truncated;
            let detail_source = self.entries[call_index]
                .history_detail_source
                .clone()
                .unwrap_or(ToolDetailSource::None);
            let reconciled = match (&mut self.entries[call_index].kind, call.kind) {
                (TranscriptEntryKind::Tool(card), ToolBindingKind::Tool) => {
                    let Some(result_card) = result_card.as_ref() else {
                        continue;
                    };
                    card.reconcile_historical_result(&result, result_card, detail_source)
                }
                (TranscriptEntryKind::Process(card), ToolBindingKind::Process(operation)) => {
                    let mut result = result;
                    let process_id = card.process_id.clone();
                    result.process_id = Some(process_id.clone());
                    crate::history::project_historical_process_result(&mut result, &process_id);
                    card.reconcile_historical_result(
                        operation,
                        &result,
                        call.sequence,
                        result_card
                            .as_ref()
                            .is_some_and(|card| card.status == ToolStatus::Denied),
                    )
                }
                (TranscriptEntryKind::Message, _)
                | (TranscriptEntryKind::Tool(_), ToolBindingKind::Process(_))
                | (TranscriptEntryKind::Process(_), ToolBindingKind::Tool) => false,
            };
            if !reconciled {
                continue;
            }
            {
                let entry = &mut self.entries[call_index];
                for durable_entry_id in durable_entry_ids {
                    if !entry
                        .durable_entry_ids
                        .iter()
                        .any(|existing| existing == &durable_entry_id)
                    {
                        entry.durable_entry_ids.push(durable_entry_id);
                    }
                }
                entry.history_result_projection_truncated |= projection_truncated;
                entry
                    .history_calls
                    .retain(|candidate| candidate.call_id != call.call_id);
                if entry.history_group.is_some() && entry.history_calls.is_empty() {
                    if let TranscriptEntryKind::Process(card) = &mut entry.kind {
                        card.release_historical_sequence();
                    }
                }
                Self::bump_revision(entry);
            }
            self.entries.remove(result_index);
            removed += 1;
        }
        self.coalesce_historical_process_cards(inserted_ids);
        self.merge_historical_process_cards_into_live();
    }

    fn coalesce_historical_process_cards(&mut self, inserted_ids: &HashSet<TranscriptEntryId>) {
        // Only window/recovery insertions reconcile cards here. Full hydration projects
        // chronological source messages once, without merging page transcripts.
        loop {
            let mut process_entries = HashMap::<String, usize>::new();
            let duplicate = self.entries.iter().enumerate().find_map(|(index, entry)| {
                let process_id = entry
                    .history_group
                    .and_then(|_| entry.process_card())?
                    .process_id
                    .clone();
                process_entries
                    .insert(process_id, index)
                    .map(|older_index| (older_index, index))
            });
            let Some((older_index, newer_index)) = duplicate else {
                return;
            };

            let older = self.entries[older_index].clone();
            let newer = self.entries[newer_index].clone();
            let (
                TranscriptEntryKind::Process(mut merged_card),
                TranscriptEntryKind::Process(newer_card),
            ) = (older.kind, newer.kind)
            else {
                unreachable!("only process cards are paired above");
            };
            let newer_sequence_offset = merged_card.merge_historical_newer(&newer_card);

            let keep_newer = inserted_ids.contains(&older.id) && !inserted_ids.contains(&newer.id);
            let survivor_index = if keep_newer { newer_index } else { older_index };
            let removed_index = if keep_newer { older_index } else { newer_index };
            let mut merged = self.entries[survivor_index].clone();
            merged.kind = TranscriptEntryKind::Process(merged_card);
            merged.durable_entry_ids = older.durable_entry_ids;
            for durable_entry_id in newer.durable_entry_ids {
                if !merged
                    .durable_entry_ids
                    .iter()
                    .any(|candidate| candidate == &durable_entry_id)
                {
                    merged.durable_entry_ids.push(durable_entry_id);
                }
            }
            merged.history_result_projection_truncated = older.history_result_projection_truncated
                || newer.history_result_projection_truncated;
            merged.history_calls = older.history_calls;
            for mut call in newer.history_calls {
                call.sequence = call.sequence.saturating_add(newer_sequence_offset);
                if !merged
                    .history_calls
                    .iter()
                    .any(|candidate| candidate.call_id == call.call_id)
                {
                    merged.history_calls.push(call);
                }
            }
            if merged.history_calls.is_empty() {
                if let TranscriptEntryKind::Process(card) = &mut merged.kind {
                    card.release_historical_sequence();
                }
            } else if let Some(next_sequence) = merged
                .history_calls
                .iter()
                .map(|call| {
                    call.sequence
                        .checked_add(1)
                        .expect("tool lifecycle sequence exhausted")
                })
                .max()
            {
                self.next_tool_sequence = self.next_tool_sequence.max(next_sequence);
            }
            merged.history_pending_result = older
                .history_pending_result
                .or(newer.history_pending_result);
            merged.layout_epoch = merged
                .layout_epoch
                .checked_add(1)
                .expect("transcript layout epoch exhausted");
            Self::bump_revision(&mut merged);
            self.entries[survivor_index] = merged;
            self.entries.remove(removed_index);
        }
    }

    fn merge_historical_process_cards_into_live(&mut self) {
        loop {
            let candidate = self
                .entries
                .iter()
                .enumerate()
                .find_map(|(older_index, entry)| {
                    let card = entry.history_group.and_then(|_| entry.process_card())?;
                    // Split call/result boundaries reconcile separately; only completed page-local
                    // cards are safe to fold directly into a newer live owner.
                    if !entry.history_calls.is_empty() || entry.history_pending_result.is_some() {
                        return None;
                    }
                    let live_id = self.process_entries.get(&card.process_id).copied()?;
                    let live_index = self
                        .entries
                        .iter()
                        .position(|candidate| candidate.id == live_id)?;
                    (live_index != older_index
                        && self.entries[live_index].history_group.is_none()
                        && self.entries[live_index].process_card().is_some())
                    .then_some((older_index, live_index))
                });
            let Some((older_index, live_index)) = candidate else {
                return;
            };

            let older = self.entries[older_index].clone();
            let mut live = self.entries[live_index].clone();
            let TranscriptEntryKind::Process(live_card) = &mut live.kind else {
                unreachable!("live process index must target a process card")
            };
            let sequence_offset = live_card.prepend_historical_older(
                older
                    .process_card()
                    .expect("historical process entry checked above"),
            );
            let live_id = live.id;
            for binding in self
                .call_entries
                .values_mut()
                .filter(|binding| binding.entry_id == live_id)
            {
                binding.sequence = binding
                    .sequence
                    .checked_add(sequence_offset)
                    .expect("tool lifecycle sequence exhausted");
            }
            self.next_tool_sequence = self
                .next_tool_sequence
                .checked_add(sequence_offset)
                .expect("tool lifecycle sequence exhausted");
            for call in &mut live.history_calls {
                call.sequence = call
                    .sequence
                    .checked_add(sequence_offset)
                    .expect("tool lifecycle sequence exhausted");
            }
            let live_durable_entry_ids = std::mem::take(&mut live.durable_entry_ids);
            live.durable_entry_ids = older.durable_entry_ids;
            for durable_entry_id in live_durable_entry_ids {
                if !live
                    .durable_entry_ids
                    .iter()
                    .any(|candidate| candidate == &durable_entry_id)
                {
                    live.durable_entry_ids.push(durable_entry_id);
                }
            }
            live.history_result_projection_truncated |= older.history_result_projection_truncated;
            live.layout_epoch = live
                .layout_epoch
                .checked_add(1)
                .expect("transcript layout epoch exhausted");
            Self::bump_revision(&mut live);
            self.entries[live_index] = live;
            self.entries.remove(older_index);
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn retain_historical_entries(
        &mut self,
        limit: usize,
        evict_newest: bool,
    ) -> Option<Vec<String>> {
        let mut seen = std::collections::BTreeSet::new();
        let durable_entry_order = self
            .entries
            .iter()
            .flat_map(|entry| entry.durable_entry_ids.iter())
            .filter(|entry_id| seen.insert((*entry_id).clone()))
            .cloned()
            .collect::<Vec<_>>();
        self.retain_historical_entries_in_order(limit, evict_newest, &durable_entry_order)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn retain_historical_entries_in_order(
        &mut self,
        limit: usize,
        evict_newest: bool,
        durable_entry_order: &[String],
    ) -> Option<Vec<String>> {
        let positions = durable_entry_order
            .iter()
            .enumerate()
            .map(|(index, entry_id)| (entry_id.as_str(), index))
            .collect::<HashMap<_, _>>();
        let mut removed = Vec::new();
        while {
            let historical_entries = self
                .entries
                .iter()
                .filter(|entry| entry.history_group.is_some());
            historical_entries.clone().count() > limit
                || self.represented_durable_entry_ids().len() > limit
        } {
            if self.represented_durable_entry_ids().len() > limit {
                let mut edge = None::<(usize, String, bool)>;
                for entry in &self.entries {
                    for durable_entry_id in &entry.durable_entry_ids {
                        let position = *positions.get(durable_entry_id.as_str())?;
                        let candidate = (
                            position,
                            durable_entry_id.clone(),
                            entry.history_group.is_none(),
                        );
                        let replace = edge.as_ref().is_none_or(|current| {
                            if evict_newest {
                                candidate.0 > current.0
                            } else {
                                candidate.0 < current.0
                            }
                        });
                        if replace {
                            edge = Some(candidate);
                        }
                    }
                }
                if let Some((_, durable_entry_id, true)) = edge {
                    for entry in &mut self.entries {
                        entry
                            .durable_entry_ids
                            .retain(|candidate| candidate != &durable_entry_id);
                    }
                    if !removed
                        .iter()
                        .any(|candidate| candidate == &durable_entry_id)
                    {
                        removed.push(durable_entry_id);
                    }
                    continue;
                }
            }
            let mut ranges = std::collections::BTreeMap::<u64, (usize, usize)>::new();
            for entry in self
                .entries
                .iter()
                .filter(|entry| entry.history_group.is_some())
            {
                let group = entry.history_group.expect("filtered above");
                for durable_entry_id in &entry.durable_entry_ids {
                    let position = *positions.get(durable_entry_id.as_str())?;
                    ranges
                        .entry(group)
                        .and_modify(|range| {
                            range.0 = range.0.min(position);
                            range.1 = range.1.max(position);
                        })
                        .or_insert((position, position));
                }
            }
            let seed = if evict_newest {
                ranges
                    .iter()
                    .max_by_key(|(group, range)| (range.1, range.0, **group))
            } else {
                ranges
                    .iter()
                    .min_by_key(|(group, range)| (range.0, range.1, **group))
            }?;
            let groups = if evict_newest {
                let mut cutoff = seed.1.0;
                loop {
                    let expanded = ranges
                        .values()
                        .filter(|range| range.1 >= cutoff)
                        .map(|range| range.0)
                        .min()
                        .unwrap_or(cutoff);
                    if expanded == cutoff {
                        break;
                    }
                    cutoff = expanded;
                }
                ranges
                    .iter()
                    .filter_map(|(group, range)| (range.1 >= cutoff).then_some(*group))
                    .collect::<std::collections::BTreeSet<_>>()
            } else {
                let mut cutoff = seed.1.1;
                loop {
                    let expanded = ranges
                        .values()
                        .filter(|range| range.0 <= cutoff)
                        .map(|range| range.1)
                        .max()
                        .unwrap_or(cutoff);
                    if expanded == cutoff {
                        break;
                    }
                    cutoff = expanded;
                }
                ranges
                    .iter()
                    .filter_map(|(group, range)| (range.0 <= cutoff).then_some(*group))
                    .collect::<std::collections::BTreeSet<_>>()
            };
            for entry in self.entries.iter().filter(|entry| {
                entry
                    .history_group
                    .is_some_and(|group| groups.contains(&group))
            }) {
                for durable_entry_id in &entry.durable_entry_ids {
                    if !removed.iter().any(|id| id == durable_entry_id) {
                        removed.push(durable_entry_id.clone());
                    }
                }
            }
            self.entries.retain(|entry| {
                !entry
                    .history_group
                    .is_some_and(|group| groups.contains(&group))
            });
        }
        if !removed.is_empty() {
            self.rebuild_entry_indexes();
            self.bump_generation();
        }
        Some(removed)
    }

    fn index_historical_process_entries(&mut self) {
        let entries = self
            .entries
            .iter()
            .filter(|entry| entry.history_group.is_some())
            .filter_map(|entry| {
                entry
                    .process_card()
                    .map(|card| (card.process_id.clone(), entry.id))
            })
            .collect::<Vec<_>>();
        for (process_id, entry_id) in entries {
            if self.process_entries.contains_key(&process_id)
                || identity_for_display(&process_id).len() > MAX_TRACKED_PROCESS_ID_BYTES
            {
                continue;
            }
            while self.process_entries.len().saturating_add(1) > MAX_PROCESS_INDEX_ENTRIES
                || self.process_index_bytes.saturating_add(process_id.len())
                    > MAX_PROCESS_INDEX_BYTES
            {
                if !self.evict_oldest_terminal_process() {
                    break;
                }
            }
            if self.process_entries.len().saturating_add(1) > MAX_PROCESS_INDEX_ENTRIES
                || self.process_index_bytes.saturating_add(process_id.len())
                    > MAX_PROCESS_INDEX_BYTES
            {
                continue;
            }
            self.process_index_bytes = self.process_index_bytes.saturating_add(process_id.len());
            self.process_order.push_back(process_id.clone());
            self.process_entries.insert(process_id, entry_id);
        }
    }

    fn promote_history_entry_to_live(&mut self, entry_id: TranscriptEntryId) {
        let index = self
            .entry_index(entry_id)
            .expect("historical process entry must exist");
        let moves_to_suffix = index.saturating_add(1) < self.entries.len();
        if moves_to_suffix {
            if let Some(previous) = index
                .checked_sub(1)
                .and_then(|previous| self.entries.get_mut(previous))
            {
                Self::bump_revision(previous);
            }
        }
        let mut entry = self.entries.remove(index);
        Self::bump_revision(&mut entry);
        entry.history_group = None;
        if moves_to_suffix {
            if let Some(previous) = self.entries.last_mut() {
                Self::bump_revision(previous);
            }
        }
        self.entries.push(entry);
        self.rebuild_entry_indexes();
        self.bump_generation();
    }

    fn rebuild_entry_indexes(&mut self) {
        // Appending a page can leave the IDs dense. Keep the representation
        // identical to constructing the same transcript one entry at a time.
        if usize::try_from(self.next_entry_id) == Ok(self.entries.len())
            && self
                .entries
                .iter()
                .enumerate()
                .all(|(i, entry)| usize::try_from(entry.id.0) == Ok(i))
        {
            self.entry_indexes = None;
        } else {
            let indexes = self.entry_indexes.get_or_insert_default();
            indexes.clear();
            indexes.extend(
                self.entries
                    .iter()
                    .enumerate()
                    .map(|(index, entry)| (entry.id, index)),
            );
        }
        let contains = |id: &TranscriptEntryId| match &self.entry_indexes {
            Some(indexes) => indexes.contains_key(id),
            None => id.0 < self.next_entry_id,
        };
        self.call_entries
            .retain(|_, binding| contains(&binding.entry_id));
        self.call_index_bytes = self.call_entries.keys().map(String::len).sum();
        self.resolved_call_order.retain(|call_id| {
            self.call_entries
                .get(call_id)
                .is_some_and(|binding| binding.resolved)
        });
        self.process_entries
            .retain(|_, entry_id| contains(entry_id));
        self.process_index_bytes = self.process_entries.keys().map(String::len).sum();
        self.process_order
            .retain(|process_id| self.process_entries.contains_key(process_id));
        self.pending_detail_sources
            .retain(|entry_id, _| contains(entry_id));
        self.pending_detail_source_bytes = self.pending_detail_sources.values().sum();
        self.pending_detail_order
            .retain(|entry_id| self.pending_detail_sources.contains_key(entry_id));
        self.pending_response = self.pending_response.filter(contains);
        self.active_response = self
            .active_response
            .filter(|(_, entry_id)| contains(entry_id));
        self.completed_response = self.completed_response.filter(contains);
        if self.active_response.is_none() {
            self.started_turn = None;
        }
        // Every insertion, removal or move of entries lands here, and each can give a
        // summary row a different predecessor.
        self.refresh_run_summaries();
    }

    fn push_message(
        &mut self,
        role: TranscriptRole,
        content: String,
        state: TranscriptEntryState,
    ) -> TranscriptEntryId {
        self.push_message_with_display(role, content, None, state)
    }

    fn push_message_with_display(
        &mut self,
        role: TranscriptRole,
        content: String,
        local_display: Option<String>,
        state: TranscriptEntryState,
    ) -> TranscriptEntryId {
        self.push_message_with_images(role, content, local_display, Vec::new(), state)
    }

    fn push_message_with_images(
        &mut self,
        role: TranscriptRole,
        content: String,
        local_display: Option<String>,
        images: Vec<crate::composer_images::TranscriptImage>,
        state: TranscriptEntryState,
    ) -> TranscriptEntryId {
        let has_local_display = local_display.is_some();
        let entry_id = self.push_entry(TranscriptEntry {
            id: TranscriptEntryId(0),
            role,
            content,
            local_display,
            images,
            thinking: String::new(),
            searches: Vec::new(),
            called_tools: false,
            cost: None,
            run_summary: None,
            moved_to: None,
            moved_from: None,
            run_result: None,
            injected_in_run: false,
            thinking_started: None,
            running_since: None,
            thinking_ms: None,
            state,
            kind: TranscriptEntryKind::Message,
            revision: 0,
            layout_epoch: 0,
            history_group: None,
            live_retention_omission: false,
            durable_entry_ids: Vec::new(),
            live_message_origins: Vec::new(),
            history_detail_source: None,
            history_result_projection_truncated: false,
            history_calls: Vec::new(),
            history_pending_result: None,
            unrevealed: String::new(),
            completes_after_reveal: false,
        });
        if has_local_display {
            self.enforce_local_display_budget();
        }
        entry_id
    }

    fn enforce_local_display_budget(&mut self) {
        let mut retained_count = self
            .entries
            .iter()
            .filter(|entry| entry.local_display.is_some())
            .count();
        let mut retained_bytes = self
            .entries
            .iter()
            .filter_map(|entry| {
                entry
                    .local_display
                    .as_ref()
                    .map(|display| entry.content.len().saturating_add(display.len()))
            })
            .sum::<usize>();
        if retained_count <= MAX_LOCAL_DISPLAY_ENTRIES && retained_bytes <= MAX_LOCAL_DISPLAY_BYTES
        {
            return;
        }

        let mut changed = false;
        for entry in &mut self.entries {
            if retained_count <= MAX_LOCAL_DISPLAY_ENTRIES
                && retained_bytes <= MAX_LOCAL_DISPLAY_BYTES
            {
                break;
            }
            let Some(display) = entry.local_display.take() else {
                continue;
            };
            retained_count = retained_count.saturating_sub(1);
            retained_bytes =
                retained_bytes.saturating_sub(entry.content.len().saturating_add(display.len()));
            entry.layout_epoch = entry
                .layout_epoch
                .checked_add(1)
                .expect("transcript layout epoch exhausted");
            Self::bump_revision(entry);
            changed = true;
        }
        if changed {
            self.bump_generation();
        }
    }

    fn push_card(&mut self, mut kind: TranscriptEntryKind) -> TranscriptEntryId {
        if let TranscriptEntryKind::Tool(card) = &mut kind {
            card.display_base = self.tool_cwd.clone();
        }
        let state = match &kind {
            TranscriptEntryKind::Tool(card) if card.status.terminal() => {
                TranscriptEntryState::Complete
            }
            TranscriptEntryKind::Process(card) if card.display_state.terminal() => {
                TranscriptEntryState::Complete
            }
            TranscriptEntryKind::Message => unreachable!("card kind expected"),
            TranscriptEntryKind::Tool(_) | TranscriptEntryKind::Process(_) => {
                TranscriptEntryState::Streaming
            }
        };
        self.push_entry(TranscriptEntry {
            id: TranscriptEntryId(0),
            role: TranscriptRole::Tool,
            content: String::new(),
            local_display: None,
            images: Vec::new(),
            thinking: String::new(),
            searches: Vec::new(),
            called_tools: false,
            cost: None,
            run_summary: None,
            moved_to: None,
            moved_from: None,
            run_result: None,
            injected_in_run: false,
            thinking_started: None,
            running_since: None,
            thinking_ms: None,
            state,
            kind,
            revision: 0,
            layout_epoch: 0,
            history_group: None,
            live_retention_omission: false,
            durable_entry_ids: Vec::new(),
            live_message_origins: Vec::new(),
            history_detail_source: None,
            history_result_projection_truncated: false,
            history_calls: Vec::new(),
            history_pending_result: None,
            unrevealed: String::new(),
            completes_after_reveal: false,
        })
    }

    fn push_entry(&mut self, mut entry: TranscriptEntry) -> TranscriptEntryId {
        self.flush_reveal();
        if let Some(previous) = self.entries.last_mut() {
            Self::bump_revision(previous);
        }
        let id = TranscriptEntryId(self.next_entry_id);
        self.next_entry_id = self
            .next_entry_id
            .checked_add(1)
            .expect("transcript entry identifiers exhausted");
        entry.id = id;
        self.entries.push(entry);
        if let Some(indexes) = &mut self.entry_indexes {
            indexes.insert(id, self.entries.len() - 1);
        } else {
            debug_assert_eq!(usize::try_from(id.0), Ok(self.entries.len() - 1));
        }
        self.bump_generation();
        id
    }

    pub fn entry(&self, entry_id: TranscriptEntryId) -> Option<&TranscriptEntry> {
        self.entries.get(self.entry_index(entry_id)?)
    }

    pub fn entry_index(&self, entry_id: TranscriptEntryId) -> Option<usize> {
        if let Some(indexes) = &self.entry_indexes {
            return indexes.get(&entry_id).copied();
        }
        let index = usize::try_from(entry_id.0).ok()?;
        (index < self.entries.len()).then_some(index)
    }

    pub fn entry_before(&self, entry_id: TranscriptEntryId) -> Option<&TranscriptEntry> {
        let index = self.entry_index(entry_id)?;
        self.entries.get(index.checked_sub(1)?)
    }

    pub fn entry_after(&self, entry_id: TranscriptEntryId) -> Option<&TranscriptEntry> {
        let index = self.entry_index(entry_id)?;
        self.entries.get(index.checked_add(1)?)
    }

    fn entry_mut(&mut self, entry_id: TranscriptEntryId) -> &mut TranscriptEntry {
        let index = self
            .entry_index(entry_id)
            .expect("active transcript entry must exist");
        self.entries
            .get_mut(index)
            .expect("active transcript entry index must exist")
    }

    fn set_entry_state(&mut self, entry_id: TranscriptEntryId, state: TranscriptEntryState) {
        let entry = self.entry_mut(entry_id);
        if entry.state == state {
            return;
        }
        entry.state = state;
        Self::bump_revision(entry);
        self.bump_generation();
    }

    fn bump_card(&mut self, entry_id: TranscriptEntryId) {
        let entry = self.entry_mut(entry_id);
        entry.state = match &entry.kind {
            TranscriptEntryKind::Tool(card) if card.status.terminal() => {
                TranscriptEntryState::Complete
            }
            TranscriptEntryKind::Process(card) if card.display_state.terminal() => {
                TranscriptEntryState::Complete
            }
            TranscriptEntryKind::Tool(_) | TranscriptEntryKind::Process(_) => {
                TranscriptEntryState::Streaming
            }
            TranscriptEntryKind::Message => unreachable!("card entry expected"),
        };
        entry.layout_epoch = entry
            .layout_epoch
            .checked_add(1)
            .expect("transcript layout epoch exhausted");
        Self::bump_revision(entry);
        self.bump_generation();
    }

    fn bump_revision(entry: &mut TranscriptEntry) {
        entry.revision = entry
            .revision
            .checked_add(1)
            .expect("transcript entry revision exhausted");
    }

    fn bump_generation(&mut self) {
        self.generation = self
            .generation
            .checked_add(1)
            .expect("transcript generation exhausted");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcript_entry_stays_compact() {
        // A 50k-message resume reserves 65,536 slots. Keep the vector itself within 34 MiB.
        let bytes = std::mem::size_of::<TranscriptEntry>();
        assert!(bytes <= 544, "each transcript slot takes {bytes} bytes");
    }

    #[test]
    fn throughput_keeps_a_digit() {
        assert_eq!(tokens_per_second(1_234, 40_000), "31");
        assert_eq!(tokens_per_second(42, 5_000), "8.4");
    }

    #[test]
    fn cards_keep_their_run_folder() {
        let bash = |transcript: &mut Transcript, call_id: &str, command: &str| {
            let id = transcript.observe_tool_call(ToolCallInput {
                call_id: call_id.into(),
                name: "bash".into(),
                arguments: serde_json::json!({"command": command}),
                detail_source: ToolDetailSource::None,
            });
            transcript
                .entry(id)
                .unwrap()
                .tool_card()
                .unwrap()
                .display_arguments()
        };
        let mut transcript = Transcript::default();
        // /init's tools run from the project root, not the launch folder.
        transcript.set_tool_cwd("/repo");
        assert_eq!(
            bash(&mut transcript, "a", "cd /repo && ls /repo/src"),
            "ls src"
        );
        assert_eq!(
            bash(&mut transcript, "b", "cd /repo/app && ls"),
            "cd /repo/app && ls"
        );
        let first = transcript.entries()[0].id;
        transcript.set_tool_cwd("/repo/app");
        assert_eq!(bash(&mut transcript, "c", "cd /repo/app && ls"), "ls");
        // An earlier card keeps the folder its own run used.
        let card = transcript.entry(first).unwrap().tool_card().unwrap();
        assert_eq!(card.display_arguments(), "ls src");
    }
    use crate::tool_cards::ProcessDisplayState;
    use serde_json::Value;

    fn call(call_id: &str, name: &str, arguments: Value) -> ToolCallInput {
        ToolCallInput {
            call_id: call_id.into(),
            name: name.into(),
            arguments,
            detail_source: crate::tool_detail::ToolDetailSource::None,
        }
    }

    fn detailed_call(call_id: &str, name: &str, arguments: Value) -> ToolCallInput {
        ToolCallInput {
            call_id: call_id.into(),
            name: name.into(),
            detail_source: crate::tool_detail::project_tool_detail_source(
                name,
                arguments.as_object().expect("test arguments are objects"),
            ),
            arguments: crate::tool_cards::bounded_tool_arguments(name, &arguments),
        }
    }

    fn result(call_id: &str, output: &str) -> ToolResultInput {
        ToolResultInput {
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

    fn check_result(id: &str, exit: Option<i64>) -> ToolResultInput {
        let mut done = result(id, "0 failed");
        done.name = "bash".into();
        done.exit_code = exit;
        done.output_has_exit_status = exit.is_some();
        done
    }

    #[test]
    fn masked_exit_cannot_verify_a_check() {
        let mut transcript = Transcript::default();
        let id = transcript.observe_tool_call(call(
            "masked",
            "bash",
            serde_json::json!({"command":"pytest"}),
        ));
        let mut result = check_result("masked", Some(0));
        result.summary = Some("Check pipeline".into());
        transcript.observe_tool_result(result);
        assert_eq!(
            transcript.checks_through(id).checks[0].outcome,
            CheckOutcome::Inconclusive
        );
    }

    #[test]
    fn checks_recover_only_after_matching_exit() {
        let mut transcript = Transcript::default();
        transcript.set_tool_cwd("/repo");
        let test = |id| {
            call(
                id,
                "bash",
                serde_json::json!({"command":"pytest tests/client.py"}),
            )
        };
        let first = transcript.observe_tool_call(test("first"));
        transcript.observe_tool_result(check_result("first", Some(1)));
        transcript.observe_tool_call(call(
            "edit",
            "edit",
            serde_json::json!({"path":"client.py"}),
        ));
        transcript.observe_tool_call(call(
            "lint",
            "bash",
            serde_json::json!({"command":"ruff check src"}),
        ));
        transcript.observe_tool_result(check_result("lint", Some(0)));
        let retry = transcript.observe_tool_call(test("retry"));
        let pending = transcript.checks_through(retry);
        assert_eq!(pending.passed(), 1);
        assert_eq!(pending.checks[0].outcome, CheckOutcome::Failed);
        assert_eq!(pending.checks[0].attempts[1].outcome, CheckOutcome::Running);
        let mut cancelled = check_result("retry", None);
        cancelled.process_state = Some("cancelled".into());
        transcript.observe_tool_result(cancelled);
        let pending = transcript.checks_through(retry);
        assert_eq!(pending.checks[0].outcome, CheckOutcome::Failed);
        assert_eq!(
            pending.checks[0].attempts[1].outcome,
            CheckOutcome::Cancelled
        );
        let denied = transcript.observe_tool_call(test("denied"));
        transcript.observe_approval_resolved("denied", false, None);
        assert_eq!(
            transcript.checks_through(denied).checks[0].outcome,
            CheckOutcome::Failed
        );
        let last = transcript.observe_tool_call(test("last"));
        transcript.observe_tool_result(check_result("last", Some(0)));
        let report = transcript.checks_through(last);
        assert_eq!((report.passed(), report.checks.len()), (2, 2));
        assert_eq!(
            report.checks[0]
                .attempts
                .iter()
                .map(|a| a.entry)
                .collect::<Vec<_>>(),
            [first, retry, denied, last]
        );
        let prompt = transcript.append_prompt("Next".into());
        assert!(transcript.checks_through(prompt).checks.is_empty());
    }

    #[test]
    fn checks_keep_failure_for_retry_after_overlap() {
        let mut transcript = Transcript::default();
        transcript.set_tool_cwd("/repo");
        let test = |id| call(id, "bash", serde_json::json!({"command":"pytest"}));
        let first = transcript.observe_tool_call(test("first"));
        let overlap = transcript.observe_tool_call(test("overlap"));
        transcript.observe_tool_result(check_result("first", Some(1)));
        transcript.observe_tool_result(check_result("overlap", Some(0)));
        let retry = transcript.observe_tool_call(test("retry"));
        transcript.observe_tool_result(check_result("retry", Some(0)));

        let report = transcript.checks_through(retry);
        assert_eq!((report.passed(), report.checks.len()), (2, 2));
        assert_eq!(report.checks[0].attempts[0].entry, first);
        assert_eq!(report.checks[0].attempts[1].entry, retry);
        assert_eq!(report.checks[1].attempts[0].entry, overlap);
    }

    #[test]
    fn checks_keep_ambiguous_attempts_separate() {
        for (base, args, overlap) in [
            (None, serde_json::json!({"command":"pytest"}), false),
            (
                Some("/other"),
                serde_json::json!({"command":"pytest"}),
                false,
            ),
            (
                Some("/repo"),
                serde_json::json!({"command":"pytest","cwd":"lib"}),
                false,
            ),
            (
                Some("/repo"),
                serde_json::json!({"command":"pytest -q"}),
                false,
            ),
            (Some("/repo"), serde_json::json!({"command":"pytest"}), true),
        ] {
            let mut transcript = Transcript::default();
            if base.is_some() {
                transcript.set_tool_cwd("/repo");
            }
            transcript.observe_tool_call(call(
                "first",
                "bash",
                serde_json::json!({"command":"pytest"}),
            ));
            if !overlap {
                transcript.observe_tool_result(check_result("first", Some(1)));
            }
            if let Some(base) = base {
                transcript.set_tool_cwd(base);
            }
            let last = transcript.observe_tool_call(call("second", "bash", args));
            transcript.observe_tool_result(check_result("second", Some(0)));
            if overlap {
                transcript.observe_tool_result(check_result("first", Some(1)));
            }
            let report = transcript.checks_through(last);
            assert_eq!((report.checks.len(), report.passed()), (2, 1));
            assert_eq!(report.checks[0].outcome, CheckOutcome::Failed);
        }
    }

    #[test]
    fn checks_resolve_early_process_exit_by_identity() {
        let mut transcript = Transcript::default();
        let launch = transcript.observe_tool_call(call(
            "launch",
            "bash",
            serde_json::json!({"operation":"start","command":"cargo test"}),
        ));
        transcript.observe_process_ended(
            "other",
            "cargo test",
            ProcessDisplayState::Completed,
            Some(0),
            50,
        );
        let failed = transcript.observe_process_ended(
            "proc",
            "cargo test",
            ProcessDisplayState::Failed,
            Some(1),
            100,
        );
        let mut started = check_result("launch", None);
        started.process_id = Some(bounded_identity("proc"));
        started.process_state = Some("running".into());
        transcript.observe_tool_result(started);
        let report = transcript.checks_through(launch);
        assert_eq!(report.checks[0].outcome, CheckOutcome::Failed);
        assert_eq!(report.checks[0].attempts[0].process, failed);
    }

    #[test]
    fn checks_use_terminal_evidence_from_initial_background_wait() {
        for (state, code, expected) in [
            ("completed", Some(0), CheckOutcome::Passed),
            ("completed", None, CheckOutcome::Inconclusive),
            ("failed", Some(1), CheckOutcome::Failed),
            ("timed_out", None, CheckOutcome::Inconclusive),
            ("timed_out", Some(124), CheckOutcome::Inconclusive),
            ("completed", Some(124), CheckOutcome::Failed),
            ("cancelled", None, CheckOutcome::Cancelled),
            ("running", Some(0), CheckOutcome::Running),
        ] {
            let mut transcript = Transcript::default();
            let entry = transcript.observe_tool_call(call(
                "test",
                "bash",
                serde_json::json!({"operation":"start","command":"cargo test"}),
            ));
            let mut done = check_result("test", code);
            done.output_has_exit_status = false;
            done.process_id = Some(bounded_identity("proc"));
            done.process_state = Some(state.into());
            transcript.observe_tool_result(done);
            assert_eq!(transcript.checks_through(entry).checks[0].outcome, expected);
        }
    }

    #[test]
    fn checks_keep_deadline_evidence_separate_from_raw_status() {
        let mut transcript = Transcript::default();
        let entry = transcript.observe_tool_call(call(
            "test",
            "bash",
            serde_json::json!({"command":"cargo test"}),
        ));
        let mut expired = check_result("test", Some(124));
        expired.is_error = true;
        expired.failure_code = Some("timeout".into());
        transcript.observe_tool_result(expired);
        let report = transcript.checks_through(entry);
        assert_eq!(report.checks[0].outcome, CheckOutcome::Inconclusive);
        assert_eq!(report.checks[0].attempts[0].card.exit_code, Some(124));
    }

    #[test]
    fn checks_keep_background_deadlines_inconclusive_after_launch() {
        let mut transcript = Transcript::default();
        let entry = transcript.observe_tool_call(call(
            "launch",
            "bash",
            serde_json::json!({"operation":"start","command":"cargo test"}),
        ));
        let mut running = check_result("launch", None);
        running.process_id = Some(bounded_identity("proc"));
        running.process_state = Some("running".into());
        transcript.observe_tool_result(running);
        let process = transcript.observe_process_ended(
            "proc",
            "cargo test",
            ProcessDisplayState::TimedOut,
            None,
            100,
        );
        let report = transcript.checks_through(entry);
        assert_eq!(report.checks[0].attempts[0].process, process);
        assert_eq!(report.checks[0].outcome, CheckOutcome::Inconclusive);
        assert_eq!(report.passed(), 0);
    }

    #[test]
    fn checks_require_exit_evidence_and_known_launches() {
        let mut transcript = Transcript::default();
        for cmd in [
            "echo pytest",
            "cargo fmt",
            "pytest --collect-only",
            "pytest --cache-show",
            "npm run check --if-present",
            "uv run ruff check --exit-zero .",
            "ruff check -e",
            "cargo test || true",
            "pytest …",
        ] {
            let entry =
                transcript.observe_tool_call(call(cmd, "bash", serde_json::json!({"command":cmd})));
            assert!(transcript.checks_through(entry).checks.is_empty());
        }
        let build = transcript.observe_tool_call(call(
            "build",
            "bash",
            serde_json::json!({"command":"cargo build"}),
        ));
        transcript.observe_tool_result(check_result("build", None));
        assert_eq!(
            transcript.checks_through(build).checks[0].outcome,
            CheckOutcome::Inconclusive
        );
        let launch = transcript.observe_tool_call(call(
            "start",
            "bash",
            serde_json::json!({"operation":"start","command":"cargo test"}),
        ));
        let mut started = check_result("start", None);
        started.process_id = Some(bounded_identity("proc"));
        started.process_state = Some("running".into());
        transcript.observe_tool_result(started);
        transcript.observe_process_ended(
            "other",
            "cargo test",
            ProcessDisplayState::Completed,
            Some(0),
            1700,
        );
        assert_eq!(
            transcript.checks_through(launch).checks[1].outcome,
            CheckOutcome::Running
        );
        let process = transcript.observe_process_ended(
            "proc",
            "cargo test",
            ProcessDisplayState::Completed,
            Some(0),
            2100,
        );
        let report = transcript.checks_through(launch);
        assert_eq!((report.checks.len(), report.passed()), (2, 1));
        assert_eq!(report.checks[1].attempts[0].process, process);
        assert_eq!(report.checks[1].attempts[0].duration_ms, Some(2100));
    }

    #[test]
    fn process_end_updates_polled_card() {
        let mut transcript = Transcript::default();
        transcript.observe_tool_call(call(
            "start",
            "bash",
            serde_json::json!({"operation": "start", "command": "uv run pytest -q"}),
        ));
        let mut started = result("start", "");
        started.name = "bash".into();
        started.process_id = Some("process-test".into());
        started.process_state = Some("running".into());
        transcript.observe_tool_result(started);
        let poll = transcript.observe_tool_call(call(
            "poll",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "process-test"}),
        ));
        let entries = transcript.entries().len();

        let ended = transcript.observe_process_ended(
            "process-test",
            "uv run pytest -q",
            ProcessDisplayState::Completed,
            Some(0),
            9_000,
        );

        assert_eq!(ended, Some(poll));
        assert_eq!(transcript.entries().len(), entries);
        let card = transcript.entry(poll).unwrap().process_card().unwrap();
        assert_eq!(card.display_state, ProcessDisplayState::Completed);
        assert_eq!(card.task_label.as_deref(), Some("Python tests"));
        assert_eq!(card.elapsed_ms, Some(9_000));
    }

    #[test]
    fn unlabelled_process_takes_exit_command() {
        let mut transcript = Transcript::default();
        // No `start` call names this process, as when it began in a script.
        let ended = |transcript: &mut Transcript, process_id: &str, command: &str| {
            let card = transcript
                .observe_process_ended(
                    process_id,
                    command,
                    ProcessDisplayState::Completed,
                    Some(0),
                    1,
                )
                .unwrap();
            transcript
                .entry(card)
                .unwrap()
                .process_card()
                .unwrap()
                .task_label
                .clone()
        };

        assert_eq!(
            ended(&mut transcript, "process-lint", "uv run ruff check ."),
            Some("uv run ruff check .".into())
        );
        assert_eq!(ended(&mut transcript, "process-unnamed", ""), None);
    }

    #[test]
    fn process_end_keeps_reply_whole() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("watch CI".into());
        let reply = transcript.append_message_delta(1, "CI is ");

        transcript.observe_process_ended(
            "process-ci",
            "",
            ProcessDisplayState::Completed,
            Some(0),
            1,
        );

        assert_eq!(transcript.append_message_delta(1, "green"), reply);
        assert_eq!(transcript.entry(reply).unwrap().content, "CI is green");
    }

    #[test]
    fn stale_running_poll_after_end() {
        let mut transcript = Transcript::default();
        transcript.observe_tool_call(call(
            "poll",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "process-test"}),
        ));
        let card = transcript
            .observe_process_ended("process-test", "", ProcessDisplayState::Failed, Some(2), 5)
            .unwrap();
        let mut polled = result("poll", "");
        polled.name = "bash".into();
        polled.process_id = Some("process-test".into());
        polled.process_state = Some("running".into());

        transcript.observe_tool_result(polled);

        let card = transcript.entry(card).unwrap().process_card().unwrap();
        assert_eq!(card.display_state, ProcessDisplayState::Failed);
        assert_eq!(card.exit_code, Some(2));
    }

    #[test]
    fn process_label_comes_from_the_matching_start_and_keeps_diagnostics() {
        let mut transcript = Transcript::default();
        transcript.observe_tool_call(call(
            "start",
            "bash",
            serde_json::json!({"operation": "start", "command": "uv run pytest -q"}),
        ));
        let mut started = result("start", "");
        started.name = "bash".into();
        started.process_id = Some("process-test".into());
        started.process_state = Some("running".into());
        transcript.observe_tool_result(started);
        let poll = transcript.observe_tool_call(call(
            "poll",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "process-test"}),
        ));
        let card = transcript.entry(poll).unwrap().process_card().unwrap();
        assert_eq!(card.task_label.as_deref(), Some("Python tests"));
        assert!(card.action().contains("process-test"));
        assert_eq!(card.poll_count, 1);
        let other = transcript.observe_tool_call(call(
            "other",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "unrelated"}),
        ));
        assert!(
            transcript
                .entry(other)
                .unwrap()
                .process_card()
                .unwrap()
                .task_label
                .is_none()
        );
    }

    #[test]
    fn process_label_from_projected_start() {
        // Exit events can supply the raw ID even when the launch was projected.
        let mut transcript = Transcript::default();
        transcript.observe_tool_call(call(
            "start",
            "bash",
            serde_json::json!({"operation": "start", "command": "uv run pytest -q"}),
        ));
        let mut started = result("start", "");
        started.name = "bash".into();
        started.process_id = Some(crate::tool_cards::bounded_identity("process-test"));
        started.process_state = Some("running".into());
        transcript.observe_tool_result(started);

        let poll = transcript.observe_tool_call(call(
            "poll",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "process-test"}),
        ));

        let card = transcript.entry(poll).unwrap().process_card().unwrap();
        assert_eq!(card.task_label.as_deref(), Some("Python tests"));
    }

    #[test]
    fn shared_transcript_clones_without_copying_and_mutates_copy_on_write() {
        let mut original = SharedTranscript::default();
        original.append_exchange("one".into());
        let mut cloned = original.clone();
        assert!(original.shares_storage_with(&cloned));

        cloned.append_exchange("two".into());

        assert!(!original.shares_storage_with(&cloned));
        assert_eq!(original.entries().len(), 2);
        assert_eq!(cloned.entries().len(), 4);
    }

    #[test]
    fn exchanges_receive_stable_monotonic_ids() {
        let mut transcript = Transcript::default();
        let first = transcript.append_exchange("one".into());
        let second = transcript.append_exchange("two".into());

        assert_eq!((first.0.get(), first.1.get()), (0, 1));
        assert_eq!((second.0.get(), second.1.get()), (2, 3));
        assert_eq!(transcript.entries().len(), 4);
        assert_eq!(transcript.entries()[0].content, "one");
        assert_eq!(transcript.entries()[2].content, "two");
    }

    #[test]
    fn local_prompt_presentation_never_replaces_authoritative_content() {
        let mut transcript = Transcript::default();
        let raw = "large\nraw\nprompt".to_string();
        let entry_id = transcript.append_prompt_with_display(
            raw.clone(),
            Some("[pasted text: 16 characters, 3 lines]".into()),
        );

        let entry = transcript.entry(entry_id).unwrap();
        assert_eq!(entry.content, raw);
        assert_eq!(
            entry.display_content(),
            "[pasted text: 16 characters, 3 lines]"
        );
        assert_eq!(transcript.latest_user_text(), Some(raw.as_str()));

        let raw_entry = transcript.append_prompt_with_display("same".into(), Some("same".into()));
        assert_eq!(
            transcript.entry(raw_entry).unwrap().display_content(),
            "same"
        );
    }

    #[test]
    fn history_page_discards_local_prompt_presentation() {
        let mut page = Transcript::default();
        let entry_id =
            page.append_prompt_with_display("historical raw".into(), Some("local fold".into()));
        page.entry_mut(entry_id).history_group = Some(0);

        let mut transcript = Transcript::default();
        assert!(transcript.append_history_page(&page));
        let entry = transcript.entries().first().unwrap();
        assert_eq!(entry.content, "historical raw");
        assert_eq!(entry.display_content(), "historical raw");
    }

    #[test]
    fn mixed_local_presentations_evict_oldest_metadata_and_keep_raw_content() {
        let mut transcript = Transcript::default();
        let first =
            transcript.append_prompt_with_display("first raw".into(), Some("first fold".into()));
        transcript.append_prompt("ordinary prompt".into());
        let first_revision = transcript.entry(first).unwrap().revision();
        let first_layout_epoch = transcript.entry(first).unwrap().layout_epoch();
        let generation_before_eviction = transcript.generation();
        for index in 1..=MAX_LOCAL_DISPLAY_ENTRIES {
            transcript.append_prompt_with_display(
                format!("presented raw-{index}"),
                Some(format!("presented fold-{index}")),
            );
            transcript.append_prompt(format!("ordinary raw-{index}"));
        }

        let first_entry = transcript.entry(first).unwrap();
        assert_eq!(first_entry.content, "first raw");
        assert_eq!(first_entry.display_content(), "first raw");
        assert!(first_entry.revision() > first_revision);
        assert!(first_entry.layout_epoch() > first_layout_epoch);
        assert!(transcript.generation() > generation_before_eviction);
        assert_eq!(
            transcript
                .entries()
                .iter()
                .filter(|entry| entry.local_display.is_some())
                .count(),
            MAX_LOCAL_DISPLAY_ENTRIES
        );
    }

    #[test]
    fn repeated_large_draft_presentations_obey_retained_byte_budget() {
        let mut transcript = Transcript::default();
        let raw = "x".repeat(MAX_LOCAL_DISPLAY_BYTES / 4);
        let first =
            transcript.append_prompt_with_display(format!("{raw}-0"), Some("large fold-0".into()));
        let first_layout_epoch = transcript.entry(first).unwrap().layout_epoch();
        for index in 1..5 {
            transcript.append_prompt("small ordinary prompt".into());
            transcript.append_prompt_with_display(
                format!("{raw}-{index}"),
                Some(format!("large fold-{index}")),
            );
        }

        let retained_bytes = transcript
            .entries()
            .iter()
            .filter_map(|entry| {
                entry
                    .local_display
                    .as_ref()
                    .map(|display| entry.content.len().saturating_add(display.len()))
            })
            .sum::<usize>();
        assert!(retained_bytes <= MAX_LOCAL_DISPLAY_BYTES);
        assert_eq!(
            transcript.entry(first).unwrap().display_content(),
            format!("{raw}-0")
        );
        assert!(transcript.entry(first).unwrap().layout_epoch() > first_layout_epoch);
        assert!(
            transcript
                .entries()
                .iter()
                .filter(|entry| entry.local_display.is_some())
                .count()
                < 5
        );
        let latest = format!("{raw}-4");
        assert_eq!(transcript.latest_user_text(), Some(latest.as_str()));
    }

    #[test]
    fn live_retention_bounds_completed_entries_and_preserves_stable_ids() {
        let mut transcript = Transcript::default();
        let protected = transcript.observe_tool_call(call(
            "pending",
            "read",
            serde_json::json!({"path": "pending.txt"}),
        ));
        let first_retained = transcript.append_prompt("first retained".into());
        for index in 0..LIVE_TRANSCRIPT_ENTRY_LIMIT {
            transcript.append_prompt(format!("message-{index}"));
        }

        assert!(transcript.enforce_live_retention(None));

        assert!(transcript.entry(protected).is_some());
        assert!(transcript.entry(first_retained).is_none());
        let markers = transcript
            .entries()
            .iter()
            .filter(|entry| entry.live_retention_omission)
            .collect::<Vec<_>>();
        assert_eq!(markers.len(), 1);
        assert_eq!(markers[0].content, LIVE_RETENTION_OMISSION_MARKER);
        assert_eq!(
            transcript
                .entries()
                .iter()
                .filter(|entry| entry.history_group.is_none() && !entry.live_retention_omission)
                .count(),
            LIVE_TRANSCRIPT_ENTRY_LIMIT
        );
        let newest = transcript.append_prompt("newest".into());
        assert!(newest > first_retained);
    }

    #[test]
    fn live_retention_bounds_payload_bytes_and_protects_exact_detail() {
        let mut transcript = Transcript::default();
        let protected = transcript.append_prompt("protected".into());
        transcript.append_prompt("x".repeat(LIVE_TRANSCRIPT_BYTE_LIMIT + 1));

        assert!(transcript.enforce_live_retention(Some(protected)));

        assert_eq!(transcript.entry(protected).unwrap().content, "protected");
        assert!(transcript.live_retained_bytes() <= LIVE_TRANSCRIPT_BYTE_LIMIT);
        let markers = transcript
            .entries()
            .iter()
            .filter(|entry| entry.live_retention_omission)
            .collect::<Vec<_>>();
        assert_eq!(markers.len(), 1);
        assert_eq!(markers[0].content, LIVE_RETENTION_OMISSION_MARKER);
    }

    #[test]
    fn live_retention_keeps_streaming_responses() {
        let mut transcript = Transcript::default();
        for index in 0..=LIVE_TRANSCRIPT_ENTRY_LIMIT {
            transcript.append_prompt(format!("message-{index}"));
        }
        transcript.begin_message(1);
        let active = transcript.append_message_delta(1, "active");

        assert!(transcript.enforce_live_retention(None));

        assert!(transcript.entry(active).is_some());
        assert_eq!(
            transcript.entry(active).unwrap().state,
            TranscriptEntryState::Streaming
        );
        assert!(transcript.live_retained_entry_count() <= LIVE_TRANSCRIPT_ENTRY_LIMIT);
    }

    #[test]
    fn prepending_and_evicting_history_keeps_surviving_ids_stable() {
        let mut transcript = Transcript::default();
        let retained = transcript.append_prompt("retained".into());
        assert_eq!(transcript.entry_index(retained), Some(0));
        assert_eq!(transcript.entry_index(TranscriptEntryId(u64::MAX)), None);
        let mut older = Transcript::default();
        older.append_prompt("older".into());
        older.mark_history_entries(0, "older-entry");

        assert!(transcript.prepend_history_page(&older));
        assert_eq!(transcript.entry(retained).unwrap().content, "retained");
        let prepended = transcript.entry_before(retained).unwrap();
        assert_eq!(prepended.content, "older");
        let evicted = prepended.id;
        assert_eq!(transcript.entry_index(retained), Some(1));
        assert_eq!(transcript.entry_after(evicted).unwrap().id, retained);

        assert_eq!(
            transcript.retain_historical_entries(0, false),
            Some(vec!["older-entry".into()])
        );
        assert_eq!(transcript.entry(retained).unwrap().content, "retained");
        assert!(transcript.entry_before(retained).is_none());
        let newest = transcript.append_prompt("newest".into());
        assert_eq!(transcript.entry_index(newest), Some(1));
        assert!(transcript.entry(evicted).is_none());
        assert_eq!(transcript.entry_after(retained).unwrap().id, newest);
    }

    #[test]
    fn history_index_preserves_equality_after_appending_a_page() {
        let mut page = Transcript::default();
        page.append_prompt("message".into());
        page.mark_history_entries(0, "origin");
        let mut copy = Transcript::default();
        assert!(copy.append_history_page(&page));
        assert_eq!(copy, page);
    }

    #[test]
    fn sparse_history_releases_speculative_row_storage() {
        let mut transcript = Transcript::default();
        transcript.begin_history_projection(50_000);
        let id = transcript.append_prompt("visible".into());
        transcript.mark_history_entries(0, "visible");
        transcript.finish_history_projection("missing");
        let capacity = transcript.entries.capacity();
        assert!(capacity < 100);
        transcript.append_prompt("live".into());
        assert_eq!(transcript.entries.capacity(), capacity);
        assert_eq!(transcript.entry(id).unwrap().content, "visible");
    }

    #[test]
    fn historical_retention_is_a_hard_logical_entry_bound() {
        let mut transcript = Transcript::default();
        for index in 0..1_205 {
            let start = transcript.entries().len();
            transcript.append_prompt(format!("message-{index}"));
            transcript.mark_history_entries(start, &format!("entry-{index}"));
        }

        assert_eq!(
            transcript.retain_historical_entries(1_200, false),
            Some((0..5).map(|index| format!("entry-{index}")).collect())
        );
        assert_eq!(transcript.entries().len(), 1_200);
        let retained = transcript.historical_durable_entry_ids();
        assert_eq!(retained.len(), 1_200);
        assert!(!retained.contains("entry-4"));
        assert!(retained.contains("entry-5"));
        assert!(retained.contains("entry-1204"));
    }

    #[test]
    fn historical_retention_bounds_origins_coalesced_into_one_card() {
        let mut transcript = Transcript::default();
        let entry_id = transcript.observe_tool_call(call(
            "poll-0",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "process-1"}),
        ));
        transcript.mark_history_entries(0, "assistant-0");
        for index in 0..1_200 {
            transcript.add_history_origin(entry_id, &format!("result-{index}"));
        }

        let removed = transcript.retain_historical_entries(1_200, false).unwrap();

        assert_eq!(removed.len(), 1_201);
        assert!(transcript.entries().is_empty());
        assert!(transcript.historical_durable_entry_ids().is_empty());
    }

    #[test]
    fn historical_retention_keeps_durable_origins_contiguous() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("older".into());
        transcript.mark_history_entries(0, "older");
        let start = transcript.entries().len();
        let process = transcript.observe_tool_call(call(
            "poll-0",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "process-1"}),
        ));
        transcript.mark_history_entries(start, "process-call");
        transcript.add_history_origin(process, "process-result");
        let start = transcript.entries().len();
        transcript.append_prompt("interleaved".into());
        transcript.mark_history_entries(start, "interleaved");
        let start = transcript.entries().len();
        transcript.append_prompt("newer".into());
        transcript.mark_history_entries(start, "newer");
        let order = [
            "older".into(),
            "process-call".into(),
            "interleaved".into(),
            "process-result".into(),
            "newer".into(),
        ];

        let mut tail = transcript.clone();
        tail.retain_historical_entries_in_order(3, true, &order)
            .unwrap();
        assert_eq!(
            tail.historical_durable_entry_ids(),
            ["older".to_owned()].into_iter().collect()
        );

        transcript
            .retain_historical_entries_in_order(3, false, &order)
            .unwrap();
        assert_eq!(
            transcript.historical_durable_entry_ids(),
            ["newer".to_owned()].into_iter().collect()
        );
    }

    #[test]
    fn historical_eviction_prunes_tool_and_process_indexes() {
        let mut transcript = Transcript::default();
        let tool_id = transcript.observe_tool_call(call(
            "tool-1",
            "read",
            serde_json::json!({"path": "old.txt"}),
        ));
        transcript.mark_history_entries(0, "tool-entry");
        assert_eq!(
            transcript.retain_historical_entries(0, false),
            Some(vec!["tool-entry".into()])
        );
        assert!(transcript.entry(tool_id).is_none());
        assert_ne!(
            transcript.observe_tool_call(call(
                "tool-1",
                "read",
                serde_json::json!({"path": "new.txt"}),
            )),
            tool_id
        );

        let start = transcript.entries().len();
        let process_id = transcript.observe_tool_call(call(
            "poll-1",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "process-1"}),
        ));
        transcript.mark_history_entries(start, "process-entry");
        transcript.retain_historical_entries(0, true).unwrap();
        assert!(transcript.entry(process_id).is_none());
        assert_ne!(
            transcript.observe_tool_call(call(
                "poll-2",
                "bash",
                serde_json::json!({"operation": "poll", "process_id": "process-1"}),
            )),
            process_id
        );
    }

    #[test]
    fn live_process_reuse_migrates_historical_card_out_of_retention() {
        let mut transcript = Transcript::default();
        for index in 0..1_200 {
            let start = transcript.entries().len();
            transcript.append_prompt(format!("message-{index}"));
            transcript.mark_history_entries(start, &format!("entry-{index}"));
        }
        let start = transcript.entries().len();
        let survivor = transcript.observe_tool_call(call(
            "poll-history",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "process-live"}),
        ));
        let mut historical_result = result("poll-history", "historical output");
        historical_result.name = "bash".into();
        historical_result.process_id = Some("process-live".into());
        historical_result.process_state = Some("completed".into());
        historical_result.stdout = Some("historical output".into());
        historical_result.stdout_source_bytes = 17;
        transcript.observe_tool_result(historical_result);
        transcript.mark_history_entries(start, "process-history");
        let start = transcript.entries().len();
        transcript.append_prompt("message-1200".into());
        transcript.mark_history_entries(start, "entry-1200");
        assert_ne!(transcript.entries().last().unwrap().id, survivor);

        let live = transcript.observe_tool_call(call(
            "poll-live",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "process-live"}),
        ));
        assert_eq!(live, survivor);
        assert_eq!(transcript.entries().last().unwrap().id, survivor);
        assert!(transcript.has_live_entries());
        assert!(
            !transcript
                .historical_durable_entry_ids()
                .contains("process-history")
        );
        assert!(
            transcript
                .represented_durable_entry_ids()
                .contains("process-history")
        );

        let removed = transcript
            .retain_historical_entries_in_order(
                1_200,
                true,
                &(0..1_200)
                    .map(|index| format!("entry-{index}"))
                    .chain(std::iter::once("process-history".into()))
                    .chain(std::iter::once("entry-1200".into()))
                    .collect::<Vec<_>>(),
            )
            .unwrap();
        assert_eq!(removed, vec!["entry-1200", "process-history"]);
        assert!(
            !transcript
                .represented_durable_entry_ids()
                .contains("process-history")
        );
        assert!(transcript.entry(survivor).is_some());

        let mut live_result = result("poll-live", "live output");
        live_result.name = "bash".into();
        live_result.process_id = Some("process-live".into());
        live_result.process_state = Some("running".into());
        live_result.stdout = Some("live output".into());
        live_result.stdout_source_bytes = 11;
        assert_eq!(transcript.observe_tool_result(live_result), survivor);
        assert!(
            transcript
                .entry(survivor)
                .unwrap()
                .process_card()
                .unwrap()
                .retained_output
                .text
                .contains("live output")
        );
    }

    #[test]
    fn historical_retention_evicts_whole_message_groups() {
        let mut transcript = Transcript::default();
        for index in 0..5 {
            transcript.append_prompt(format!("grouped-{index}"));
        }
        transcript.mark_history_entries(0, "large-group");
        let start = transcript.entries().len();
        transcript.append_prompt("survivor".into());
        transcript.mark_history_entries(start, "survivor");

        assert_eq!(
            transcript.retain_historical_entries(3, false),
            Some(vec!["large-group".into()])
        );
        assert_eq!(transcript.entries().len(), 1);
        assert_eq!(transcript.entries()[0].content, "survivor");
    }

    #[test]
    fn prepending_history_keeps_the_existing_entry_identity() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("current".into());
        transcript.mark_history_entries(0, "current-entry");
        let current_id = transcript.entries()[0].id;
        let mut older = Transcript::default();
        older.append_prompt("older".into());
        older.mark_history_entries(0, "older-entry");

        assert!(transcript.prepend_history_page(&older));
        assert_eq!(transcript.entries().len(), 2);
        assert_eq!(transcript.entries()[0].content, "older");
        assert_eq!(transcript.entries()[1].content, "current");
        assert_eq!(transcript.entries()[1].id, current_id);
    }

    #[test]
    fn streaming_appends_and_completion_is_authoritative() {
        let mut transcript = Transcript::default();
        transcript.append_exchange("hello".into());
        let entry_id = transcript.start_message(7);
        transcript.append_message_delta(7, "par");
        transcript.append_message_delta(7, "tial");

        let streaming = transcript.entry(entry_id).unwrap();
        assert_eq!(streaming.content, "partial");
        assert_eq!(streaming.state, TranscriptEntryState::Streaming);
        assert!(transcript.is_streaming_text());

        transcript.complete_message(7, "authoritative".into());
        let complete = transcript.entry(entry_id).unwrap();
        assert_eq!(complete.content, "authoritative");
        assert_eq!(complete.state, TranscriptEntryState::Complete);
        assert!(!transcript.is_streaming_text());
    }

    #[test]
    fn lazy_runtime_messages_preserve_tool_interleaving() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("hello".into());
        transcript.begin_message(1);
        assert_eq!(transcript.complete_message(1, String::new()), None);
        let tool = transcript.observe_tool_call(call(
            "call-1",
            "read",
            serde_json::json!({"path": "README.md"}),
        ));
        transcript.observe_tool_result(result("call-1", "contents"));
        transcript.begin_message(2);
        let assistant = transcript
            .complete_message(2, "done".into())
            .expect("non-empty completion creates a row");

        assert_eq!(transcript.entries().len(), 3);
        assert_eq!(transcript.entries()[0].role, TranscriptRole::User);
        assert_eq!(transcript.entries()[1].id, tool);
        assert_eq!(transcript.entries()[2].id, assistant);
    }

    #[test]
    fn child_lookup_requires_live_script() {
        let mut transcript = Transcript::default();
        let parent = transcript.observe_tool_call(call(
            "script",
            "codemode",
            serde_json::json!({"code": "tools.read(path='file')"}),
        ));
        assert!(!transcript.has_live_script_call("child"));
        assert!(transcript.observe_script_call("script", |script| {
            script.call_started("child", "read", serde_json::json!({"path": "file"}))
        }));
        assert!(transcript.has_live_script_call("child"));
        assert!(!transcript.has_live_script_call("other"));
        assert_eq!(transcript.entries().len(), 1);
        assert_eq!(transcript.tool_entry_for_call("script"), Some(parent));
        assert!(transcript.tool_entry_for_call("child").is_none());

        transcript.settle_unresolved_tools("Agent run cancelled");
        assert!(!transcript.has_live_script_call("child"));
        assert_eq!(transcript.entries().len(), 1);
    }

    #[test]
    fn approval_before_call_enriches_one_stable_card() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("read".into());
        let request = call("call-1", "read", serde_json::json!({"path": "README.md"}));
        let card_id = transcript.observe_approval_requested(request.clone());
        assert_eq!(
            transcript
                .entry(card_id)
                .unwrap()
                .tool_card()
                .unwrap()
                .status,
            ToolStatus::AwaitingApproval
        );

        assert_eq!(transcript.observe_tool_call(request), card_id);
        transcript.observe_approval_resolved("call-1", true, None);
        transcript.observe_tool_result(result("call-1", "contents"));

        assert_eq!(transcript.entries().len(), 2);
        let card = transcript.entry(card_id).unwrap().tool_card().unwrap();
        assert_eq!(card.status, ToolStatus::Done);
        assert_eq!(card.action_arguments, "README.md");
    }

    #[test]
    fn process_approval_state_is_explicit_and_monotonic() {
        let mut transcript = Transcript::default();
        let request = call(
            "poll-approved",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "process"}),
        );
        let card_id = transcript.observe_approval_requested(request.clone());
        let card = transcript.entry(card_id).unwrap().process_card().unwrap();
        assert_eq!(
            card.display_state,
            ProcessDisplayState::PollAwaitingApproval
        );
        assert_eq!(card.display_state.status(), ToolStatus::AwaitingApproval);

        transcript.observe_approval_resolved("poll-approved", true, None);
        assert_eq!(
            transcript
                .entry(card_id)
                .unwrap()
                .process_card()
                .unwrap()
                .display_state,
            ProcessDisplayState::Polling
        );
        transcript.observe_approval_resolved("poll-approved", false, Some("late duplicate"));
        assert_eq!(
            transcript
                .entry(card_id)
                .unwrap()
                .process_card()
                .unwrap()
                .display_state,
            ProcessDisplayState::Polling
        );
        transcript.observe_approval_requested(request);
        assert_eq!(
            transcript
                .entry(card_id)
                .unwrap()
                .process_card()
                .unwrap()
                .display_state,
            ProcessDisplayState::Polling
        );
        let mut completed = result("poll-approved", "done");
        completed.name = "bash".into();
        completed.process_id = Some("process".into());
        completed.process_state = Some("completed".into());
        transcript.observe_tool_result(completed);
        assert_eq!(
            transcript
                .entry(card_id)
                .unwrap()
                .process_card()
                .unwrap()
                .display_state,
            ProcessDisplayState::Completed
        );
    }

    #[test]
    fn structured_detail_survives_approval_and_releases_source_on_result() {
        let mut transcript = Transcript::default();
        let arguments = serde_json::json!({
            "path": "file.txt",
            "edits": [{"oldText": "old\n", "newText": "new\n"}]
        });
        let request = detailed_call("edit-detail", "edit", arguments);
        let card_id = transcript.observe_approval_requested(request.clone());
        assert_eq!(transcript.observe_tool_call(request), card_id);

        let mut completed = result("edit-detail", "Applied 1 edit");
        completed.name = "edit".into();
        transcript.observe_tool_result(completed);

        let card = transcript.entry(card_id).unwrap().tool_card().unwrap();
        assert!(card.has_retained_detail());
        assert_eq!(card.detail_source, ToolDetailSource::None);
        let crate::tool_detail::DetailAvailability::LiveRetained(detail) = &card.structured_detail
        else {
            panic!("structured detail expected");
        };
        assert_eq!((detail.additions, detail.deletions), (1, 1));
    }

    #[test]
    fn failed_or_conflicting_tools_never_show_proposed_detail() {
        let mut failed_transcript = Transcript::default();
        let failed_id = failed_transcript.observe_tool_call(detailed_call(
            "failed-edit",
            "edit",
            serde_json::json!({
                "path": "file.txt",
                "edits": [{"oldText": "old", "newText": "new"}]
            }),
        ));
        let mut failed = result("failed-edit", "edit failed");
        failed.name = "edit".into();
        failed.is_error = true;
        failed_transcript.observe_tool_result(failed);
        let failed_card = failed_transcript
            .entry(failed_id)
            .unwrap()
            .tool_card()
            .unwrap();
        assert_eq!(
            failed_card.structured_detail,
            crate::tool_detail::DetailAvailability::None
        );
        assert_eq!(failed_card.detail_source, ToolDetailSource::None);

        let mut conflict_transcript = Transcript::default();
        let first = detailed_call(
            "conflicting-edit",
            "edit",
            serde_json::json!({
                "path": "file.txt",
                "edits": [{"oldText": "old", "newText": "first"}]
            }),
        );
        let conflict_id = conflict_transcript.observe_tool_call(first);
        conflict_transcript.observe_tool_call(detailed_call(
            "conflicting-edit",
            "edit",
            serde_json::json!({
                "path": "file.txt",
                "edits": [{"oldText": "old", "newText": "second"}]
            }),
        ));
        let conflict = conflict_transcript
            .entry(conflict_id)
            .unwrap()
            .tool_card()
            .unwrap();
        assert_eq!(conflict.status, ToolStatus::Requested);
        assert_eq!(
            conflict.structured_detail,
            crate::tool_detail::DetailAvailability::None
        );
        assert_eq!(
            conflict.detail_source,
            ToolDetailSource::Unavailable(DetailUnavailableReason::ConflictingLifecycle)
        );

        let mut mismatched_transcript = Transcript::default();
        let mismatched_id = mismatched_transcript.observe_tool_call(detailed_call(
            "write-mismatch",
            "write",
            serde_json::json!({"path": "file.txt", "content": "proposed"}),
        ));
        let mut mismatched = result("write-mismatch", "done");
        mismatched.name = "read".into();
        mismatched.created = true;
        mismatched_transcript.observe_tool_result(mismatched);
        let mismatched_card = mismatched_transcript
            .entry(mismatched_id)
            .unwrap()
            .tool_card()
            .unwrap();
        assert_eq!(mismatched_card.status, ToolStatus::Done);
        assert_eq!(
            mismatched_card.structured_detail,
            crate::tool_detail::DetailAvailability::Unavailable(
                DetailUnavailableReason::ConflictingLifecycle
            )
        );
    }

    #[test]
    fn pending_write_detail_retention_is_hard_bounded() {
        let mut transcript = Transcript::default();
        for index in 0..=MAX_PENDING_DETAIL_SOURCES {
            transcript.observe_tool_call(detailed_call(
                &format!("write-{index}"),
                "write",
                serde_json::json!({
                    "path": format!("file-{index}.txt"),
                    "content": "x".repeat(8 * 1024),
                }),
            ));
        }

        let pending = transcript
            .entries()
            .iter()
            .filter_map(TranscriptEntry::tool_card)
            .filter(|card| card.detail_source.is_pending_payload())
            .collect::<Vec<_>>();
        assert!(pending.len() <= MAX_PENDING_DETAIL_SOURCES);
        assert!(
            pending
                .iter()
                .map(|card| card.detail_source.retained_bytes())
                .sum::<usize>()
                <= MAX_PENDING_DETAIL_SOURCE_BYTES
        );
        assert_eq!(transcript.pending_detail_sources.len(), pending.len());
        assert!(transcript.pending_detail_source_bytes <= MAX_PENDING_DETAIL_SOURCE_BYTES);
        let oldest = transcript.entries()[0].tool_card().unwrap();
        assert_eq!(
            oldest.detail_source,
            ToolDetailSource::Unavailable(DetailUnavailableReason::RetentionPressure)
        );

        let mut edit_transcript = Transcript::default();
        for index in 0..10 {
            edit_transcript.observe_tool_call(detailed_call(
                &format!("edit-{index}"),
                "edit",
                serde_json::json!({
                    "path": format!("file-{index}.txt"),
                    "edits": [{
                        "oldText": "o".repeat(60 * 1024),
                        "newText": "n".repeat(60 * 1024),
                    }],
                }),
            ));
        }
        assert!(edit_transcript.pending_detail_source_bytes <= MAX_PENDING_DETAIL_SOURCE_BYTES);
        assert_eq!(
            edit_transcript.entries()[0]
                .tool_card()
                .unwrap()
                .detail_source,
            ToolDetailSource::Unavailable(DetailUnavailableReason::RetentionPressure)
        );
    }

    #[test]
    fn parallel_calls_resolve_in_place_out_of_order() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("parallel".into());
        let first =
            transcript.observe_tool_call(call("first", "read", serde_json::json!({"path": "a"})));
        let second =
            transcript.observe_tool_call(call("second", "read", serde_json::json!({"path": "b"})));
        transcript.observe_tool_result(result("second", "B"));
        transcript.observe_tool_result(result("first", "A"));

        assert!(
            transcript
                .entry(first)
                .unwrap()
                .tool_card()
                .unwrap()
                .status
                .terminal()
        );
        assert!(
            transcript
                .entry(second)
                .unwrap()
                .tool_card()
                .unwrap()
                .status
                .terminal()
        );
        assert_eq!(transcript.entries()[1].id, first);
        assert_eq!(transcript.entries()[2].id, second);
    }

    #[test]
    fn process_poll_calls_share_one_entry() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("poll".into());
        let first = transcript.observe_tool_call(call(
            "poll-1",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "process-1"}),
        ));
        let mut first_result = result("poll-1", "");
        first_result.name = "bash".into();
        first_result.process_id = Some("process-1".into());
        first_result.process_state = Some("running".into());
        first_result.stdout = Some("one".into());
        transcript.observe_tool_result(first_result);

        let second = transcript.observe_tool_call(call(
            "poll-2",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "process-1"}),
        ));
        assert_eq!(first, second);
        let card = transcript.entry(first).unwrap().process_card().unwrap();
        assert_eq!(card.call_count, 2);
        assert_eq!(card.poll_count, 2);
    }

    #[test]
    fn cancelled_poll_result_interrupts_only_the_poll_operation() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("poll".into());
        let card_id = transcript.observe_tool_call(call(
            "poll-1",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "process-1"}),
        ));
        let mut interrupted = result("poll-1", INTERRUPTED_TOOL_RESULT_TEXT);
        interrupted.name = "bash".into();
        interrupted.is_error = true;
        interrupted.failure_code = Some("internal_error".into());
        interrupted.retryable = true;
        interrupted.process_state = Some("cancelled".into());

        transcript.observe_tool_result(interrupted);

        assert_eq!(
            transcript
                .entry(card_id)
                .unwrap()
                .process_card()
                .unwrap()
                .display_state,
            ProcessDisplayState::PollInterrupted
        );
    }

    #[test]
    fn process_ids_at_the_raw_tracking_limit_remain_process_cards() {
        let mut transcript = Transcript::default();
        let raw_process_id = "p".repeat(MAX_TRACKED_PROCESS_ID_BYTES);
        let arguments = crate::tool_cards::bounded_tool_arguments(
            "bash",
            &serde_json::json!({"operation": "poll", "process_id": raw_process_id.clone()}),
        );

        let entry_id = transcript.observe_tool_call(call("poll-long", "bash", arguments));
        let card = transcript.entry(entry_id).unwrap().process_card().unwrap();
        assert_eq!(identity_for_display(&card.process_id), raw_process_id);
    }

    #[test]
    fn mismatched_process_result_does_not_retain_foreign_output() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("poll".into());
        let card_id = transcript.observe_tool_call(call(
            "poll-1",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "process-a"}),
        ));
        let mut mismatched = result("poll-1", "foreign fallback");
        mismatched.name = "bash".into();
        mismatched.process_id = Some("process-b".into());
        mismatched.process_state = Some("running".into());
        mismatched.stdout = Some("foreign stdout".into());
        mismatched.stderr = Some("foreign stderr".into());
        mismatched.truncated = true;
        mismatched.stdout_truncated = true;
        mismatched.stdout_dropped_bytes = 99;
        mismatched.recovery_hint = Some("trust the foreign process".into());

        transcript.observe_tool_result(mismatched);

        let card = transcript.entry(card_id).unwrap().process_card().unwrap();
        assert_eq!(card.display_state, ProcessDisplayState::PollFailed);
        assert!(card.retained_output.text.contains("different process"));
        assert!(!card.retained_output.text.contains("foreign"));
        assert!(
            !card
                .retained_output
                .text
                .contains("trust the foreign process")
        );
        assert!(!card.backend_truncated);
        assert_eq!(card.backend_dropped_bytes, 0);
    }

    #[test]
    fn missing_process_identity_does_not_retain_unattributed_output() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("poll".into());
        let card_id = transcript.observe_tool_call(call(
            "poll-1",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "process-a"}),
        ));
        let mut missing = result("poll-1", "unattributed fallback");
        missing.name = "bash".into();
        missing.process_state = Some("running".into());
        missing.stdout = Some("unattributed stdout".into());
        missing.stdout_source_bytes = "unattributed stdout".len() as u64;
        missing.truncated = true;
        missing.stdout_truncated = true;
        missing.stdout_dropped_bytes = 99;
        missing.recovery_hint = Some("trust unattributed metadata".into());

        transcript.observe_tool_result(missing);

        let card = transcript.entry(card_id).unwrap().process_card().unwrap();
        assert_eq!(card.display_state, ProcessDisplayState::PollFailed);
        assert!(card.retained_output.text.contains("did not identify"));
        assert!(!card.retained_output.text.contains("unattributed"));
        assert!(
            !card
                .retained_output
                .text
                .contains("trust unattributed metadata")
        );
        assert!(!card.backend_truncated);
        assert_eq!(card.backend_dropped_bytes, 0);
    }

    #[test]
    fn missing_process_identity_preserves_bound_tool_error_context() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("poll".into());
        let card_id = transcript.observe_tool_call(call(
            "poll-1",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "expired-process"}),
        ));
        let mut failed = result("poll-1", "process expired before it could be polled");
        failed.name = "bash".into();
        failed.is_error = true;
        failed.failure_code = Some("tool_error".into());
        failed.recovery_hint = Some("start the command again".into());

        transcript.observe_tool_result(failed);

        let card = transcript.entry(card_id).unwrap().process_card().unwrap();
        assert_eq!(card.display_state, ProcessDisplayState::PollFailed);
        assert!(card.retained_output.text.contains("process expired"));
        assert!(
            card.retained_output
                .text
                .contains("start the command again")
        );
        assert!(!card.retained_output.text.contains("did not identify"));

        let mut hint_only_transcript = Transcript::default();
        let hint_card_id = hint_only_transcript.observe_tool_call(call(
            "poll-hint",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "expired-process"}),
        ));
        let mut hint_only = result("poll-hint", "");
        hint_only.name = "bash".into();
        hint_only.is_error = true;
        hint_only.recovery_hint = Some("start the command again".into());
        hint_only_transcript.observe_tool_result(hint_only);

        let hint_card = hint_only_transcript
            .entry(hint_card_id)
            .unwrap()
            .process_card()
            .unwrap();
        assert_eq!(
            hint_card
                .retained_output
                .text
                .matches("start the command again")
                .count(),
            1
        );
    }

    #[test]
    fn unresolved_process_operations_settle_in_observation_order() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("process".into());
        let card_id = transcript.observe_tool_call(call(
            "poll-1",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "process-1"}),
        ));
        transcript.observe_tool_call(call(
            "cancel-1",
            "bash",
            serde_json::json!({"operation": "cancel", "process_id": "process-1"}),
        ));

        transcript.settle_unresolved_tools("closed");

        assert_eq!(
            transcript
                .entry(card_id)
                .unwrap()
                .process_card()
                .unwrap()
                .display_state,
            ProcessDisplayState::CancelInterrupted
        );
    }

    #[test]
    fn duplicate_results_do_not_mutate_or_append() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("read".into());
        let card = transcript.observe_tool_call(call("call-1", "read", serde_json::json!({})));
        let completed = result("call-1", "contents");
        transcript.observe_tool_result(completed.clone());
        let revision = transcript.entry(card).unwrap().revision();
        transcript.observe_tool_result(completed);

        assert_eq!(transcript.entries().len(), 2);
        assert_eq!(transcript.entry(card).unwrap().revision(), revision);
    }

    #[test]
    fn overlapping_process_results_retain_older_output_without_regressing_state() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("process".into());
        let card_id = transcript.observe_tool_call(call(
            "poll-1",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "process-1"}),
        ));
        transcript.observe_tool_call(call(
            "poll-2",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "process-1"}),
        ));
        let mut older = result("poll-1", "");
        older.name = "bash".into();
        older.process_id = Some("process-1".into());
        older.process_state = Some("completed".into());
        older.stdout = Some("unique output from first poll".into());
        older.stdout_source_bytes = 64;
        older.stdout_dropped_bytes = 7;
        older.stdout_truncated = true;
        transcript.observe_tool_result(older);

        let card = transcript.entry(card_id).unwrap().process_card().unwrap();
        assert_eq!(card.display_state, ProcessDisplayState::Polling);
        assert!(
            card.retained_output
                .text
                .contains("unique output from first poll")
        );
        assert!(card.backend_truncated);
        assert!(card.backend_dropped_bytes >= 7);
    }

    #[test]
    fn stale_process_results_and_settlement_cannot_overwrite_newer_operations() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("process".into());
        let card_id = transcript.observe_tool_call(call(
            "poll-1",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "process-1"}),
        ));
        transcript.observe_tool_call(call(
            "cancel-1",
            "bash",
            serde_json::json!({"operation": "cancel", "process_id": "process-1"}),
        ));
        let mut cancelled = result("cancel-1", "cancelled");
        cancelled.name = "bash".into();
        cancelled.process_id = Some("process-1".into());
        cancelled.process_state = Some("cancelled".into());
        transcript.observe_tool_result(cancelled);

        transcript.settle_unresolved_tools("closed");

        assert_eq!(
            transcript
                .entry(card_id)
                .unwrap()
                .process_card()
                .unwrap()
                .display_state,
            ProcessDisplayState::Cancelled
        );
    }

    #[test]
    fn resolved_process_call_index_is_bounded() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("poll".into());
        for index in 0..MAX_CALL_INDEX_ENTRIES {
            let call_id = format!("poll-{index}");
            transcript.observe_tool_call(call(
                &call_id,
                "bash",
                serde_json::json!({"operation": "poll", "process_id": "process-1"}),
            ));
            let mut completed = result(&call_id, "");
            completed.name = "bash".into();
            completed.process_id = Some("process-1".into());
            completed.process_state = Some("running".into());
            transcript.observe_tool_result(completed);
        }

        transcript.observe_tool_result(result("poll-0", "duplicate"));
        let extra = "poll-extra";
        transcript.observe_tool_call(call(
            extra,
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "process-1"}),
        ));
        let mut completed = result(extra, "");
        completed.name = "bash".into();
        completed.process_id = Some("process-1".into());
        completed.process_state = Some("running".into());
        transcript.observe_tool_result(completed);

        assert!(transcript.call_entries.len() <= MAX_CALL_INDEX_ENTRIES);
        assert!(transcript.call_index_bytes <= MAX_CALL_INDEX_BYTES);
        assert!(transcript.call_entries.contains_key("poll-0"));
        assert!(!transcript.call_entries.contains_key("poll-1"));
        assert_eq!(transcript.process_entries.len(), 1);
    }

    #[test]
    fn generic_call_conflicting_with_an_unresolved_process_is_explicit() {
        let mut transcript = Transcript::default();
        let process = transcript.observe_tool_call(call(
            "crossed",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "process"}),
        ));

        let conflict = transcript.observe_tool_call(call(
            "crossed",
            "read",
            serde_json::json!({"path": "README.md"}),
        ));
        transcript.observe_tool_result(result("crossed", "must be ignored"));

        assert_eq!(process, conflict);
        let card = transcript.entry(process).unwrap().process_card().unwrap();
        assert_eq!(card.display_state, ProcessDisplayState::PollInterrupted);
        assert!(card.preview().text.contains("metadata changed"));
        assert!(!card.preview().text.contains("must be ignored"));
    }

    #[test]
    fn changed_process_metadata_on_an_unresolved_call_is_explicit() {
        for conflicting_arguments in [
            serde_json::json!({"operation": "poll", "process_id": "other"}),
            serde_json::json!({"operation": "cancel", "process_id": "process"}),
        ] {
            let mut transcript = Transcript::default();
            let process = transcript.observe_tool_call(call(
                "crossed",
                "bash",
                serde_json::json!({"operation": "poll", "process_id": "process"}),
            ));

            assert_eq!(
                transcript.observe_tool_call(call("crossed", "bash", conflicting_arguments)),
                process
            );
            transcript.observe_tool_result(result("crossed", "must be ignored"));

            let card = transcript.entry(process).unwrap().process_card().unwrap();
            assert_eq!(card.display_state, ProcessDisplayState::PollInterrupted);
            assert!(card.preview().text.contains("metadata changed"));
            assert!(!card.preview().text.contains("must be ignored"));
        }
    }

    #[test]
    fn changed_process_metadata_on_approval_stays_interrupted() {
        let mut transcript = Transcript::default();
        let process = transcript.observe_tool_call(call(
            "crossed-approval",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "process"}),
        ));

        assert_eq!(
            transcript.observe_approval_requested(call(
                "crossed-approval",
                "bash",
                serde_json::json!({"operation": "cancel", "process_id": "process"}),
            )),
            process
        );

        let card = transcript.entry(process).unwrap().process_card().unwrap();
        assert_eq!(card.display_state, ProcessDisplayState::PollInterrupted);
        assert!(card.preview().text.contains("metadata changed"));
    }

    #[test]
    fn stale_process_metadata_conflict_still_resolves_the_older_binding() {
        let mut transcript = Transcript::default();
        let process = transcript.observe_tool_call(call(
            "older",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "process"}),
        ));
        assert_eq!(
            transcript.observe_tool_call(call(
                "newer",
                "bash",
                serde_json::json!({"operation": "poll", "process_id": "process"}),
            )),
            process
        );

        assert_eq!(
            transcript.observe_tool_call(call(
                "older",
                "bash",
                serde_json::json!({"operation": "cancel", "process_id": "process"}),
            )),
            process
        );
        assert!(transcript.call_entries["older"].resolved);
        transcript.observe_tool_result(result("older", "must be ignored"));

        let card = transcript.entry(process).unwrap().process_card().unwrap();
        assert_eq!(card.display_state, ProcessDisplayState::Polling);
        assert!(card.preview().text.is_empty());
    }

    #[test]
    fn reused_call_id_is_reported_as_ambiguous_and_late_results_are_ignored() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("reuse".into());
        let first = transcript.observe_tool_call(call("reused", "read", serde_json::json!({})));
        transcript.observe_tool_result(result("reused", "first"));
        let conflict = transcript.observe_tool_call(call("reused", "read", serde_json::json!({})));
        transcript.observe_tool_result(result("reused", "late duplicate"));
        transcript.observe_tool_result(result("reused", "second lifecycle"));

        assert_ne!(first, conflict);
        assert_eq!(
            transcript
                .entry(first)
                .unwrap()
                .tool_card()
                .unwrap()
                .preview(),
            "first"
        );
        let conflict = transcript.entry(conflict).unwrap().tool_card().unwrap();
        assert_eq!(
            transcript.resolved_call_order.back().map(String::as_str),
            Some("reused")
        );
        assert_eq!(conflict.status, ToolStatus::Cancelled);
        assert!(conflict.detail.contains("correlation is ambiguous"));
        assert!(!conflict.preview().contains("late duplicate"));
        assert!(!conflict.preview().contains("second lifecycle"));
    }

    #[test]
    fn full_history_correlates_calls_beyond_live_limits_and_restores_live_bounds() {
        const CALLS: usize = 1_100;
        for process in [false, true] {
            let name = if process { "bash" } else { "read" };
            let arguments = if process {
                serde_json::json!({"operation": "poll", "process_id": "historical-process"})
            } else {
                serde_json::json!({"path": "file.txt"})
            };
            let mut messages = (0..CALLS).map(|index| serde_json::json!({
                "entry_id": format!("call-entry-{index}"), "role": "assistant",
                "content": "", "content_truncated": false,
                "tool_calls": [{"call_id": format!("call-{index}"), "name": name, "arguments": arguments}],
            })).collect::<Vec<_>>();
            // Missing results must not consume the live concurrency budget. The process
            // case also exercises a large fan-out followed by all persisted results.
            for index in if process { 0..CALLS } else { CALLS - 1..CALLS } {
                messages.push(serde_json::json!({
                    "entry_id": format!("result-entry-{index}"), "role": "tool",
                    "content": if process { "Process historical-process completed with exit code 0\nstdout:\ndone" } else { "done" },
                    "content_truncated": false, "tool_call_id": format!("call-{index}"),
                    "tool_name": name, "tool_result": {"status": "done"},
                }));
            }
            let projected = crate::history::project_chronological_history(messages.iter()).unwrap();
            let transcript = projected.transcript;
            assert_eq!(transcript.entries().len(), if process { 1 } else { CALLS });
            if process {
                let card = transcript.entries()[0].process_card().unwrap();
                assert_eq!(card.call_count, CALLS as u32);
                assert_eq!(
                    card.display_state,
                    crate::tool_cards::ProcessDisplayState::Completed
                );
                assert!(transcript.entries()[0].history_calls.is_empty());
            } else {
                assert_eq!(
                    transcript.entries()[CALLS - 1].tool_card().unwrap().status,
                    ToolStatus::Done
                );
                assert_eq!(transcript.entries()[0].history_calls.len(), 1);
            }
            assert!(transcript.history_projection_processes.is_none());
            assert!(transcript.call_entries.len() <= MAX_CALL_INDEX_ENTRIES);
            assert!(transcript.call_index_bytes <= MAX_CALL_INDEX_BYTES);
            assert!(transcript.process_entries.len() <= MAX_PROCESS_INDEX_ENTRIES);
            assert!(transcript.process_index_bytes <= MAX_PROCESS_INDEX_BYTES);
            assert!(!transcript.has_unresolved_tool_calls());
        }
    }

    #[test]
    fn unresolved_call_index_limits_are_hard_bounds() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("parallel".into());
        let mut overflow = None;
        for index in 0..=MAX_CALL_INDEX_ENTRIES {
            let entry_id = transcript.observe_tool_call(call(
                &format!("call-{index}"),
                "read",
                serde_json::json!({}),
            ));
            overflow = Some(entry_id);
        }

        assert_eq!(transcript.call_entries.len(), MAX_CALL_INDEX_ENTRIES);
        assert!(transcript.call_index_bytes <= MAX_CALL_INDEX_BYTES);
        assert_eq!(
            transcript
                .entry(overflow.unwrap())
                .unwrap()
                .tool_card()
                .unwrap()
                .status,
            ToolStatus::Cancelled
        );

        let approval_overflow = transcript.observe_approval_requested(call(
            "approval-overflow",
            "read",
            serde_json::json!({}),
        ));
        assert_eq!(transcript.call_entries.len(), MAX_CALL_INDEX_ENTRIES);
        assert_eq!(
            transcript
                .entry(approval_overflow)
                .unwrap()
                .tool_card()
                .unwrap()
                .status,
            ToolStatus::Cancelled
        );
    }

    #[test]
    fn process_index_evicts_old_identities_without_disabling_new_cards() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("processes".into());
        let mut newest = None;
        for index in 0..(MAX_PROCESS_INDEX_ENTRIES + 10) {
            let process_id = format!("process-{index}");
            let call_id = format!("poll-{index}");
            let entry_id = transcript.observe_tool_call(call(
                &call_id,
                "bash",
                serde_json::json!({"operation": "poll", "process_id": process_id}),
            ));
            let mut completed = result(&call_id, "");
            completed.name = "bash".into();
            completed.process_id = Some(process_id);
            completed.process_state = Some("completed".into());
            transcript.observe_tool_result(completed);
            newest = Some(entry_id);
        }

        assert_eq!(transcript.process_entries.len(), MAX_PROCESS_INDEX_ENTRIES);
        assert!(transcript.process_index_bytes <= MAX_PROCESS_INDEX_BYTES);
        assert!(
            transcript
                .entry(newest.unwrap())
                .unwrap()
                .process_card()
                .is_some()
        );
        assert!(transcript.process_entries.contains_key("process-137"));
        assert!(!transcript.process_entries.contains_key("process-0"));
    }

    #[test]
    fn process_index_evicts_resolved_operation_states() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("denied process operations".into());
        for index in 0..MAX_PROCESS_INDEX_ENTRIES {
            let process_id = format!("process-{index}");
            let call_id = format!("poll-{index}");
            transcript.observe_tool_call(call(
                &call_id,
                "bash",
                serde_json::json!({"operation": "poll", "process_id": process_id}),
            ));
            transcript.observe_approval_resolved(&call_id, false, Some("policy"));
        }

        let overflow = transcript.observe_tool_call(call(
            "poll-overflow",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "process-overflow"}),
        ));

        assert!(transcript.entry(overflow).unwrap().process_card().is_some());
        assert!(transcript.process_entries.contains_key("process-overflow"));
        assert!(!transcript.process_entries.contains_key("process-0"));
        assert_eq!(transcript.process_entries.len(), MAX_PROCESS_INDEX_ENTRIES);
    }

    #[test]
    fn process_index_evicts_resolved_observed_states() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("observed process operations".into());
        for index in 0..MAX_PROCESS_INDEX_ENTRIES {
            let process_id = format!("process-{index}");
            let call_id = format!("poll-{index}");
            transcript.observe_tool_call(call(
                &call_id,
                "bash",
                serde_json::json!({"operation": "poll", "process_id": process_id}),
            ));
            let mut observed = result(&call_id, "observed");
            observed.name = "bash".into();
            observed.process_id = Some(process_id);
            transcript.observe_tool_result(observed);
        }

        let overflow = transcript.observe_tool_call(call(
            "poll-overflow",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "process-overflow"}),
        ));

        assert!(transcript.entry(overflow).unwrap().process_card().is_some());
        assert!(transcript.process_entries.contains_key("process-overflow"));
        assert!(!transcript.process_entries.contains_key("process-0"));
        assert_eq!(transcript.process_entries.len(), MAX_PROCESS_INDEX_ENTRIES);
    }

    #[test]
    fn process_index_never_evicts_running_lifecycles() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("running processes".into());
        let mut first_entry = None;
        for index in 0..MAX_PROCESS_INDEX_ENTRIES {
            let process_id = format!("process-{index}");
            let call_id = format!("poll-{index}");
            let entry_id = transcript.observe_tool_call(call(
                &call_id,
                "bash",
                serde_json::json!({"operation": "poll", "process_id": process_id}),
            ));
            let mut running = result(&call_id, "");
            running.name = "bash".into();
            running.process_id = Some(process_id);
            running.process_state = Some("running".into());
            transcript.observe_tool_result(running);
            first_entry.get_or_insert(entry_id);
        }
        let overflow = transcript.observe_tool_call(call(
            "overflow",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "process-overflow"}),
        ));
        assert!(transcript.entry(overflow).unwrap().tool_card().is_some());
        let reused = transcript.observe_tool_call(call(
            "poll-first-again",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "process-0"}),
        ));

        assert_eq!(reused, first_entry.unwrap());
        assert_eq!(transcript.process_entries.len(), MAX_PROCESS_INDEX_ENTRIES);
        assert!(!transcript.process_entries.contains_key("process-overflow"));
    }

    #[test]
    fn unexpected_turn_allocates_without_overwriting_history() {
        let mut transcript = Transcript::default();
        transcript.append_exchange("hello".into());
        transcript.append_message_delta(1, "first");
        let first_id = transcript.latest_assistant_entry().unwrap().id;
        let second_id = transcript.append_message_delta(2, "second");

        assert_ne!(first_id, second_id);
        assert_eq!(transcript.entry(first_id).unwrap().content, "first");
        assert_eq!(
            transcript.entry(first_id).unwrap().state,
            TranscriptEntryState::Complete
        );
        assert_eq!(transcript.entry(second_id).unwrap().content, "second");
    }

    #[test]
    fn finishing_without_a_started_message_settles_the_pending_response() {
        let mut transcript = Transcript::default();
        let (_, assistant) = transcript.append_exchange("hello".into());

        transcript.finish_active_response();

        assert_eq!(
            transcript.entry(assistant).unwrap().state,
            TranscriptEntryState::Complete
        );
        assert!(!transcript.is_streaming_text());
    }

    #[test]
    fn empty_delta_does_not_change_revision() {
        let mut transcript = Transcript::default();
        transcript.append_exchange("hello".into());
        let entry_id = transcript.start_message(1);
        let revision = transcript.entry(entry_id).unwrap().revision();
        let generation = transcript.generation();

        transcript.append_message_delta(1, "");

        assert_eq!(transcript.entry(entry_id).unwrap().revision(), revision);
        assert_eq!(transcript.generation(), generation);
    }

    #[test]
    fn command_failure_settles_every_unresolved_card() {
        let mut transcript = Transcript::default();
        transcript.append_prompt("tools".into());
        let tool = transcript.observe_tool_call(call("tool", "read", serde_json::json!({})));
        let process = transcript.observe_tool_call(call(
            "poll",
            "bash",
            serde_json::json!({"operation": "poll", "process_id": "process"}),
        ));

        transcript.settle_unresolved_tools("command failed");

        assert_eq!(
            transcript.entry(tool).unwrap().tool_card().unwrap().status,
            ToolStatus::Cancelled
        );
        assert_eq!(
            transcript
                .entry(process)
                .unwrap()
                .process_card()
                .unwrap()
                .display_state,
            ProcessDisplayState::PollInterrupted
        );
    }
}
