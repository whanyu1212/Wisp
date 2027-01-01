//! Terminal-independent, bounded tool and managed-process presentation state.

mod action_label;
pub use action_label::{ActionKind, ActionLabel, Verb};
mod command;
pub use command::CommandSummary;
use command::{command_summary, command_supersedes};

use std::borrow::Cow;
use std::fmt::Write as _;

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::tool_detail::{
    DetailAvailability, DetailResult, ToolDetailSource, build_tool_detail, parse_grep_record,
};

pub const TOOL_OUTPUT_MAX_BYTES: usize = 64 * 1024;
pub const TOOL_OUTPUT_MAX_LINES: usize = 500;
pub const TOOL_PREVIEW_MAX_BYTES: usize = 2_000;
pub const TOOL_PREVIEW_MAX_LINES: usize = 8;
pub const INTERRUPTED_TOOL_RESULT_TEXT: &str =
    "Tool call interrupted before completion; execution outcome is unknown.";
const BUILTIN_ACTION_MAX_CHARS: usize = 200;
const GENERIC_ACTION_MAX_CHARS: usize = 160;
/// An unknown tool's name is its card label, so keep it short enough to scan.
const TOOL_LABEL_MAX_CHARS: usize = 32;
/// Card labels pad to one width, the longest built-in label (`Process`), so the text
/// after every chip starts in the same column.
const CHIP_LABEL_CHARS: usize = 7;
const GENERIC_VALUE_MAX_CHARS: usize = 64;
const GENERIC_MAX_ITEMS: usize = 8;
const GENERIC_ITEMS_KEY: &str = "\0wisp.items";
const GENERIC_OMITTED_KEY: &str = "\0wisp.omitted";
const GENERIC_FIRST_URL_KEY: &str = "\0wisp.first_url";
const GENERIC_NON_STRING_KEYS_KEY: &str = "\0wisp.non_strings";
const PATH_MAX_CHARS: usize = 80;
const REASON_MAX_BYTES: usize = 512;
const TOOL_NAME_MAX_CHARS: usize = 128;
const CALL_ID_RETAINED_MAX_CHARS: usize = 128;
const PROCESS_ID_DISPLAY_MAX_CHARS: usize = 64;
const IDENTITY_MAX_BYTES: usize = 4 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolStatus {
    Requested,
    AwaitingApproval,
    Running,
    Done,
    Error,
    Denied,
    Cancelled,
}

impl ToolStatus {
    pub fn terminal(self) -> bool {
        matches!(
            self,
            Self::Done | Self::Error | Self::Denied | Self::Cancelled
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Requested => "requested",
            Self::AwaitingApproval => "awaiting_approval",
            Self::Running => "running",
            Self::Done => "done",
            Self::Error => "error",
            Self::Denied => "denied",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessOperation {
    Poll,
    Cancel,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessDisplayState {
    PollAwaitingApproval,
    CancelAwaitingApproval,
    Polling,
    Cancelling,
    Running,
    Completed,
    Failed,
    TimedOut,
    Cancelled,
    PollDenied,
    CancelDenied,
    PollInterrupted,
    CancelInterrupted,
    PollFailed,
    CancelFailed,
    Observed,
    /// The backend no longer runs the process and never said how it ended: history
    /// replays no `process.ended`, and processes stop with the backend.
    Gone,
}

impl ProcessDisplayState {
    pub fn terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::TimedOut | Self::Cancelled | Self::Gone
        )
    }

    /// Whether this card has no active process operation and may leave the
    /// bounded process index once all call bindings targeting it are resolved.
    pub fn evictable(self) -> bool {
        self.terminal()
            || matches!(
                self,
                Self::Observed
                    | Self::PollDenied
                    | Self::CancelDenied
                    | Self::PollInterrupted
                    | Self::CancelInterrupted
                    | Self::PollFailed
                    | Self::CancelFailed
            )
    }

    pub fn status(self) -> ToolStatus {
        match self {
            Self::PollAwaitingApproval | Self::CancelAwaitingApproval => {
                ToolStatus::AwaitingApproval
            }
            Self::Polling | Self::Cancelling | Self::Running | Self::Observed => {
                ToolStatus::Running
            }
            Self::Completed => ToolStatus::Done,
            Self::PollDenied | Self::CancelDenied => ToolStatus::Denied,
            Self::Cancelled | Self::Gone | Self::PollInterrupted | Self::CancelInterrupted => {
                ToolStatus::Cancelled
            }
            Self::Failed | Self::TimedOut | Self::PollFailed | Self::CancelFailed => {
                ToolStatus::Error
            }
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BoundedText {
    pub text: String,
    pub source_bytes: u64,
    pub source_lines: u64,
    pub dropped_bytes: u64,
    pub dropped_lines: u64,
    /// Absolute source byte represented by `text[0]`; nonzero for retained tails.
    pub base_offset: u64,
}

impl BoundedText {
    pub fn head(source: &str, max_bytes: usize, max_lines: usize) -> Self {
        bounded_text(source, max_bytes, max_lines, Retention::Head)
    }

    pub fn tail(source: &str, max_bytes: usize, max_lines: usize) -> Self {
        bounded_text(source, max_bytes, max_lines, Retention::Tail)
    }

    pub fn preview_head(&self) -> Self {
        Self::head(&self.text, TOOL_PREVIEW_MAX_BYTES, TOOL_PREVIEW_MAX_LINES)
    }

    pub fn preview_tail(&self) -> Self {
        let mut preview = Self::tail(&self.text, TOOL_PREVIEW_MAX_BYTES, TOOL_PREVIEW_MAX_LINES);
        preview.base_offset = preview.base_offset.saturating_add(self.base_offset);
        preview.source_bytes = self.source_bytes;
        preview.source_lines = self.source_lines;
        preview.dropped_bytes = preview.base_offset;
        preview.dropped_lines = self
            .source_lines
            .saturating_sub(logical_line_count(&preview.text));
        preview
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolCallInput {
    pub call_id: String,
    pub name: String,
    pub arguments: Value,
    pub detail_source: ToolDetailSource,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolResultInput {
    pub call_id: String,
    pub name: String,
    pub output: String,
    pub output_tail: Option<String>,
    pub output_source_bytes: u64,
    pub output_source_lines: u64,
    pub output_projection_cut_mid_line: bool,
    pub is_error: bool,
    pub failure_code: Option<String>,
    pub retryable: bool,
    pub recovery_hint: Option<String>,
    pub exit_code: Option<i64>,
    pub output_has_exit_status: bool,
    pub before_text: Option<String>,
    pub created: bool,
    pub summary: Option<String>,
    pub truncated: bool,
    pub process_id: Option<String>,
    pub process_state: Option<String>,
    pub process_error: Option<String>,
    pub stdout: Option<String>,
    pub stdout_source_bytes: u64,
    pub stderr: Option<String>,
    pub stderr_source_bytes: u64,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub stdout_dropped_bytes: u64,
    pub stderr_dropped_bytes: u64,
    /// How long the tool ran, as the backend measured it; `None` for results that
    /// never ran or were recorded before durations were kept.
    pub duration_ms: Option<u64>,
    /// When the tool started running, in Unix milliseconds. Live results carry the
    /// backend's own start; history derives it from when the result was saved.
    pub started_at_ms: Option<i64>,
    /// When a background process started and, once finished, ended, in Unix
    /// milliseconds.
    pub process_started_at_ms: Option<i64>,
    pub process_ended_at_ms: Option<i64>,
    /// Where each of an edit call's edits landed, in call order; empty for other
    /// tools and for results that did not say.
    pub edit_locations: Vec<crate::tool_detail::EditLocation>,
    /// Each image the result returned, as a `[image 640×480 png]` line, in order.
    pub images: Vec<String>,
    /// Thumbnail payloads for `images`, when stored references are available.
    pub image_parts: Vec<crate::composer_images::TranscriptImage>,
    /// The calls a codemode script made, as its result records them.
    pub nested: crate::script_card::ScriptResult,
}

impl ToolResultInput {
    /// Only the fixed backend vocabulary can decorate a shell exit. Never parse output.
    pub(crate) fn shell_note(&self) -> Option<&'static str> {
        if self.name != "bash"
            || self.is_error
            || self.failure_code.is_some()
            || matches!(
                self.process_state.as_deref(),
                Some("timed_out" | "cancelled" | "running")
            )
        {
            return None;
        }
        match (self.summary.as_deref()?, self.exit_code?) {
            ("Check pipeline", 0) => Some("check pipeline"),
            (_, 0) => None,
            ("No matches", 1) => Some("no matches"),
            ("Environment", _) => Some("environment"),
            ("Transport", _) => Some("transport"),
            ("Rate limit", _) => Some("rate limit"),
            ("Verification", _) => Some("verification"),
            ("RPC busy", _) => Some("rpc busy"),
            ("Native callable", _) => Some("native callable"),
            ("Broken pipe?", _) => Some("broken pipe?"),
            ("Missing path?", _) => Some("missing path?"),
            ("Possible timeout", _) => Some("possible timeout"),
            ("Shell syntax", _) => Some("shell syntax"),
            _ => None,
        }
    }

    fn managed_outcome(&self) -> Option<crate::transcript::CheckOutcome> {
        use crate::transcript::CheckOutcome;
        let state = self.process_state.as_deref()?;
        let identified = self
            .process_id
            .as_deref()
            .is_some_and(|id| !identity_for_display(id).is_empty());
        Some(match state {
            "running" if identified && !self.is_error => CheckOutcome::Running,
            "completed"
                if identified
                    && self.exit_code == Some(0)
                    && !self.is_error
                    && self.process_error.is_none() =>
            {
                CheckOutcome::Passed
            }
            "failed" => CheckOutcome::Failed,
            _ => CheckOutcome::Inconclusive,
        })
    }
}

/// A running call's output so far, from one `tool.execution.progress` event.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolProgressInput {
    pub sequence: u64,
    pub stdout_tail: String,
    pub stderr_tail: String,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
}

impl ToolProgressInput {
    /// Both tails as a shell result shows them: stdout first, each without its
    /// trailing newlines.
    fn combined_output(&self) -> String {
        [self.stdout_tail.as_str(), self.stderr_tail.as_str()]
            .into_iter()
            .map(|tail| tail.trim_end_matches('\n'))
            .filter(|tail| !tail.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Bytes each stream printed before its tail began.
    fn omitted_bytes(&self) -> u64 {
        let before = |total: u64, tail: &str| {
            total.saturating_sub(u64::try_from(tail.len()).unwrap_or(u64::MAX))
        };
        before(self.stdout_bytes, &self.stdout_tail)
            .saturating_add(before(self.stderr_bytes, &self.stderr_tail))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessCallIdentity {
    pub process_id: String,
    pub operation: ProcessOperation,
}

/// Characters of a running call's latest output line shown beside its action.
const LIVE_LINE_MAX_CHARS: usize = 120;

/// The last non-blank line of `tail`, without terminal control characters.
fn latest_line(tail: &str) -> Option<String> {
    let line = tail
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    Some(
        line.chars()
            .filter(|character| {
                !character.is_control() && !crate::text_sanitize::is_bidi_control(*character)
            })
            .take(LIVE_LINE_MAX_CHARS)
            .collect(),
    )
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolCardSnapshot {
    pub call_id: String,
    pub name: String,
    pub action_arguments: String,
    pub command_summary: Option<CommandSummary>,
    /// Where the exact foreground command starts, after any explicit working directory.
    command_offset: Option<usize>,
    /// Tool order includes operations that reuse a background process card.
    pub(crate) call_sequence: u64,
    /// First sequence still available when this result arrived. Overlapping calls
    /// cannot establish a rerun, even if the transcript lists them in order.
    pub(crate) finished_before: Option<u64>,
    /// Managed shells may finish during the initial wait, without an output envelope.
    managed_outcome: Option<crate::transcript::CheckOutcome>,
    /// A `start` operation is distinct from running a command whose first word is `start`.
    background_start: bool,
    /// Creation is known even when the write was empty or its diff was too large.
    created: bool,
    /// The concise display subject; full bounded arguments remain in `action_arguments`.
    pub action_label: Option<ActionLabel>,
    pub process_id: Option<String>,
    pub status: ToolStatus,
    /// A backend policy grant, independent of whether execution succeeded.
    pub auto_approved: bool,
    pub approval_note: Option<String>,
    pub arguments_available: bool,
    pub detail: String,
    pub retained_output: BoundedText,
    pub backend_truncated: bool,
    pub failure_code: Option<String>,
    /// A bounded explanation from typed result facts, independent of retained output.
    failure_reason: Option<String>,
    /// A reported nonzero shell exit establishes that the command actually ran.
    command_exited_nonzero: bool,
    shell_note: Option<&'static str>,
    pub retryable: bool,
    pub detail_source: ToolDetailSource,
    pub structured_detail: DetailAvailability,
    /// Kept as 32 bits, which spans 49 days, so the card stays compact.
    pub duration_ms: Option<u32>,
    /// When the call started running, in Unix milliseconds, so a group of calls
    /// that ran side by side can show the time they spanned together.
    pub started_at_ms: Option<i64>,
    /// The folder this call's run used, which its paths are shown relative to.
    pub display_base: Option<std::sync::Arc<str>>,
    /// A shell's exit status, when its output opens with Wisp's completion envelope.
    pub exit_code: Option<i32>,
    /// The newest live-progress snapshot shown while the call runs, so an older
    /// one arriving late is ignored.
    pub progress_sequence: u64,
    /// Byte totals of the last snapshot, to tell which stream moved since.
    pub progress_bytes: (u64, u64),
    /// The latest line of the stream that last moved, shown while collapsed.
    pub live_line: Option<String>,
    /// The file the call names, kept after the result clears `detail_source`.
    pub file_reference: Option<FileReference>,
    /// Each image the result returned, as a `[image 640×480 png]` line. The
    /// backend sends at most six.
    pub images: Vec<String>,
    /// Thumbnail payloads for `images`, when stored references are available.
    pub image_parts: Vec<crate::composer_images::TranscriptImage>,
    /// A codemode call's script and the calls it made; None for every other tool.
    pub script: Option<Box<crate::script_card::ScriptCard>>,
    /// Skill name extracted from a `skill` tool call's arguments, when present.
    pub loaded_skill: Option<String>,
    /// True for a user-initiated `!` shell command, kept local unless attached.
    pub user_shell: bool,
    /// True when this local `!` shell card's output is currently attached to the next prompt.
    pub attached_to_prompt: bool,
}

/// The longest path a file reference keeps, the usual `PATH_MAX`.
const FILE_REFERENCE_MAX_BYTES: usize = 4096;

/// A file a tool call names, as the call gave its path, and the line to open it at.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileReference {
    pub path: String,
    pub line: u64,
}

impl FileReference {
    /// A read's start line, or the top of an edited or written file, from the call's
    /// own arguments. The detail source holds a path bounded and folded onto one line
    /// for display, and none at all when the content is over its budget, so it cannot
    /// say which file to open. A search names its files only in its result.
    fn of_call(name: &str, arguments: &Value) -> Option<Self> {
        if !matches!(name, "read" | "edit" | "write") {
            return None;
        }
        let path = arguments
            .get("path")
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty() && path.len() <= FILE_REFERENCE_MAX_BYTES)?;
        let line = match name {
            "read" => arguments
                .get("offset")
                .and_then(Value::as_u64)
                .filter(|offset| *offset > 0)
                .unwrap_or(1),
            _ => 1,
        };
        Some(Self {
            path: path.to_owned(),
            line,
        })
    }

    /// A search result's first match.
    fn of_search(output: &str) -> Option<Self> {
        output
            .lines()
            .find_map(parse_grep_record)
            .map(|(path, line, _)| Self {
                path: path.to_owned(),
                line,
            })
    }
}

impl ToolCardSnapshot {
    pub fn requested(input: &ToolCallInput, status: ToolStatus) -> Self {
        let action_arguments = format_tool_arguments(&input.name, &input.arguments);
        Self {
            call_id: call_identity_for_display(&input.call_id),
            name: bounded_tool_name(&input.name),
            command_offset: command_offset(input, &action_arguments),
            call_sequence: 0,
            finished_before: None,
            managed_outcome: None,
            action_arguments,
            command_summary: command_summary(input),
            background_start: is_background_start(input),
            created: false,
            action_label: ActionLabel::from_call(input),
            process_id: None,
            status,
            auto_approved: false,
            approval_note: None,
            arguments_available: true,
            detail: String::new(),
            retained_output: BoundedText::default(),
            backend_truncated: false,
            failure_code: None,
            failure_reason: None,
            command_exited_nonzero: false,
            shell_note: None,
            retryable: false,
            detail_source: input.detail_source.clone(),
            structured_detail: DetailAvailability::None,
            duration_ms: None,
            started_at_ms: None,
            display_base: None,
            exit_code: None,
            progress_sequence: 0,
            progress_bytes: (0, 0),
            live_line: None,
            file_reference: FileReference::of_call(&input.name, &input.arguments),
            images: Vec::new(),
            image_parts: Vec::new(),
            script: script_of_call(input),
            loaded_skill: skill_name_of_call(&input.name, &input.arguments),
            user_shell: false,
            attached_to_prompt: false,
        }
    }

    pub fn masked_exit(&self) -> bool {
        self.shell_note == Some("check pipeline")
    }

    pub fn empty_search(&self) -> bool {
        self.shell_note == Some("no matches")
    }

    /// Whether this card is a routine non-zero exit from a verification check
    /// (type checker, linter, test runner, or verification batch) rather than a
    /// runner usage/internal error, tool crash, missing binary, signal kill, or shell error.
    pub fn is_check_finding(&self) -> bool {
        if self.status != ToolStatus::Error
            || self.failure_code.is_some()
            || !self.command_exited_nonzero
            || !matches!(self.shell_note, None | Some("verification"))
            || !matches!(self.action_kind(), ActionKind::Test | ActionKind::Check)
        {
            return false;
        }
        let Some(code) = self.exit_code else {
            return false;
        };
        match self.command_summary {
            Some(summary) => summary.is_finding_exit(code),
            None => code == 1,
        }
    }

    /// Whether this foreground verification check covers at least the same runner,
    /// working directory (including per-command `cwd`), and target scope as `previous`,
    /// after `previous` finished.
    pub fn supersedes_check(&self, previous: &Self) -> bool {
        if self.display_base != previous.display_base {
            return false;
        }
        if let Some(finished) = previous.finished_before
            && finished > self.call_sequence
        {
            return false;
        }
        let (Some(curr_offset), Some(prev_offset)) = (self.command_offset, previous.command_offset)
        else {
            return false;
        };
        if self.action_arguments.get(..curr_offset) != previous.action_arguments.get(..prev_offset)
        {
            return false;
        }
        let (Some(curr_cmd), Some(prev_cmd)) =
            (self.foreground_command(), previous.foreground_command())
        else {
            return false;
        };
        match (self.command_summary, previous.command_summary) {
            (Some(current), Some(earlier)) => {
                matches!(current.kind, ActionKind::Test | ActionKind::Check)
                    && matches!(earlier.kind, ActionKind::Test | ActionKind::Check)
                    && current.shares_check_family(earlier)
                    && (curr_cmd == prev_cmd || command_supersedes(curr_cmd, prev_cmd))
            }
            _ => false,
        }
    }

    /// Only a recognized command with a confirmed zero exit can pass.
    pub fn check_outcome(&self) -> Option<crate::transcript::CheckOutcome> {
        use crate::transcript::CheckOutcome;
        if self.user_shell
            || self.command_summary.is_none()
            || !matches!(
                self.activity_kind(),
                ActionKind::Test | ActionKind::Check | ActionKind::Build
            )
        {
            return None;
        }
        if self.shell_note.is_some() && self.shell_note != Some("verification") {
            return Some(CheckOutcome::Inconclusive);
        }
        Some(match self.status {
            ToolStatus::Requested | ToolStatus::Running => CheckOutcome::Running,
            ToolStatus::Denied | ToolStatus::Cancelled => CheckOutcome::Cancelled,
            ToolStatus::Error if self.command_exited_nonzero => CheckOutcome::Failed,
            ToolStatus::Done | ToolStatus::Error if self.managed_outcome.is_some() => {
                return self.managed_outcome;
            }
            ToolStatus::Done
                if !self.background_start
                    && self.process_id.is_none()
                    && self.exit_code == Some(0) =>
            {
                CheckOutcome::Passed
            }
            _ => CheckOutcome::Inconclusive,
        })
    }

    /// The exact command for a foreground agent call.
    /// Clipped or whitespace-normalized labels cannot establish a retry.
    pub fn foreground_command(&self) -> Option<&str> {
        if self.user_shell || self.process_id.is_some() || !self.arguments_available {
            return None;
        }
        self.action_arguments.get(self.command_offset?..)
    }

    /// Whether this tool call immediately followed `previous` in live/history sequence order.
    pub fn immediately_follows(&self, previous: &Self) -> bool {
        self.call_sequence.checked_sub(1) == Some(previous.call_sequence)
    }

    /// Whether consecutive tool calls ran the same command in the same directory.
    pub fn repeats_command(&self, previous: &Self) -> bool {
        self.immediately_follows(previous)
            && self.display_base == previous.display_base
            && self.command_offset == previous.command_offset
            && self.action_arguments == previous.action_arguments
            && self.foreground_command().is_some()
            && previous.foreground_command().is_some()
    }

    /// Construct a running local `!` shell card (kept outside model history unless attached).
    pub fn user_shell(command_id: &str, command: &str) -> Self {
        let input = ToolCallInput {
            call_id: command_id.to_owned(),
            name: "bash".into(),
            arguments: serde_json::json!({ "command": command }),
            detail_source: ToolDetailSource::None,
        };
        let mut card = Self::requested(&input, ToolStatus::Running);
        card.user_shell = true;
        card
    }

    /// The file `file_reference` names, resolved as the card shows paths: against the
    /// folder its run used, or Wisp's own for a card from before runs recorded one.
    pub fn referenced_path(&self) -> Option<std::path::PathBuf> {
        let reference = self.file_reference.as_ref()?;
        let base = self
            .display_base
            .as_deref()
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::current_dir().ok())?;
        Some(base.join(&reference.path))
    }

    pub fn result_without_request(input: &ToolResultInput) -> Self {
        let call = ToolCallInput {
            call_id: input.call_id.clone(),
            name: input.name.clone(),
            arguments: Value::Object(Map::new()),
            detail_source: ToolDetailSource::None,
        };
        let mut card = Self::requested(&call, ToolStatus::Requested);
        card.arguments_available = false;
        card.action_label = None;
        card.apply_result(input);
        card
    }

    pub fn enrich_call(&mut self, input: &ToolCallInput) -> bool {
        if self.status.terminal() {
            return false;
        }
        let name = bounded_tool_name(&input.name);
        let action_arguments = format_tool_arguments(&input.name, &input.arguments);
        // A script's line shows only its title, so its code is compared on its own.
        let script_differs = self.arguments_available
            && match (&self.script, script_of_call(input)) {
                (Some(known), Some(incoming)) => known.code != incoming.code,
                _ => false,
            };
        if self.arguments_available
            && (self.name != name
                || self.action_arguments != action_arguments
                || self.background_start != is_background_start(input)
                || script_differs)
        {
            self.status = ToolStatus::Error;
            self.detail = "conflicting tool lifecycle metadata".into();
            self.failure_reason = Some("Conflicting lifecycle metadata".into());
            self.detail_source = ToolDetailSource::None;
            self.structured_detail = DetailAvailability::None;
            return true;
        }
        if self.arguments_available && self.detail_source != input.detail_source {
            self.detail_source = ToolDetailSource::Unavailable(
                crate::tool_detail::DetailUnavailableReason::ConflictingLifecycle,
            );
        } else {
            self.detail_source = input.detail_source.clone();
            self.file_reference = FileReference::of_call(&input.name, &input.arguments);
        }
        self.name = name;
        self.command_offset = command_offset(input, &action_arguments);
        self.action_arguments = action_arguments;
        self.command_summary = command_summary(input);
        self.background_start = is_background_start(input);
        self.action_label = ActionLabel::from_call(input);
        self.loaded_skill = skill_name_of_call(&input.name, &input.arguments);
        self.arguments_available = true;
        // A script's calls may already be on the card, from before its arguments.
        if let Some(arguments) = script_of_call(input) {
            let calls = self.script.take();
            let mut script = arguments;
            if let Some(calls) = calls {
                script.calls = calls.calls;
                script.omitted = calls.omitted;
            }
            self.script = Some(script);
        }
        true
    }

    /// Show a proxied call as the tool the backend resolved it to, with that tool's
    /// own arguments. The model's call named the proxy (`mcp_call`); this is not a
    /// conflict, so it applies only to a card still showing that proxy, before any
    /// approval or result.
    pub fn adopt_target(&mut self, resolved: &ToolCallInput) -> bool {
        if self.status != ToolStatus::Requested || self.name != "mcp_call" {
            return false;
        }
        self.name = bounded_tool_name(&resolved.name);
        self.action_arguments = format_tool_arguments(&resolved.name, &resolved.arguments);
        self.command_summary = command_summary(resolved);
        self.background_start = is_background_start(resolved);
        self.action_label = ActionLabel::from_call(resolved);
        self.detail_source = resolved.detail_source.clone();
        self.loaded_skill = skill_name_of_call(&resolved.name, &resolved.arguments);
        self.arguments_available = true;
        true
    }

    pub fn approval_requested(&mut self) -> bool {
        if self.status != ToolStatus::Requested {
            return false;
        }
        self.status = ToolStatus::AwaitingApproval;
        true
    }

    pub fn approval_resolved(&mut self, approved: bool, reason: Option<&str>) -> bool {
        if self.status.terminal() || self.status == ToolStatus::Running {
            return false;
        }
        if approved {
            if self.status == ToolStatus::Running {
                return false;
            }
            self.status = ToolStatus::Running;
        } else {
            self.status = ToolStatus::Denied;
            self.detail = bounded_reason(reason.unwrap_or("denied"));
            self.detail_source = ToolDetailSource::None;
            self.structured_detail = DetailAvailability::None;
        }
        true
    }

    pub fn apply_result(&mut self, input: &ToolResultInput) -> bool {
        if self.status == ToolStatus::Denied || self.status.terminal() {
            return false;
        }
        self.status = tool_result_status(input);
        self.managed_outcome = input.managed_outcome();
        // A deadline can carry a termination status without a check verdict.
        self.command_exited_nonzero = self.name == "bash"
            && input.process_state.as_deref() != Some("timed_out")
            && input.failure_code.as_deref() != Some("timeout")
            && input.exit_code.is_some_and(|code| code != 0);
        self.failure_reason = crate::tool_presentation::inline_failure_reason(
            &self.name,
            input.exit_code,
            input.failure_code.as_deref(),
            input.process_state.as_deref(),
        );
        if self.name == input.name {
            self.shell_note = input.shell_note();
            if let (Some(note), Some(exit)) = (self.shell_note, input.exit_code) {
                self.failure_reason = Some(format!("{note} · exit {exit}"));
            }
        }
        self.duration_ms = input
            .duration_ms
            .map(|milliseconds| u32::try_from(milliseconds).unwrap_or(u32::MAX));
        self.started_at_ms = input.started_at_ms;
        self.exit_code = input
            .exit_code
            .filter(|_| input.output_has_exit_status)
            .and_then(|code| i32::try_from(code).ok());
        self.process_id = input
            .process_id
            .as_ref()
            .filter(|id| id.len() <= PROCESS_ID_DISPLAY_MAX_CHARS)
            .cloned();
        let retain_tail = self.status == ToolStatus::Error
            || (self.status == ToolStatus::Done && self.name == "bash");
        let selected_output = if retain_tail && self.status == ToolStatus::Done {
            input.output_tail.as_deref().unwrap_or(&input.output)
        } else {
            &input.output
        };
        let normalized_output = normalize_newlines(selected_output);
        let retention = if retain_tail {
            Retention::Tail
        } else {
            Retention::Head
        };
        self.retained_output = bounded_text(
            &normalized_output,
            TOOL_OUTPUT_MAX_BYTES,
            TOOL_OUTPUT_MAX_LINES,
            retention,
        );
        let normalized_lines = self.retained_output.source_lines;
        let retained_lines = normalized_lines.saturating_sub(self.retained_output.dropped_lines);
        let raw_output_bytes = u64::try_from(selected_output.len()).unwrap_or(u64::MAX);
        let normalized_output_bytes = u64::try_from(normalized_output.len()).unwrap_or(u64::MAX);
        self.retained_output.source_bytes = normalized_output_bytes
            .saturating_add(input.output_source_bytes.saturating_sub(raw_output_bytes));
        self.retained_output.dropped_bytes = self
            .retained_output
            .source_bytes
            .saturating_sub(u64::try_from(self.retained_output.text.len()).unwrap_or(u64::MAX));
        // A projected tail already lost its earlier lines; count them from the source
        // so "(N earlier lines)" names every line above what is shown.
        self.retained_output.source_lines = self
            .retained_output
            .source_lines
            .max(input.output_source_lines);
        self.retained_output.dropped_lines = self
            .retained_output
            .source_lines
            .saturating_sub(retained_lines);
        if retain_tail {
            self.retained_output.base_offset = self.retained_output.dropped_bytes;
        }
        let (start, end) = text_bounds(
            &self.retained_output.text,
            retained_lines,
            TOOL_PREVIEW_MAX_BYTES,
            TOOL_PREVIEW_MAX_LINES,
            retention,
        );
        self.detail =
            preferred_result_detail(input, &self.retained_output.text[start..end], self.status);
        self.backend_truncated = input.truncated;
        self.images.clone_from(&input.images);
        self.image_parts.clone_from(&input.image_parts);
        if let Some(script) = &mut self.script {
            script.settle(&input.nested);
        }
        self.failure_code = input.failure_code.as_deref().map(bounded_reason);
        self.retryable = input.retryable;
        let result_name_matches = self.name == bounded_tool_name(&input.name);
        self.created = self.status == ToolStatus::Done
            && result_name_matches
            && self.name == "write"
            && input.created;
        if self.status == ToolStatus::Done
            && result_name_matches
            && matches!(&self.detail_source, ToolDetailSource::Grep(_))
        {
            self.file_reference = FileReference::of_search(&normalized_output);
        }
        self.structured_detail = if self.status == ToolStatus::Done && result_name_matches {
            build_tool_detail(
                &self.detail_source,
                DetailResult {
                    output: &normalized_output,
                    before_text: input.before_text.as_deref(),
                    edit_locations: &input.edit_locations,
                    created: input.created,
                    summary: input.summary.as_deref(),
                    truncated: input.truncated,
                    projection_omitted_bytes: input
                        .output_source_bytes
                        .saturating_sub(u64::try_from(normalized_output.len()).unwrap_or(u64::MAX)),
                    projection_omitted_rows: input
                        .output_source_lines
                        .saturating_sub(normalized_lines),
                    projection_cut_mid_line: input.output_projection_cut_mid_line,
                },
            )
        } else if self.status == ToolStatus::Done
            && !matches!(&self.detail_source, ToolDetailSource::None)
        {
            DetailAvailability::Unavailable(
                crate::tool_detail::DetailUnavailableReason::ConflictingLifecycle,
            )
        } else {
            DetailAvailability::None
        };
        if matches!(&self.structured_detail, DetailAvailability::LiveRetained(_)) {
            self.retained_output = BoundedText::default();
        }
        if let DetailAvailability::Unavailable(reason) = &self.structured_detail {
            if !self.detail.is_empty() {
                self.detail.push_str(" · ");
            }
            self.detail.push_str(reason.label());
        }
        self.detail_source = ToolDetailSource::None;
        true
    }

    /// Shows the end of a running call's output so far.
    ///
    /// Returns whether the card changed. A snapshot is ignored once the call has a
    /// result, while it waits for approval, or when it is older than the one shown;
    /// the result's own output replaces the last snapshot.
    pub fn apply_progress(&mut self, progress: &ToolProgressInput) -> bool {
        if self.status.terminal()
            || self.status == ToolStatus::AwaitingApproval
            || progress.sequence <= self.progress_sequence
        {
            return false;
        }
        let (previous_stdout, previous_stderr) = self.progress_bytes;
        // Show the stream that grew since the last snapshot; stdout when both did.
        let moving_tail = if progress.stdout_bytes > previous_stdout
            || progress.stderr_bytes <= previous_stderr
        {
            &progress.stdout_tail
        } else {
            &progress.stderr_tail
        };
        if let Some(line) = latest_line(moving_tail) {
            self.live_line = Some(line);
        }
        self.progress_sequence = progress.sequence;
        self.progress_bytes = (progress.stdout_bytes, progress.stderr_bytes);
        let mut live = BoundedText::tail(
            &normalize_newlines(&progress.combined_output()),
            TOOL_OUTPUT_MAX_BYTES,
            TOOL_OUTPUT_MAX_LINES,
        );
        // The tails are already the end of each stream; count what came before them,
        // and what the card's own bound cut, so an expanded card says earlier output
        // scrolled away.
        let before_tails = progress.omitted_bytes();
        live.dropped_bytes = live.dropped_bytes.saturating_add(before_tails);
        live.source_bytes = live.source_bytes.saturating_add(before_tails);
        live.base_offset = live.dropped_bytes;
        self.retained_output = live;
        self.detail.clear();
        true
    }

    /// The latest output line shown beside a running card's action while it is
    /// collapsed; `None` before any progress and once the call has a result.
    pub fn live_line(&self) -> Option<&str> {
        if self.status.terminal() {
            return None;
        }
        self.live_line.as_deref()
    }

    pub fn cancel(&mut self, reason: &str) -> bool {
        if self.status.terminal() {
            return false;
        }
        if let Some(script) = &mut self.script {
            script.close_running();
        }
        self.status = ToolStatus::Cancelled;
        self.detail = bounded_reason(reason);
        self.detail_source = ToolDetailSource::None;
        self.structured_detail = DetailAvailability::None;
        true
    }

    #[allow(clippy::too_many_arguments)]
    pub fn apply_user_shell_result(
        &mut self,
        exit_code: Option<i64>,
        output: &str,
        truncated: bool,
        timed_out: bool,
        cancelled: bool,
        duration_ms: u64,
        error: Option<&str>,
    ) -> bool {
        if !self.user_shell || self.status.terminal() {
            return false;
        }
        self.live_line = None;
        self.duration_ms = Some(u32::try_from(duration_ms).unwrap_or(u32::MAX));
        self.exit_code = exit_code.and_then(|code| i32::try_from(code).ok());
        self.backend_truncated = truncated;

        let normalized = normalize_newlines(output);
        let mut retained =
            BoundedText::tail(&normalized, TOOL_OUTPUT_MAX_BYTES, TOOL_OUTPUT_MAX_LINES);
        if retained.dropped_bytes > 0 {
            retained.base_offset = retained.dropped_bytes;
        }
        self.retained_output = retained;

        if cancelled {
            self.status = ToolStatus::Cancelled;
            self.failure_reason = None;
            if self.retained_output.text.is_empty() {
                self.detail = bounded_reason(error.unwrap_or("cancelled"));
            } else {
                self.detail.clear();
            }
        } else if timed_out {
            self.status = ToolStatus::Error;
            self.failure_reason = Some("timed out".into());
            if self.retained_output.text.is_empty() {
                self.detail = bounded_reason(error.unwrap_or("timed out"));
            } else {
                self.detail.clear();
            }
        } else if error.is_some() && exit_code.is_none() {
            self.status = ToolStatus::Error;
            self.failure_reason = None;
            self.detail = bounded_reason(error.unwrap_or("shell command failed"));
        } else if let Some(code) = exit_code.filter(|code| *code != 0) {
            self.status = ToolStatus::Error;
            self.command_exited_nonzero = true;
            self.failure_reason = Some(format!("exit {code}"));
            self.detail.clear();
        } else {
            self.status = ToolStatus::Done;
            self.failure_reason = None;
            self.detail.clear();
        }
        true
    }

    pub(crate) fn reconcile_historical_result(
        &mut self,
        result: &ToolResultInput,
        result_card: &Self,
        detail_source: ToolDetailSource,
    ) -> bool {
        if !matches!(self.status, ToolStatus::Requested | ToolStatus::Cancelled) {
            return false;
        }
        self.status = ToolStatus::Requested;
        self.auto_approved |= result_card.auto_approved;
        if result_card.approval_note.is_some() {
            self.approval_note.clone_from(&result_card.approval_note);
        }
        self.detail_source = detail_source;
        self.structured_detail = DetailAvailability::None;
        if result_card.status == ToolStatus::Denied {
            self.status = ToolStatus::Denied;
            self.detail = result_card.detail.clone();
            self.retained_output = result_card.retained_output.clone();
            self.backend_truncated = result_card.backend_truncated;
            self.failure_code = result_card.failure_code.clone();
            self.retryable = result_card.retryable;
            self.detail_source = ToolDetailSource::None;
            return true;
        }
        self.apply_result(result)
    }

    /// The short tool name that labels the card, such as `Bash` or `Search`. The
    /// status marker carries the state. An MCP tool is labelled `MCP`, with the server
    /// and tool it calls after the label; another unknown tool by its own name.
    pub fn action_label(&self) -> String {
        if self.user_shell {
            return "Shell".into();
        }
        match self.name.as_str() {
            "bash" => "Bash".into(),
            "read" => "Read".into(),
            "read_saved_session" => "Read saved session".into(),
            "grep" | "find" => "Search".into(),
            "ls" => "List".into(),
            "edit" => "Edit".into(),
            "write" => "Write".into(),
            crate::script_card::CODEMODE => "Script".into(),
            crate::script_card::SPAWN_AGENT => "Subagent".into(),
            _ if self.mcp_target().is_some() => "MCP".into(),
            name => clip_chars(&one_line(name), TOOL_LABEL_MAX_CHARS),
        }
    }

    pub fn has_friendly_action_label(&self) -> bool {
        self.arguments_available
            && self
                .action_label
                .as_ref()
                .is_some_and(|label| label.verb != Verb::Call)
    }

    pub fn friendly_verb(&self) -> Option<Verb> {
        self.has_friendly_action_label()
            .then(|| self.action_label.as_ref().map(|label| label.verb))
            .flatten()
    }

    pub fn mcp_group_label(&self) -> Option<&'static str> {
        self.has_friendly_action_label()
            .then(|| self.action_label.as_ref()?.group_target)
            .flatten()
    }

    /// A semantic verb for both the row and its activity summary. A missing before
    /// snapshot or an unchanged write cannot substantiate an edit.
    pub fn verb(&self) -> Option<Verb> {
        if let Some(label) = &self.action_label
            && (self.arguments_available || self.mcp_target().is_none())
        {
            return Some(label.verb);
        }
        Some(match self.name.as_str() {
            "bash" if self.background_start => Verb::Start,
            "bash" => Verb::Run,
            "read" | "read_output" => Verb::Read,
            "read_saved_session" => Verb::ReadSession,
            "grep" | "find" => Verb::Search,
            "ls" => Verb::List,
            "edit" => Verb::Edit,
            "write" if self.created => Verb::Create,
            "write"
                if matches!(&self.structured_detail, DetailAvailability::LiveRetained(diff)
                if diff.kind == crate::tool_detail::DetailPresentationKind::DiffModify) =>
            {
                Verb::Edit
            }
            "write" => Verb::Write,
            _ if self.mcp_target().is_some() => Verb::Call,
            _ => return None,
        })
    }

    /// Classify the action without parsing display text or implying success.
    pub fn action_kind(&self) -> ActionKind {
        if let Some(script) = &self.script {
            return match script.host {
                crate::script_card::NestedHost::Verification => ActionKind::Check,
                crate::script_card::NestedHost::Script => ActionKind::Script,
                crate::script_card::NestedHost::Subagent => ActionKind::Delegation,
            };
        }
        let Some(verb) = self.verb() else {
            return ActionKind::Other;
        };
        match verb {
            Verb::Read | Verb::ReadSession | Verb::Request => ActionKind::Read,
            Verb::Search => ActionKind::Search,
            Verb::List => ActionKind::List,
            Verb::Create => ActionKind::Create,
            Verb::Edit => ActionKind::Edit,
            Verb::Write => ActionKind::Write,
            Verb::Start => ActionKind::Start,
            Verb::Run => self
                .command_summary
                .map_or(ActionKind::Command, |summary| summary.kind),
            Verb::Open | Verb::Click | Verb::Type | Verb::Capture => ActionKind::Browser,
            Verb::Load => ActionKind::Skill,
            Verb::Propose => ActionKind::Proposal,
            Verb::Call => ActionKind::Mcp,
        }
    }

    /// Group background launches by the command they run, even though the verb is `Started`.
    pub fn activity_kind(&self) -> ActionKind {
        self.command_summary
            .map_or_else(|| self.action_kind(), |summary| summary.kind)
    }

    /// The verb that opens the card's action line, in the form its status calls for: in
    /// flight (`Running`), finished (`Ran`), or never run (`Run`, as in
    /// `Run cargo test · denied`). Another tool is named by its own name.
    pub fn action_verb(&self) -> String {
        if self.user_shell {
            return "!".into();
        }
        if let Some(script) = &self.script {
            return script.action_verb(self.status);
        }
        let Some(verb) = self.verb() else {
            let name = clip_chars(&one_line(&self.name), TOOL_LABEL_MAX_CHARS);
            return if self.status == ToolStatus::Error {
                format!("{name} failed:")
            } else {
                name
            };
        };
        let (in_flight, finished, never_ran) = verb.forms();
        match self.status {
            ToolStatus::Requested | ToolStatus::Running => in_flight,
            ToolStatus::Error if verb == Verb::Propose => "Proposal failed:",
            ToolStatus::Error if !self.command_exited_nonzero => {
                return format!("{never_ran} failed:");
            }
            ToolStatus::Done | ToolStatus::Error => finished,
            ToolStatus::AwaitingApproval | ToolStatus::Denied | ToolStatus::Cancelled => never_ran,
        }
        .to_owned()
    }

    /// The server and remote tool an MCP card calls, such as
    /// `github/create_pull_request`. Wisp names MCP tools `mcp__{server}__{tool}`, and
    /// server names hold no `_`, so the first `__` after the prefix ends the server.
    pub fn mcp_target(&self) -> Option<String> {
        mcp_target_of(&self.name)
    }

    /// How long a finished call ran, for its action line. Calls that were denied,
    /// cancelled, or never ran show none.
    pub fn duration_label(&self) -> Option<String> {
        matches!(self.status, ToolStatus::Done | ToolStatus::Error)
            .then_some(self.duration_ms?)
            .map(|milliseconds| format_duration(u64::from(milliseconds)))
    }

    /// The state or failure reason the marker alone cannot explain. A command's
    /// nonzero exit is distinct from a rejected invocation or a tool execution error.
    pub fn status_note(&self) -> Option<&str> {
        match self.status {
            ToolStatus::AwaitingApproval => Some("awaiting approval"),
            ToolStatus::Denied => Some("denied"),
            ToolStatus::Cancelled => Some("cancelled"),
            ToolStatus::Done if self.shell_note.is_some() => self.failure_reason.as_deref(),
            ToolStatus::Error => self.failure_reason.as_deref(),
            ToolStatus::Requested | ToolStatus::Running | ToolStatus::Done => None,
        }
    }

    /// The label padded to the shared chip width.
    pub fn chip_label(&self) -> String {
        pad_chip_label(self.action_label())
    }

    pub fn action(&self) -> String {
        let mut action = self.chip_label();
        if let Some(target) = self.mcp_target() {
            action.push_str("  ");
            action.push_str(&target);
        }
        if !self.arguments_available {
            action.push_str("  (arguments unavailable)");
        } else if !self.action_arguments.is_empty() {
            action.push_str("  ");
            action.push_str(&self.action_arguments);
        }
        action
    }

    /// A concise display summary; the original arguments remain in retained detail.
    /// A recognised shell command reads as what it does, such as `Rust tests`. The
    /// arguments are relative to the folder the call's run used. Before the backend has
    /// reported one, the TUI's own working directory stands in: the launcher starts the
    /// TUI and its backend in the same folder.
    pub fn display_arguments(&self) -> String {
        match self.command_summary.filter(|_| self.name == "bash") {
            Some(summary) => summary.label(),
            None => self.action_line_arguments(),
        }
    }

    /// The arguments as the action line shows them: like [`Self::display_arguments`], but
    /// a shell command is always shown as typed, so the line reads `Ran cargo test`.
    pub fn action_line_arguments(&self) -> String {
        if let Some(label) = &self.action_label {
            return label.subject.clone();
        }
        if let Some(script) = &self.script {
            return script.subject();
        }
        let arguments = if self.background_start {
            self.action_arguments
                .strip_prefix("start ")
                .unwrap_or(&self.action_arguments)
        } else {
            &self.action_arguments
        };
        let cwd = self.display_base.as_deref().map(str::to_owned).or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|root| root.display().to_string())
        });
        let Some(cwd) = cwd.as_deref().filter(|cwd| cwd.len() > 1) else {
            return arguments.to_owned();
        };
        match self.name.as_str() {
            "bash" => workspace_relative_command(arguments, cwd),
            "read" | "edit" | "write" | "ls" => match self
                .action_arguments
                .strip_prefix(cwd)
                .and_then(|rest| rest.strip_prefix('/'))
            {
                Some("") => ".".to_owned(),
                Some(relative) => relative.to_owned(),
                None => self.action_arguments.clone(),
            },
            "grep" | "find" => match self.action_arguments.rsplit_once(" in ") {
                Some((pattern, path)) => match path.strip_prefix(cwd) {
                    Some("") => format!("{pattern} in ."),
                    Some(rest) if rest.starts_with('/') => format!("{pattern} in {}", &rest[1..]),
                    _ => self.action_arguments.clone(),
                },
                None => self.action_arguments.clone(),
            },
            _ => self.action_arguments.clone(),
        }
    }

    pub fn preview(&self) -> &str {
        &self.detail
    }

    pub fn has_retained_detail(&self) -> bool {
        matches!(self.structured_detail, DetailAvailability::LiveRetained(_))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessCardSnapshot {
    pub process_id: String,
    pub task_label: Option<String>,
    /// None when the launch is missing, e.g. a poll restored from history.
    pub launch_kind: Option<ActionKind>,
    /// Distinguish launches even when two checks report the same process id.
    pub(crate) launch_sequence: Option<u64>,
    pub display_state: ProcessDisplayState,
    pub poll_count: u32,
    pub call_count: u32,
    pub retained_output: BoundedText,
    pub backend_truncated: bool,
    pub backend_dropped_bytes: u64,
    /// The finished process's exit code; background output carries no exit line.
    pub exit_code: Option<i32>,
    /// How long the finished process ran, from its start to its exit.
    pub elapsed_ms: Option<u64>,
    pub(crate) shell_note: Option<&'static str>,
    last_stream_label: Option<&'static str>,
    last_sequence: Option<u64>,
    approval_sequence: Option<u64>,
    approval_resolved: bool,
}

impl ProcessCardSnapshot {
    pub fn new(process_id: String) -> Self {
        Self {
            process_id,
            task_label: None,
            launch_kind: None,
            launch_sequence: None,
            display_state: ProcessDisplayState::Observed,
            poll_count: 0,
            call_count: 0,
            retained_output: BoundedText::default(),
            backend_truncated: false,
            backend_dropped_bytes: 0,
            exit_code: None,
            elapsed_ms: None,
            shell_note: None,
            last_stream_label: None,
            last_sequence: None,
            approval_sequence: None,
            approval_resolved: false,
        }
    }

    pub fn begin(&mut self, operation: ProcessOperation, sequence: u64) -> bool {
        if !self.accept_sequence(sequence) {
            return false;
        }
        self.call_count = self.call_count.saturating_add(1);
        self.display_state = match operation {
            ProcessOperation::Poll => {
                self.poll_count = self.poll_count.saturating_add(1);
                ProcessDisplayState::Polling
            }
            ProcessOperation::Cancel => ProcessDisplayState::Cancelling,
        };
        true
    }

    pub fn approval_requested(&mut self, operation: ProcessOperation, sequence: u64) -> bool {
        if self.approval_sequence == Some(sequence) || !self.accept_sequence(sequence) {
            return false;
        }
        self.approval_sequence = Some(sequence);
        self.approval_resolved = false;
        self.display_state = match operation {
            ProcessOperation::Poll => ProcessDisplayState::PollAwaitingApproval,
            ProcessOperation::Cancel => ProcessDisplayState::CancelAwaitingApproval,
        };
        true
    }

    pub fn approve(&mut self, operation: ProcessOperation, sequence: u64) -> bool {
        if (self.approval_sequence == Some(sequence) && self.approval_resolved)
            || !self.accept_sequence(sequence)
        {
            return false;
        }
        self.approval_sequence = Some(sequence);
        self.approval_resolved = true;
        self.display_state = match operation {
            ProcessOperation::Poll => ProcessDisplayState::Polling,
            ProcessOperation::Cancel => ProcessDisplayState::Cancelling,
        };
        true
    }

    pub fn deny(
        &mut self,
        operation: ProcessOperation,
        reason: Option<&str>,
        sequence: u64,
    ) -> bool {
        if (self.approval_sequence == Some(sequence) && self.approval_resolved)
            || !self.accept_sequence(sequence)
        {
            return false;
        }
        self.approval_sequence = Some(sequence);
        self.approval_resolved = true;
        if let Some(reason) = reason.filter(|reason| !reason.is_empty()) {
            self.append_unlabelled(&bounded_reason(reason));
        }
        self.display_state = match operation {
            ProcessOperation::Poll => ProcessDisplayState::PollDenied,
            ProcessOperation::Cancel => ProcessDisplayState::CancelDenied,
        };
        true
    }

    pub fn interrupt(&mut self, operation: ProcessOperation, sequence: u64) -> bool {
        if !self.accept_sequence(sequence) {
            return false;
        }
        self.display_state = match operation {
            ProcessOperation::Poll => ProcessDisplayState::PollInterrupted,
            ProcessOperation::Cancel => ProcessDisplayState::CancelInterrupted,
        };
        true
    }

    pub fn conflict(&mut self, operation: ProcessOperation, sequence: u64) -> bool {
        if !self.accept_sequence(sequence) {
            return false;
        }
        self.append_unlabelled("call ID metadata changed; result correlation is ambiguous");
        self.display_state = match operation {
            ProcessOperation::Poll => ProcessDisplayState::PollInterrupted,
            ProcessOperation::Cancel => ProcessDisplayState::CancelInterrupted,
        };
        true
    }

    pub fn observe(
        &mut self,
        operation: ProcessOperation,
        result: &ToolResultInput,
        sequence: u64,
    ) -> bool {
        let update_display_state = self.accept_sequence(sequence);
        let stdout = result.stdout.as_deref().unwrap_or("");
        let stderr = result.stderr.as_deref().unwrap_or("");
        if !stdout.is_empty() {
            self.append_stream("stdout:", stdout);
        }
        if !stderr.is_empty() {
            self.append_stream("stderr:", stderr);
        }
        let process_error = result
            .process_error
            .as_deref()
            .filter(|value| !value.is_empty());
        let fallback_output = result.output_tail.as_deref().unwrap_or(&result.output);
        let uses_fallback_output = process_error.is_none()
            && stdout.is_empty()
            && stderr.is_empty()
            && result.process_state.is_none()
            && !fallback_output.is_empty();
        if let Some(error) = process_error {
            self.append_unlabelled(&bounded_reason(error));
        } else if uses_fallback_output {
            self.append_unlabelled(fallback_output);
        }
        if let Some(hint) = result
            .recovery_hint
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            self.append_unlabelled(&format!("Recovery: {}", bounded_reason(hint)));
        }
        self.backend_truncated |=
            result.truncated || result.stdout_truncated || result.stderr_truncated;
        self.backend_dropped_bytes = self
            .backend_dropped_bytes
            .saturating_add(result.stdout_dropped_bytes)
            .saturating_add(result.stderr_dropped_bytes)
            .saturating_add(if uses_fallback_output {
                result
                    .output_source_bytes
                    .saturating_sub(u64::try_from(fallback_output.len()).unwrap_or(u64::MAX))
            } else {
                0
            })
            .saturating_add(
                result
                    .stdout_source_bytes
                    .saturating_sub(u64::try_from(stdout.len()).unwrap_or(u64::MAX)),
            )
            .saturating_add(
                result
                    .stderr_source_bytes
                    .saturating_sub(u64::try_from(stderr.len()).unwrap_or(u64::MAX)),
            );
        // A process that has ended never runs again, so a result that does not read
        // it as ended was read before its `process.ended` event arrived.
        let next_state = process_result_state(operation, result);
        let stale = self.display_state.terminal() && !next_state.terminal();
        if update_display_state && !stale {
            self.display_state = next_state;
            if let Some(note) = result.shell_note() {
                self.shell_note = Some(note);
            }
            self.exit_code = result
                .exit_code
                .and_then(|code| i32::try_from(code).ok())
                .filter(|_| {
                    matches!(
                        self.display_state,
                        ProcessDisplayState::Completed | ProcessDisplayState::Failed
                    )
                });
            self.elapsed_ms = result
                .process_started_at_ms
                .zip(result.process_ended_at_ms)
                .filter(|_| self.display_state.terminal())
                .and_then(|(started, ended)| u64::try_from(ended.checked_sub(started)?).ok());
        }
        true
    }

    pub(crate) fn reconcile_historical_result(
        &mut self,
        operation: ProcessOperation,
        result: &ToolResultInput,
        sequence: u64,
        denied: bool,
    ) -> bool {
        if !denied {
            return self.observe(operation, result, sequence);
        }
        if self.last_sequence.is_some_and(|current| sequence < current) {
            self.append_unlabelled("denied");
            return true;
        }
        self.deny(operation, Some("denied"), sequence)
    }

    pub(crate) fn merge_historical_newer(&mut self, newer: &Self) -> u64 {
        let sequence_offset = self
            .last_sequence
            .map_or(0, |sequence| sequence.saturating_add(1));
        let separator = usize::from(
            !self.retained_output.text.is_empty() && !newer.retained_output.text.is_empty(),
        );
        let combined = match (
            self.retained_output.text.is_empty(),
            newer.retained_output.text.is_empty(),
        ) {
            (true, _) => newer.retained_output.text.clone(),
            (_, true) => self.retained_output.text.clone(),
            (false, false) => format!(
                "{}\n{}",
                self.retained_output.text, newer.retained_output.text
            ),
        };
        let source_bytes = self
            .retained_output
            .source_bytes
            .saturating_add(newer.retained_output.source_bytes)
            .saturating_add(u64::try_from(separator).unwrap_or(u64::MAX));
        let source_lines = self
            .retained_output
            .source_lines
            .saturating_add(newer.retained_output.source_lines)
            .saturating_add(u64::from(
                separator > 0 && self.retained_output.text.ends_with('\n'),
            ));
        let mut retained =
            BoundedText::tail(&combined, TOOL_OUTPUT_MAX_BYTES, TOOL_OUTPUT_MAX_LINES);
        retained.source_bytes = source_bytes;
        retained.source_lines = source_lines;
        retained.base_offset =
            source_bytes.saturating_sub(u64::try_from(retained.text.len()).unwrap_or(u64::MAX));
        retained.dropped_bytes = retained.base_offset;
        retained.dropped_lines = source_lines.saturating_sub(logical_line_count(&retained.text));

        self.task_label = newer.task_label.clone().or_else(|| self.task_label.clone());
        self.launch_kind = newer.launch_kind.or(self.launch_kind);
        self.launch_sequence = newer.launch_sequence.or(self.launch_sequence);
        self.display_state = newer.display_state;
        self.shell_note = newer.shell_note.or_else(|| {
            (self.exit_code == newer.exit_code)
                .then_some(self.shell_note)
                .flatten()
        });
        self.exit_code = newer.exit_code;
        self.elapsed_ms = newer.elapsed_ms;
        self.poll_count = self.poll_count.saturating_add(newer.poll_count);
        self.call_count = self.call_count.saturating_add(newer.call_count);
        self.retained_output = retained;
        self.backend_truncated |= newer.backend_truncated;
        self.backend_dropped_bytes = self
            .backend_dropped_bytes
            .saturating_add(newer.backend_dropped_bytes);
        let last_stream_label = if newer.retained_output.text.is_empty() {
            self.last_stream_label
        } else {
            newer.last_stream_label
        };
        self.last_stream_label = last_stream_label
            .filter(|label| self.retained_output.text.lines().any(|line| line == *label));
        self.last_sequence = newer
            .last_sequence
            .map(|sequence| sequence.saturating_add(sequence_offset));
        self.approval_sequence = None;
        self.approval_resolved = false;
        sequence_offset
    }

    pub(crate) fn prepend_historical_older(&mut self, older: &Self) -> u64 {
        let approval_sequence = self.approval_sequence;
        let approval_resolved = self.approval_resolved;
        let mut merged = older.clone();
        let sequence_offset = merged.merge_historical_newer(self);
        merged.approval_sequence = approval_sequence.map(|sequence| {
            sequence
                .checked_add(sequence_offset)
                .expect("tool lifecycle sequence exhausted")
        });
        merged.approval_resolved = approval_resolved;
        *self = merged;
        sequence_offset
    }

    pub(crate) fn next_historical_sequence(&self) -> u64 {
        self.last_sequence
            .map_or(0, |sequence| sequence.saturating_add(1))
    }

    pub(crate) fn release_historical_sequence(&mut self) {
        self.last_sequence = None;
        self.approval_sequence = None;
        self.approval_resolved = false;
    }

    fn accept_sequence(&mut self, sequence: u64) -> bool {
        if self.last_sequence.is_some_and(|current| sequence < current) {
            return false;
        }
        self.last_sequence = Some(sequence);
        true
    }

    pub fn action_label(&self) -> &'static str {
        "Process"
    }

    /// How long the finished process ran, for its action line.
    pub fn elapsed_label(&self) -> Option<String> {
        self.elapsed_ms.map(format_duration)
    }

    pub fn masked_exit(&self) -> bool {
        self.shell_note == Some("check pipeline") && self.exit_code == Some(0)
    }

    pub fn empty_search(&self) -> bool {
        self.shell_note == Some("no matches") && self.exit_code == Some(1)
    }

    /// The state the action line spells out beyond what its marker says. Plain
    /// running and terminal outcomes are spelled out so process rows scan as tasks.
    pub fn status_note(&self) -> Option<&'static str> {
        match self.display_state {
            ProcessDisplayState::Completed | ProcessDisplayState::Failed
                if self.shell_note.is_some() =>
            {
                self.shell_note
            }
            ProcessDisplayState::Running => Some("running"),
            ProcessDisplayState::Completed if self.exit_code == Some(0) => Some("exit 0"),
            ProcessDisplayState::Completed => Some("completed"),
            ProcessDisplayState::Failed => Some("failed"),
            ProcessDisplayState::PollAwaitingApproval => Some("poll awaiting approval"),
            ProcessDisplayState::CancelAwaitingApproval => Some("cancellation awaiting approval"),
            ProcessDisplayState::Polling => Some("polling"),
            ProcessDisplayState::Cancelling => Some("cancelling"),
            ProcessDisplayState::TimedOut => Some("timed out"),
            ProcessDisplayState::Cancelled => Some("cancelled"),
            ProcessDisplayState::PollDenied => Some("poll denied"),
            ProcessDisplayState::CancelDenied => Some("cancellation denied"),
            ProcessDisplayState::PollInterrupted => Some("poll interrupted"),
            ProcessDisplayState::CancelInterrupted => Some("cancellation interrupted"),
            ProcessDisplayState::PollFailed => Some("poll failed"),
            ProcessDisplayState::CancelFailed => Some("cancellation failed"),
            ProcessDisplayState::Observed => Some("observed"),
            ProcessDisplayState::Gone => Some("no longer running"),
        }
    }

    /// The label padded to the shared chip width.
    pub fn chip_label(&self) -> String {
        pad_chip_label(self.action_label().to_owned())
    }

    pub fn action(&self) -> String {
        let label = self.chip_label();
        format!(
            "{label}  {} · {} call{} · {} poll{}",
            clip_chars(
                &one_line(identity_for_display(&self.process_id)),
                PROCESS_ID_DISPLAY_MAX_CHARS,
            ),
            self.call_count,
            if self.call_count == 1 { "" } else { "s" },
            self.poll_count,
            if self.poll_count == 1 { "" } else { "s" },
        )
    }

    pub fn preview(&self) -> BoundedText {
        self.retained_output.preview_tail()
    }

    fn append_stream(&mut self, label: &'static str, output: &str) {
        let normalized = normalize_newlines(output);
        if normalized.is_empty() {
            return;
        }
        let content = normalized.trim_end_matches('\n');
        let content = if content.is_empty() { "\n" } else { content };
        let chunk = if self.last_stream_label == Some(label) {
            content.to_owned()
        } else {
            format!("{label}\n{content}")
        };
        self.append_chunk(&chunk);
        self.last_stream_label = self
            .retained_output
            .text
            .lines()
            .any(|line| line == label)
            .then_some(label);
    }

    fn append_unlabelled(&mut self, output: &str) {
        let normalized = normalize_newlines(output);
        if normalized.is_empty() {
            return;
        }
        let content = normalized.trim_end_matches('\n');
        self.append_chunk(if content.is_empty() { "\n" } else { content });
        self.last_stream_label = None;
    }

    fn append_chunk(&mut self, chunk: &str) {
        let combined = if self.retained_output.text.is_empty() {
            chunk.to_owned()
        } else {
            format!("{}\n{chunk}", self.retained_output.text)
        };
        let previously_dropped = self.retained_output.base_offset;
        let previously_dropped_lines = self.retained_output.dropped_lines;
        let mut bounded =
            BoundedText::tail(&combined, TOOL_OUTPUT_MAX_BYTES, TOOL_OUTPUT_MAX_LINES);
        bounded.base_offset = bounded.base_offset.saturating_add(previously_dropped);
        bounded.source_bytes = bounded.source_bytes.saturating_add(previously_dropped);
        bounded.source_lines = bounded
            .source_lines
            .saturating_add(previously_dropped_lines);
        bounded.dropped_bytes = bounded.base_offset;
        bounded.dropped_lines = bounded
            .dropped_lines
            .saturating_add(previously_dropped_lines);
        self.retained_output = bounded;
    }
}

pub fn bounded_tool_arguments(name: &str, arguments: &Value) -> Value {
    let Some(arguments) = arguments.as_object() else {
        return Value::Object(Map::new());
    };
    bounded_tool_arguments_map(name, arguments)
}

pub fn bounded_tool_arguments_map(name: &str, arguments: &Map<String, Value>) -> Value {
    let keys: &[&str] = match name {
        "read" => &["path", "offset", "limit"],
        "grep" => &[
            "pattern",
            "path",
            "glob",
            "ignore_case",
            "literal",
            "context",
            "max_results",
        ],
        "find" => &["pattern", "path", "max_results"],
        "ls" => &["path", "all"],
        "bash" => &[
            "operation",
            "command",
            "cwd",
            "process_id",
            "wait_seconds",
            "until",
            "lifetime_seconds",
            "yield_seconds",
        ],
        "edit" | "write" => &["path"],
        crate::script_card::SPAWN_AGENT => {
            // The tasks together keep to what a card holds of a script.
            let mut room = crate::script_card::SCRIPT_MAX_BYTES;
            let mut tasks = Vec::new();
            for task in
                crate::script_card::subagent_tasks(arguments.get("tasks"), arguments.get("task"))
            {
                let mut end = task.len().min(room);
                while !task.is_char_boundary(end) {
                    end -= 1;
                }
                room -= end;
                tasks.push(Value::String(task[..end].to_owned()));
            }
            let mut bounded = Map::new();
            bounded.insert("tasks".into(), Value::Array(tasks));
            if arguments.get("context").and_then(Value::as_str) == Some("fork") {
                bounded.insert("context".into(), Value::String("fork".into()));
            }
            return Value::Object(bounded);
        }
        crate::script_card::CODEMODE => {
            let mut bounded = Map::new();
            if let Some(code) = arguments.get("code").and_then(Value::as_str) {
                let mut end = code.len().min(crate::script_card::SCRIPT_MAX_BYTES);
                while !code.is_char_boundary(end) {
                    end -= 1;
                }
                bounded.insert("code".into(), Value::String(code[..end].to_owned()));
            }
            if let Some(title) = arguments.get("title") {
                bounded.insert("title".into(), bounded_argument_value(title, 256));
            }
            return Value::Object(bounded);
        }
        _ => {
            let mut bounded = Map::new();
            let mut selected: Vec<&String> = Vec::with_capacity(GENERIC_MAX_ITEMS);
            for key in arguments.keys() {
                let position = selected
                    .binary_search_by(|candidate| candidate.as_str().cmp(key.as_str()))
                    .unwrap_or_else(|position| position);
                if position < GENERIC_MAX_ITEMS {
                    selected.insert(position, key);
                    if selected.len() > GENERIC_MAX_ITEMS {
                        selected.pop();
                    }
                }
            }
            let mut non_strings = Vec::new();
            for key in selected {
                let value = arguments.get(key).expect("selected key exists");
                let bounded_key = clip_chars(key, 64);
                if matches!(value, Value::Array(_) | Value::Object(_)) {
                    non_strings.push(Value::String(bounded_key.clone()));
                }
                bounded.insert(
                    bounded_key,
                    bounded_argument_value(value, GENERIC_VALUE_MAX_CHARS),
                );
            }
            let omitted = arguments.len().saturating_sub(bounded.len());
            let first_url = arguments
                .get("urls")
                .and_then(Value::as_array)
                .and_then(|items| items.first())
                .and_then(Value::as_str)
                .filter(|url| !url.trim().is_empty())
                .map(|url| clip_chars(url, GENERIC_VALUE_MAX_CHARS));
            let mut wrapper = Map::with_capacity(
                2 + usize::from(first_url.is_some()) + usize::from(!non_strings.is_empty()),
            );
            wrapper.insert(GENERIC_ITEMS_KEY.into(), Value::Object(bounded));
            wrapper.insert(GENERIC_OMITTED_KEY.into(), Value::from(omitted as u64));
            if let Some(first_url) = first_url {
                wrapper.insert(GENERIC_FIRST_URL_KEY.into(), Value::String(first_url));
            }
            if !non_strings.is_empty() {
                wrapper.insert(
                    GENERIC_NON_STRING_KEYS_KEY.into(),
                    Value::Array(non_strings),
                );
            }
            return Value::Object(wrapper);
        }
    };
    let mut bounded = Map::new();
    for key in keys {
        let Some(value) = arguments.get(*key) else {
            continue;
        };
        let retained = if *key == "process_id" {
            value
                .as_str()
                .map(|source| {
                    if source.trim().is_empty() {
                        "b:".to_owned()
                    } else {
                        bounded_identity(source)
                    }
                })
                .map(Value::String)
                .unwrap_or_else(|| bounded_argument_value(value, 64))
        } else if *key == "path"
            && matches!(name, "read" | "edit" | "write")
            && value
                .as_str()
                .is_some_and(|path| path.len() <= FILE_REFERENCE_MAX_BYTES)
        {
            // The card opens this file, so it keeps the path exactly; the action shown
            // is clipped when it is formatted.
            value.clone()
        } else {
            let max_chars = if *key == "command" {
                BUILTIN_ACTION_MAX_CHARS
            } else {
                256
            };
            bounded_argument_value(value, max_chars)
        };
        bounded.insert((*key).to_owned(), retained);
    }
    Value::Object(bounded)
}

fn bounded_argument_value(value: &Value, max_chars: usize) -> Value {
    match value {
        Value::String(value) => Value::String(clip_chars(value, max_chars)),
        Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
        Value::Array(values) => Value::String(format!("[{} items]", values.len())),
        Value::Object(values) => Value::String(format!("{{{} fields}}", values.len())),
    }
}

pub fn bounded_identity(source: &str) -> String {
    if source.len() <= IDENTITY_MAX_BYTES {
        return format!("r{}:{source}", source.len());
    }
    let digest = Sha256::digest(source.as_bytes());
    let mut encoded = String::with_capacity(2 + digest.len() * 2);
    encoded.push_str("h:");
    for byte in digest {
        write!(&mut encoded, "{byte:02x}").expect("writing to a string cannot fail");
    }
    encoded
}

fn call_identity_for_display(identity: &str) -> String {
    if identity.starts_with("h:") {
        return identity.to_owned();
    }
    let source = identity_for_display(identity);
    if source.strip_prefix("h:").is_some_and(|digest| {
        digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
    }) {
        return identity.to_owned();
    }
    if source.chars().count() <= CALL_ID_RETAINED_MAX_CHARS {
        return source.to_owned();
    }
    let digest = Sha256::digest(source.as_bytes());
    let mut encoded = String::with_capacity(66);
    encoded.push_str("h:");
    for byte in digest {
        write!(&mut encoded, "{byte:02x}").expect("writing to a string cannot fail");
    }
    encoded
}

pub(crate) fn identity_for_display(identity: &str) -> &str {
    if identity == "b:" {
        return "";
    }
    let Some(encoded) = identity.strip_prefix('r') else {
        return identity;
    };
    let Some((length, source)) = encoded.split_once(':') else {
        return identity;
    };
    if length.parse::<usize>().ok() == Some(source.len()) {
        source
    } else {
        identity
    }
}

pub fn process_call_identity(name: &str, arguments: &Value) -> Option<ProcessCallIdentity> {
    if name != "bash" {
        return None;
    }
    let object = arguments.as_object()?;
    let operation = match object.get("operation").and_then(Value::as_str)? {
        "poll" => ProcessOperation::Poll,
        "cancel" => ProcessOperation::Cancel,
        _ => return None,
    };
    let process_id = object.get("process_id")?.as_str()?;
    if identity_for_display(process_id).trim().is_empty() {
        return None;
    }
    Some(ProcessCallIdentity {
        process_id: process_id.to_owned(),
        operation,
    })
}

pub fn tool_result_status(result: &ToolResultInput) -> ToolStatus {
    if result.process_state.as_deref() == Some("cancelled") {
        ToolStatus::Cancelled
    } else if result.is_error && crate::tool_presentation::is_denial(result.failure_code.as_deref())
    {
        ToolStatus::Denied
    } else if result.is_error
        || result.exit_code.is_some_and(|code| code != 0)
        || matches!(
            result.process_state.as_deref(),
            Some("failed" | "timed_out")
        )
    {
        ToolStatus::Error
    } else {
        ToolStatus::Done
    }
}

fn process_result_state(
    operation: ProcessOperation,
    result: &ToolResultInput,
) -> ProcessDisplayState {
    match result.process_state.as_deref() {
        Some("running") => ProcessDisplayState::Running,
        Some("completed") => {
            if tool_result_status(result) == ToolStatus::Done {
                ProcessDisplayState::Completed
            } else {
                ProcessDisplayState::Failed
            }
        }
        Some("failed") => ProcessDisplayState::Failed,
        Some("timed_out") => ProcessDisplayState::TimedOut,
        Some("cancelled") => ProcessDisplayState::Cancelled,
        _ if tool_result_status(result) == ToolStatus::Denied => match operation {
            ProcessOperation::Poll => ProcessDisplayState::PollDenied,
            ProcessOperation::Cancel => ProcessDisplayState::CancelDenied,
        },
        _ if tool_result_status(result) == ToolStatus::Error => match operation {
            ProcessOperation::Poll => ProcessDisplayState::PollFailed,
            ProcessOperation::Cancel => ProcessDisplayState::CancelFailed,
        },
        _ => ProcessDisplayState::Observed,
    }
}

fn preferred_result_detail(result: &ToolResultInput, preview: &str, status: ToolStatus) -> String {
    if status == ToolStatus::Error {
        if let Some(error) = result
            .process_error
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            return bounded_reason(error);
        }
        if let Some(hint) = result
            .recovery_hint
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            return bounded_reason(hint);
        }
    }
    if status == ToolStatus::Done {
        if let Some(summary) = result.summary.as_deref().filter(|value| !value.is_empty()) {
            return bounded_reason(summary);
        }
    }
    preview.to_owned()
}

fn known_tool(name: &str) -> bool {
    matches!(
        name,
        "bash" | "read" | "grep" | "find" | "ls" | "edit" | "write"
    )
}

/// The parent card for a tool that owns nested calls.
fn script_of_call(input: &ToolCallInput) -> Option<Box<crate::script_card::ScriptCard>> {
    crate::script_card::ScriptCard::for_call(&input.name, &input.arguments).map(Box::new)
}

fn format_tool_arguments(name: &str, arguments: &Value) -> String {
    // An untitled codemode call names the tool alone.
    if name == crate::script_card::CODEMODE {
        return crate::script_card::ScriptCard::from_arguments(arguments)
            .title
            .unwrap_or_default();
    }
    // A subagent's line shows the start of its task.
    if name == crate::script_card::SPAWN_AGENT {
        return crate::script_card::ScriptCard::from_task(arguments).subject();
    }
    if !known_tool(name) {
        return format_generic_value(arguments);
    }
    let Some(arguments) = arguments.as_object() else {
        return clip_chars(&scalar_value(arguments), GENERIC_VALUE_MAX_CHARS);
    };
    let formatted = match name {
        "read" => format_read(arguments),
        "grep" => format_grep(arguments),
        "find" => format_find(arguments),
        "ls" => path_value(arguments, "path", "."),
        "bash" => format_bash(arguments),
        "edit" | "write" => path_value(arguments, "path", "<path>"),
        _ => unreachable!("unknown tools return before built-in formatting"),
    };
    if formatted.len() <= BUILTIN_ACTION_MAX_CHARS {
        formatted
    } else {
        clip_chars(&formatted, BUILTIN_ACTION_MAX_CHARS)
    }
}

fn format_read(arguments: &Map<String, Value>) -> String {
    let mut output = path_value(arguments, "path", "<path>");
    let offset = positive_u64(arguments.get("offset"));
    let limit = positive_u64(arguments.get("limit"));
    if offset.is_some() || limit.is_some() {
        let start = offset.unwrap_or(1);
        let end = limit.map(|limit| start.saturating_add(limit).saturating_sub(1));
        output.push(':');
        output.push_str(&start.to_string());
        output.push('-');
        if let Some(end) = end {
            output.push_str(&end.to_string());
        }
    }
    output
}

fn format_grep(arguments: &Map<String, Value>) -> String {
    let pattern = string_value(arguments, "pattern", "");
    let path = path_value(arguments, "path", ".");
    let pattern = clip_chars(&one_line(&pattern), 64);
    if pattern.is_empty() {
        format!("text in {path}")
    } else {
        format!("text for “{pattern}” in {path}")
    }
}

fn format_find(arguments: &Map<String, Value>) -> String {
    let pattern = string_value(arguments, "pattern", "*");
    let path = path_value(arguments, "path", ".");
    format!(
        "for files matching “{}” in {path}",
        clip_chars(&one_line(&pattern), 64)
    )
}

fn is_background_start(input: &ToolCallInput) -> bool {
    input.name == "bash"
        && input.arguments.get("operation").and_then(Value::as_str) == Some("start")
}

fn command_offset(input: &ToolCallInput, displayed: &str) -> Option<usize> {
    if input.name != "bash" || matches!(input.detail_source, ToolDetailSource::Unavailable(_)) {
        return None;
    }
    let args = &input.arguments;
    if args.get("operation").is_some_and(|op| op != "run") {
        return None;
    }
    let command = args.get("command")?.as_str()?;
    if command.is_empty() || command.ends_with('…') {
        return None;
    }
    let prefix = displayed.strip_suffix(command)?;
    match args.get("cwd") {
        None if prefix.is_empty() => Some(0),
        Some(Value::String(cwd)) if !cwd.ends_with('…') && prefix == format!("(cwd: {cwd}) ") => {
            Some(prefix.len())
        }
        _ => None,
    }
}

fn format_bash(arguments: &Map<String, Value>) -> String {
    let operation = arguments
        .get("operation")
        .and_then(Value::as_str)
        .unwrap_or("run");
    if matches!(operation, "poll" | "cancel") {
        return format!(
            "{operation} {}",
            clip_chars(
                &one_line(&string_value(arguments, "process_id", "<process>")),
                PROCESS_ID_DISPLAY_MAX_CHARS,
            )
        );
    }
    let command = string_value(arguments, "command", "");
    let command = match arguments.get("cwd").and_then(Value::as_str) {
        Some(cwd) => format!("(cwd: {}) {command}", clip_chars(&one_line(cwd), 80)),
        None => command,
    };
    if operation == "start" {
        format!("start {}", clip_chars(&one_line(&command), 180))
    } else {
        clip_chars(&one_line(&command), 190)
    }
}

fn mcp_subject(input: &ToolCallInput) -> Option<String> {
    let (server, tool) = input.name.strip_prefix("mcp__")?.split_once("__")?;
    if server.is_empty() || tool.is_empty() {
        return None;
    }
    let object = input.arguments.as_object()?;
    let non_strings = generic_non_string_keys(object);
    let arguments = object
        .get(GENERIC_ITEMS_KEY)
        .and_then(Value::as_object)
        .unwrap_or(object);
    // Prefer the thing being looked up over pagination and transport options.
    // Unknown argument shapes keep the existing generic summary.
    [
        "query", "id", "issueId", "issue_id", "number", "path", "url", "name",
    ]
    .into_iter()
    .find_map(|key| {
        if non_strings.is_some_and(|keys| keys.iter().any(|item| item.as_str() == Some(key))) {
            return None;
        }
        match arguments.get(key)? {
            Value::String(value) if !value.trim().is_empty() => {
                Some(clip_chars(&one_line(value), GENERIC_VALUE_MAX_CHARS))
            }
            Value::Number(value) => Some(value.to_string()),
            _ => None,
        }
    })
}

fn format_generic_value(arguments: &Value) -> String {
    let Some(object) = arguments.as_object() else {
        return clip_chars(&scalar_value(arguments), GENERIC_VALUE_MAX_CHARS);
    };
    if let Some((items, omitted)) = generic_argument_items(object) {
        return format_generic(items, usize::try_from(omitted).unwrap_or(usize::MAX));
    }
    format_generic(object, object.len().saturating_sub(GENERIC_MAX_ITEMS))
}

pub fn mcp_target_of(name: &str) -> Option<String> {
    let (server, tool) = name.strip_prefix("mcp__")?.split_once("__")?;
    if server.is_empty() || tool.is_empty() {
        return None;
    }
    Some(clip_chars(
        &one_line(&format!("{server}/{tool}")),
        TOOL_LABEL_MAX_CHARS * 2,
    ))
}

pub fn skill_name_of_call(name: &str, arguments: &Value) -> Option<String> {
    if name != "skill" {
        return None;
    }
    let object = arguments.as_object()?;
    let raw = if let Some((items, _)) = generic_argument_items(object) {
        if generic_non_string_keys(object)
            .is_some_and(|keys| keys.iter().any(|item| item.as_str() == Some("name")))
        {
            return None;
        }
        items.get("name")?.as_str()?
    } else {
        object.get("name")?.as_str()?
    };
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| bounded_tool_name(trimmed))
}

/// The arguments a generic tool's bounded record keeps, and how many it left out;
/// `None` when `object` is not such a record.
pub fn generic_argument_items(object: &Map<String, Value>) -> Option<(&Map<String, Value>, u64)> {
    let has_unexpected_key = object
        .keys()
        .filter(|key| key.as_str() != GENERIC_ITEMS_KEY && key.as_str() != GENERIC_OMITTED_KEY)
        .any(|key| {
            !matches!(
                key.as_str(),
                GENERIC_FIRST_URL_KEY | GENERIC_NON_STRING_KEYS_KEY
            )
        });
    if has_unexpected_key {
        return None;
    }
    let items = object.get(GENERIC_ITEMS_KEY)?.as_object()?;
    let omitted = object.get(GENERIC_OMITTED_KEY)?.as_u64()?;
    Some((items, omitted))
}

pub(crate) fn generic_first_url(object: &Map<String, Value>) -> Option<&str> {
    generic_argument_items(object)?;
    object.get(GENERIC_FIRST_URL_KEY)?.as_str()
}

pub(crate) fn generic_non_string_keys(object: &Map<String, Value>) -> Option<&[Value]> {
    generic_argument_items(object)?;
    object
        .get(GENERIC_NON_STRING_KEYS_KEY)?
        .as_array()
        .map(Vec::as_slice)
}

fn format_generic(arguments: &Map<String, Value>, omitted: usize) -> String {
    let mut keys: Vec<&String> = Vec::with_capacity(GENERIC_MAX_ITEMS);
    for key in arguments.keys() {
        let position = keys
            .binary_search_by(|candidate| candidate.as_str().cmp(key.as_str()))
            .unwrap_or_else(|position| position);
        if position < GENERIC_MAX_ITEMS {
            keys.insert(position, key);
            if keys.len() > GENERIC_MAX_ITEMS {
                keys.pop();
            }
        }
    }
    let mut parts = Vec::new();
    for key in keys {
        let value = arguments.get(key).expect("key came from map");
        parts.push(format!(
            "{}={}",
            clip_chars(&one_line(key), 32),
            clip_chars(&scalar_value(value), GENERIC_VALUE_MAX_CHARS)
        ));
    }
    if omitted > 0 {
        let marker = format!("… +{omitted} fields");
        while !parts.is_empty()
            && parts.join(" ").chars().count() + 1 + marker.chars().count()
                > GENERIC_ACTION_MAX_CHARS
        {
            parts.pop();
        }
        parts.push(marker);
    }
    clip_chars(&parts.join(" "), GENERIC_ACTION_MAX_CHARS)
}

fn scalar_value(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::String(value) => one_line(value),
        Value::Array(values) => format!("[{} items]", values.len()),
        Value::Object(values) => format!("{{{} fields}}", values.len()),
    }
}

fn path_value(arguments: &Map<String, Value>, key: &str, default: &str) -> String {
    let path = arguments
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or(default);
    if path.len() <= PATH_MAX_CHARS && !path.contains(char::is_whitespace) {
        return path.to_owned();
    }
    middle_clip_chars(&one_line(path), PATH_MAX_CHARS)
}

fn string_value(arguments: &Map<String, Value>, key: &str, default: &str) -> String {
    arguments
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or(default)
        .to_owned()
}

fn positive_u64(value: Option<&Value>) -> Option<u64> {
    value.and_then(Value::as_u64).filter(|value| *value > 0)
}

fn bounded_reason(reason: &str) -> String {
    clip_utf8_bytes(&normalize_newlines(reason), REASON_MAX_BYTES)
}

fn normalize_newlines(source: &str) -> Cow<'_, str> {
    if source.contains('\r') {
        Cow::Owned(source.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(source)
    }
}

pub(crate) fn pad_chip_label(mut label: String) -> String {
    let padding = CHIP_LABEL_CHARS.saturating_sub(label.chars().count());
    label.push_str(&" ".repeat(padding));
    label
}

fn one_line(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The arguments a proxied call passes to `target`, the tool the backend resolved it
/// to. On-demand MCP's `mcp_call` carries them as `{"name": target, "arguments": {...}}`.
/// None for any other call, and for an `mcp_call` whose arguments do not name `target`
/// or carry no argument object. Only the backend's `target` makes a call proxied: a
/// user's own tool named `mcp_call` has none, whatever its arguments name.
pub fn proxied_arguments<'a>(name: &str, arguments: &'a Value, target: &str) -> Option<&'a Value> {
    (name == "mcp_call" && arguments.get("name").and_then(Value::as_str) == Some(target))
        .then(|| arguments.get("arguments"))
        .flatten()
        .filter(|inner| inner.is_object())
}

pub fn proxied_arguments_map<'a>(
    name: &str,
    arguments: &'a Map<String, Value>,
    target: &str,
) -> Option<&'a Map<String, Value>> {
    (name == "mcp_call" && arguments.get("name").and_then(Value::as_str) == Some(target))
        .then(|| arguments.get("arguments").and_then(Value::as_object))
        .flatten()
}

pub fn bounded_tool_name(value: &str) -> String {
    if value.is_empty() {
        return "(unnamed)".to_owned();
    }
    clip_chars(value, TOOL_NAME_MAX_CHARS)
}

fn clip_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_owned();
    }
    let keep = max_chars.saturating_sub(1);
    let mut output = value.chars().take(keep).collect::<String>();
    output.push('…');
    output
}

fn middle_clip_chars(value: &str, max_chars: usize) -> String {
    let count = value.chars().count();
    if count <= max_chars {
        return value.to_owned();
    }
    let left = max_chars.saturating_sub(1) / 2;
    let right = max_chars.saturating_sub(1).saturating_sub(left);
    let prefix = value.chars().take(left).collect::<String>();
    let suffix = value
        .chars()
        .skip(count.saturating_sub(right))
        .collect::<String>();
    format!("{prefix}…{suffix}")
}

fn clip_utf8_bytes(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_owned()
}

#[derive(Clone, Copy)]
enum Retention {
    Head,
    Tail,
}

fn bounded_text(
    source: &str,
    max_bytes: usize,
    max_lines: usize,
    retention: Retention,
) -> BoundedText {
    let source_bytes = u64::try_from(source.len()).unwrap_or(u64::MAX);
    let source_lines = logical_line_count(source);
    let (start, end) = text_bounds(source, source_lines, max_bytes, max_lines, retention);
    let text = source[start..end].to_owned();
    let retained_lines = if text.len() == source.len() {
        source_lines
    } else {
        logical_line_count(&text)
    };
    BoundedText {
        text,
        source_bytes,
        source_lines,
        dropped_bytes: source_bytes.saturating_sub(u64::try_from(end - start).unwrap_or(u64::MAX)),
        dropped_lines: source_lines.saturating_sub(retained_lines),
        base_offset: u64::try_from(start).unwrap_or(u64::MAX),
    }
}

fn text_bounds(
    source: &str,
    lines: u64,
    max_bytes: usize,
    max_lines: usize,
    retention: Retention,
) -> (usize, usize) {
    if source.len() <= max_bytes && lines <= max_lines as u64 {
        return (0, source.len());
    }
    match retention {
        Retention::Head => head_bounds(source, max_bytes, max_lines),
        Retention::Tail => tail_bounds(source, max_bytes, max_lines),
    }
}

fn head_bounds(source: &str, max_bytes: usize, max_lines: usize) -> (usize, usize) {
    if max_lines == 0 {
        return (0, 0);
    }
    let mut end = source.len().min(max_bytes);
    while end > 0 && !source.is_char_boundary(end) {
        end -= 1;
    }
    let mut lines = 1_usize;
    for (index, byte) in source.as_bytes()[..end].iter().enumerate() {
        if *byte == b'\n' {
            if lines == max_lines {
                end = index;
                break;
            }
            lines += 1;
        }
    }
    (0, end)
}

fn tail_bounds(source: &str, max_bytes: usize, max_lines: usize) -> (usize, usize) {
    if max_lines == 0 {
        return (source.len(), source.len());
    }
    let mut start = source.len().saturating_sub(max_bytes);
    while start < source.len() && !source.is_char_boundary(start) {
        start += 1;
    }
    let mut lines = 1_usize;
    for index in (start..source.len()).rev() {
        if source.as_bytes()[index] == b'\n' {
            if index + 1 == source.len() {
                continue;
            }
            if lines == max_lines {
                start = index + 1;
                break;
            }
            lines += 1;
        }
    }
    (start, source.len())
}

pub fn logical_line_count(source: &str) -> u64 {
    if source.is_empty() {
        return 0;
    }
    u64::try_from(
        source
            .as_bytes()
            .iter()
            .filter(|byte| **byte == b'\n')
            .count(),
    )
    .unwrap_or(u64::MAX)
    .saturating_add(u64::from(!source.ends_with('\n')))
}

/// A Bash command as its action line shows it when it runs in `cwd`: a leading
/// `cd <cwd> &&` is a no-op there and is dropped, and `<cwd>/` path prefixes become
/// relative. Once the command changes folder (`cd`, `pushd`), relative paths would
/// read against the wrong folder, so the rest is shown as written.
fn workspace_relative_command(command: &str, cwd: &str) -> String {
    let rest = strip_redundant_cd(command, cwd).unwrap_or(command);
    let changes_folder = rest
        .split(|character: char| {
            character.is_whitespace() || matches!(character, ';' | '&' | '|' | '(')
        })
        .any(|word| matches!(word, "cd" | "pushd" | "popd"));
    if changes_folder {
        return rest.to_owned();
    }
    let prefix = format!("{cwd}/");
    let mut shown = String::with_capacity(rest.len());
    let mut remaining = rest;
    while let Some(index) = remaining.find(&prefix) {
        // Only a path that starts a word is under `cwd`; `/x/a/b` is not `a/b` when
        // `cwd` is `/a`.
        let starts_word = remaining[..index]
            .chars()
            .next_back()
            .is_none_or(|before| before.is_whitespace() || matches!(before, '\'' | '"' | '='));
        shown.push_str(&remaining[..index]);
        remaining = &remaining[index + prefix.len()..];
        if !starts_word {
            shown.push_str(&prefix);
        } else if remaining
            .chars()
            .next()
            .is_none_or(|after| after.is_whitespace() || matches!(after, '\'' | '"'))
        {
            // The folder itself, written with a trailing slash.
            shown.push('.');
        }
    }
    shown.push_str(remaining);
    shown
}

/// The command after a leading `cd <cwd> && `, when the target is exactly `cwd`
/// (quoted or with a trailing slash), or None.
fn strip_redundant_cd<'a>(command: &'a str, cwd: &str) -> Option<&'a str> {
    let after_cd = command.strip_prefix("cd ")?;
    let (target, rest) = after_cd.split_once(" && ")?;
    let target = target.trim();
    let unquoted = ['\'', '"']
        .into_iter()
        .find_map(|quote| target.strip_prefix(quote)?.strip_suffix(quote))
        .unwrap_or(target);
    let unquoted = unquoted.strip_suffix('/').unwrap_or(unquoted);
    (unquoted == cwd).then_some(rest)
}

/// Read an RFC 3339 time, as the backend writes event and history times, as Unix
/// milliseconds.
pub(crate) fn timestamp_ms(text: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|time| time.timestamp_millis())
}

/// Format a duration compactly: `<0.1s`, `0.2s`, `4.5s`, `12s`, `4m 12s`, `1h 05m`.
/// Each unit is chosen after rounding, so 9.96 s reads `10s` rather than `10.0s`.
pub fn format_duration(milliseconds: u64) -> String {
    if milliseconds < 100 {
        return "<0.1s".into();
    }
    let tenths = milliseconds.saturating_add(50) / 100;
    if tenths < 100 {
        return format!("{}.{}s", tenths / 10, tenths % 10);
    }
    let seconds = milliseconds.saturating_add(500) / 1000;
    if seconds < 60 {
        return format!("{seconds}s");
    }
    if seconds < 3600 {
        return format!("{}m {:02}s", seconds / 60, seconds % 60);
    }
    let minutes = milliseconds.saturating_add(30_000) / 60_000;
    format!("{}h {:02}m", minutes / 60, minutes % 60)
}

#[cfg(test)]
mod tests {
    use super::command::summarize_command;
    use super::*;

    #[test]
    fn explicit_command_directory_is_visible_and_bounded() {
        for (operation, expected) in [
            ("run", "(cwd: site) npm test"),
            ("start", "start (cwd: site) npm test"),
        ] {
            assert_eq!(
                format_tool_arguments(
                    "bash",
                    &serde_json::json!({"operation": operation, "command": "npm test", "cwd": "site"}),
                ),
                expected,
            );
        }
        let shown = format_tool_arguments(
            "bash",
            &serde_json::json!({"command": "npm test", "cwd": "long\n".repeat(500)}),
        );
        assert!(!shown.contains('\n'));
        assert!(shown.chars().count() <= BUILTIN_ACTION_MAX_CHARS);
    }

    #[test]
    fn redundant_cd_is_hidden() {
        let cwd = "/Users/ana/Wisp";
        let shown = |command: &str| workspace_relative_command(command, cwd);
        assert_eq!(shown("cd /Users/ana/Wisp && cargo test"), "cargo test");
        assert_eq!(shown("cd '/Users/ana/Wisp/' && git status"), "git status");
        // Only a leading cd is redundant. Here `start` is part of the command.
        assert_eq!(
            shown("start cd /Users/ana/Wisp && npm run dev"),
            "start cd /Users/ana/Wisp && npm run dev"
        );
        // A cd that changes folder stays, and paths after it are shown as written.
        assert_eq!(
            shown("cd /Users/ana/Wisp/rust && cargo test"),
            "cd /Users/ana/Wisp/rust && cargo test"
        );
        assert_eq!(
            shown("cd rust && cat /Users/ana/Wisp/README.md"),
            "cd rust && cat /Users/ana/Wisp/README.md"
        );
        assert_eq!(
            shown("cd /Users/ana/Wisp && cd rust && ls /Users/ana/Wisp/a"),
            "cd rust && ls /Users/ana/Wisp/a"
        );
        assert_eq!(shown("cd .. && ls"), "cd .. && ls");
        assert_eq!(
            shown("cd /Users/ana/Wispy && ls"),
            "cd /Users/ana/Wispy && ls"
        );
    }

    #[test]
    fn search_paths_become_relative() {
        let cwd = std::env::current_dir().unwrap().display().to_string();
        let card = |path: String| {
            ToolCardSnapshot::requested(
                &ToolCallInput {
                    call_id: "c".into(),
                    name: "grep".into(),
                    arguments: serde_json::json!({"pattern": "todo", "path": path}),
                    detail_source: ToolDetailSource::None,
                },
                ToolStatus::Requested,
            )
        };
        assert_eq!(
            card(format!("{cwd}/src")).display_arguments(),
            "text for “todo” in src"
        );
        assert_eq!(
            card(cwd.clone()).display_arguments(),
            "text for “todo” in ."
        );
        assert_eq!(
            card("/elsewhere".into()).display_arguments(),
            "text for “todo” in /elsewhere"
        );
    }

    #[test]
    fn command_paths_become_relative() {
        let cwd = "/Users/ana/Wisp";
        let shown = |command: &str| workspace_relative_command(command, cwd);
        assert_eq!(
            shown("cat /Users/ana/Wisp/src/a.rs \"/Users/ana/Wisp/b c\""),
            "cat src/a.rs \"b c\""
        );
        assert_eq!(
            shown("ls /mnt/Users/ana/Wisp/x"),
            "ls /mnt/Users/ana/Wisp/x"
        );
        assert_eq!(shown("ls /Users/ana/Wisp"), "ls /Users/ana/Wisp");
        assert_eq!(shown("rm -rf /Users/ana/Wisp/"), "rm -rf .");
        assert_eq!(
            shown("make --prefix=/Users/ana/Wisp/ x"),
            "make --prefix=. x"
        );
    }

    #[test]
    fn duration_formats_compactly() {
        let cases = [
            (40, "<0.1s"),
            (250, "0.3s"),
            (9_960, "10s"),
            (59_600, "1m 00s"),
            (4_500, "4.5s"),
            (12_400, "12s"),
            (252_000, "4m 12s"),
            (3_900_000, "1h 05m"),
        ];
        for (milliseconds, label) in cases {
            assert_eq!(format_duration(milliseconds), label);
        }
    }

    #[test]
    fn command_kinds_preserve_invocations() {
        use ActionKind::{Build, Check, Command, Format, Test};
        for (command, expected) in [
            ("cargo test --workspace", Test),
            ("cargo check", Check),
            ("cargo fmt --all --check", Check),
            ("cargo fmt", Format),
            ("uv run ruff format --check .", Check),
            ("ruff format .", Format),
            ("ruff format -- --check", Format),
            ("ruff check --fix-only .", Format),
            ("git diff --check", Check),
            ("git diff -- --check", Command),
            ("cd site && npm run build", Build),
            ("cargo test && cargo build", Command),
            ("pytest --collect-only", Command),
            ("cargo test --no-run", Command),
            ("cargo test && deploy", Command),
            ("pytest # && cargo build", Command),
            ("ruff --version", Command),
        ] {
            let input = ToolCallInput {
                call_id: "cmd".into(),
                name: "bash".into(),
                arguments: serde_json::json!({"command":command}),
                detail_source: ToolDetailSource::None,
            };
            let card = ToolCardSnapshot::requested(&input, ToolStatus::Done);
            assert_eq!(card.action_kind(), expected, "{command}");
            assert_eq!(card.action_verb(), "Ran");
            assert_eq!(card.action_line_arguments(), command);
        }
    }

    #[test]
    fn listings_stay_generic() {
        let listings = [
            "pytest --markers",
            "uv run pytest --fixtures",
            "pytest --funcargs",
            "pytest --fixtures-per-test",
            "pytest --setup-only",
            "pytest --setup-plan",
            "pytest --collectonly",
            "pytest --setupplan",
            "pytest --setuponly",
            "cargo test -- --list",
            "cargo test -- --help",
            "npx playwright test --list",
            "npm run test:browser -- --list",
            "uv run ruff check --show-files",
            "ruff check --show-settings .",
        ];
        let mislabeled = listings
            .into_iter()
            .filter(|command| summarize_command(command).is_some())
            .collect::<Vec<_>>();
        assert!(mislabeled.is_empty(), "{mislabeled:?}");
    }

    #[test]
    fn background_preserves_literal_start() {
        for (command, expected) in [
            ("cd /repo && npm run dev", "npm run dev"),
            ("start cd /repo && echo ok", "start cd /repo && echo ok"),
        ] {
            let input = ToolCallInput {
                call_id: "start".into(),
                name: "bash".into(),
                arguments: serde_json::json!({"operation":"start", "command":command}),
                detail_source: ToolDetailSource::None,
            };
            let mut card = ToolCardSnapshot::requested(&input, ToolStatus::Done);
            card.display_base = Some("/repo".into());
            assert_eq!(card.action_verb(), "Started");
            assert_eq!(card.action_line_arguments(), expected);
        }
    }

    #[test]
    fn clipped_commands_stay_generic() {
        let arguments =
            serde_json::json!({"command": format!("pytest {} && deploy", "x".repeat(300))});
        let input = ToolCallInput {
            call_id: "long".into(),
            name: "bash".into(),
            arguments: bounded_tool_arguments("bash", &arguments),
            detail_source: ToolDetailSource::None,
        };
        let card = ToolCardSnapshot::requested(&input, ToolStatus::Done);
        assert_eq!(card.action_kind(), ActionKind::Command);
        assert_eq!(card.display_arguments(), card.action_arguments);
    }

    #[test]
    fn starts_preserve_execution_state() {
        let mut input = ToolCallInput {
            call_id: "start".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"operation":"start", "command":"cargo test", "cwd":"site"}),
            detail_source: ToolDetailSource::None,
        };
        for (status, verb) in [
            (ToolStatus::Running, "Starting"),
            (ToolStatus::Done, "Started"),
            (ToolStatus::AwaitingApproval, "Start"),
            (ToolStatus::Denied, "Start"),
            (ToolStatus::Cancelled, "Start"),
            (ToolStatus::Error, "Start failed:"),
        ] {
            let card = ToolCardSnapshot::requested(&input, status);
            assert_eq!(card.action_kind(), ActionKind::Start);
            assert_eq!(card.action_verb(), verb);
            assert_eq!(card.action_line_arguments(), "(cwd: site) cargo test");
        }
        input.arguments = serde_json::json!({"command":"start cargo test"});
        let card = ToolCardSnapshot::requested(&input, ToolStatus::Done);
        assert_eq!(card.action_verb(), "Ran");
        assert_eq!(card.action_line_arguments(), "start cargo test");
    }

    #[test]
    fn failed_writes_never_claim_creation() {
        let mut failed = result("denied");
        failed.name = "write".into();
        failed.created = true;
        failed.is_error = true;
        let card = ToolCardSnapshot::result_without_request(&failed);
        assert_eq!(card.action_verb(), "Write failed:");
        assert_eq!(card.action_kind(), ActionKind::Write);
    }

    #[test]
    fn command_summaries_only_label_known_invocations() {
        assert_eq!(
            summarize_command("cd site && npm test && npm run check")
                .unwrap()
                .label(),
            "npm test · npm run check"
        );
        for command in [
            "cd site && npm run test:browser",
            "npx playwright test --project=chromium",
        ] {
            assert_eq!(summarize_command(command).unwrap().label(), "Browser tests");
        }
        assert_eq!(
            summarize_command("cd /project && uv run pytest -q")
                .unwrap()
                .label(),
            "Python tests"
        );
        assert_eq!(
            summarize_command("uv run ruff check . && uv run mypy")
                .unwrap()
                .label(),
            "Python quality checks"
        );
        for command in [
            "echo pytest",
            "cargo test && rm -rf cache",
            "pytest; deploy",
            "start cargo test",
            "npm run deploy",
            "npm test && npm run deploy",
        ] {
            assert!(summarize_command(command).is_none());
        }
    }

    #[test]
    fn built_in_labels_describe_the_subject_without_claiming_an_effect() {
        use serde_json::json;
        for (name, args, expected) in [
            ("tool_search", json!({"query":"  "}), "Listed tools"),
            (
                "tool_search",
                json!({"query":"issue lookup","limit":8}),
                "Searched tools for “issue lookup”",
            ),
            ("mcp_search", json!({"query":""}), "Listed MCP servers"),
            (
                "mcp_search",
                json!({"query":"linear"}),
                "Searched MCP tools for “linear”",
            ),
            (
                "tool_describe",
                json!({"name":"read","schema_path":"/input_schema"}),
                "Read tool schema for read",
            ),
            (
                "mcp_describe",
                json!({"name":"mcp__linear__get_issue"}),
                "Read MCP tool description for mcp__linear__get_issue",
            ),
            ("list_mcp_servers", json!({}), "Listed saved MCP servers"),
            (
                "propose_mcp_server",
                json!({"name":"docs","url":"https://example.org"}),
                "Proposed adding MCP server docs",
            ),
            (
                "propose_mcp_server",
                json!({"name":"docs","replace":true}),
                "Proposed replacing MCP server docs",
            ),
            (
                "propose_mcp_server_change",
                json!({"name":"linear","action":"disable"}),
                "Proposed disabling MCP server linear",
            ),
            (
                "propose_mcp_server_change",
                json!({"name":"docs","action":"remove"}),
                "Proposed removing MCP server docs",
            ),
            (
                "propose_mcp_server_change",
                json!({"action":"disable"}),
                "Proposed MCP server change",
            ),
            (
                "skill",
                json!({"name":"wisp-development"}),
                "Loaded skill wisp-development",
            ),
            (
                "skill",
                json!({"name":"wisp-development","resource":"references/verification.md"}),
                "Read skill resource wisp-development / references/verification.md",
            ),
            (
                "read_output",
                json!({"output_id":"out-7a91"}),
                "Read saved output out-7a91",
            ),
            (
                "read_output",
                json!({"output_id":"out-7a91","offset":41,"limit":20}),
                "Requested lines 41–60 of saved output out-7a91",
            ),
            (
                "read_output",
                json!({"output_id":"out","character_limit":3}),
                "Requested characters 0–2 of saved output out",
            ),
            (
                "read_output",
                json!({"output_id":"out","character_limit":3,"offset":2}),
                "Read saved output out",
            ),
            (
                "read_output",
                json!({"output_id":"out","limit":3,"offset":u64::MAX}),
                "Read saved output out",
            ),
            (
                "tool_describe",
                json!({"name":"\u{202e}read\npage\u{1b}"}),
                "Read tool schema for read page",
            ),
        ] {
            for arguments in [args.clone(), bounded_tool_arguments(name, &args)] {
                let card = ToolCardSnapshot::requested(
                    &ToolCallInput {
                        call_id: "call".into(),
                        name: name.into(),
                        arguments,
                        detail_source: ToolDetailSource::None,
                    },
                    ToolStatus::Done,
                );
                assert_eq!(
                    format!("{} {}", card.action_verb(), card.action_line_arguments()),
                    expected
                );
            }
        }
    }

    #[test]
    fn browser_action_labels_use_subjects_not_options_or_typed_text() {
        use serde_json::json;
        for (name, args, expected) in [
            (
                "browser_navigate",
                json!({"url":"https://example.org", "window":true}),
                "Opened https://example.org in the browser window",
            ),
            (
                "browser_navigate",
                json!({"window":false}),
                "Opened browser pane",
            ),
            (
                "browser_read",
                json!({"max_chars":500}),
                "Read browser page",
            ),
            (
                "browser_screenshot",
                json!({}),
                "Captured browser screenshot",
            ),
            ("browser_click", json!({"x":2,"y":5}), "Clicked (2, 5)"),
            (
                "browser_type",
                json!({"ref":"e2", "text":"private"}),
                "Typed into e2",
            ),
            (
                "browser_type",
                json!({"text":"private"}),
                "Typed into focused element",
            ),
            (
                "browser_type",
                json!({"selector":"#a\u{202e}\ninput", "text":"private"}),
                "Typed into #a input",
            ),
        ] {
            for arguments in [args.clone(), bounded_tool_arguments(name, &args)] {
                let card = ToolCardSnapshot::requested(
                    &ToolCallInput {
                        call_id: "call".into(),
                        name: name.into(),
                        arguments,
                        detail_source: ToolDetailSource::None,
                    },
                    ToolStatus::Done,
                );
                assert_eq!(
                    format!("{} {}", card.action_verb(), card.action_line_arguments()),
                    expected
                );
                if name == "browser_type" {
                    assert!(card.action_arguments.contains("text=private"));
                }
            }
        }
    }

    #[test]
    fn mcp_subjects_hide_options_but_keep_original_bounded_arguments() {
        for arguments in [
            serde_json::json!({"query": "astro", "limit": 100}),
            bounded_tool_arguments(
                "mcp__tracker__list_issues",
                &serde_json::json!({"query": "astro", "limit": 100}),
            ),
        ] {
            let card = ToolCardSnapshot::requested(
                &ToolCallInput {
                    call_id: "search".into(),
                    name: "mcp__tracker__list_issues".into(),
                    arguments,
                    detail_source: ToolDetailSource::None,
                },
                ToolStatus::Requested,
            );
            assert_eq!(card.display_arguments(), "astro");
            assert_eq!(card.action_arguments, "limit=100 query=astro");
        }
        let input = ToolCallInput {
            call_id: "custom".into(),
            name: "mcp__custom__action".into(),
            arguments: serde_json::json!({"unknown": true}),
            detail_source: ToolDetailSource::None,
        };
        let card = ToolCardSnapshot::requested(&input, ToolStatus::Requested);
        assert_eq!(card.display_arguments(), "unknown=true");
    }

    #[test]
    fn mcp_action_labels_cover_common_operations_and_keep_exact_fallback() {
        use serde_json::json;
        for (name, args, expected, group_target) in [
            (
                "mcp__linear__list_issues",
                json!({"query": "visual refresh", "limit": 20}),
                "Searched Linear issues for “visual refresh”",
                "Linear issues",
            ),
            (
                "mcp__linear__list_issues",
                json!({"limit": 20}),
                "Listed Linear issues",
                "Linear issues",
            ),
            (
                "mcp__linear__list_issues",
                json!({"query": "   "}),
                "Listed Linear issues",
                "Linear issues",
            ),
            (
                "mcp__linear__get_issue",
                json!({"id": "HY-489", "includeRelations": true}),
                "Read Linear issue HY-489",
                "Linear issue",
            ),
            (
                "mcp__linear__get_issue",
                json!({}),
                "Read Linear issue",
                "Linear issue",
            ),
            (
                "mcp__linear__list_projects",
                json!({"query": "wisp"}),
                "Searched Linear projects for “wisp”",
                "Linear projects",
            ),
            (
                "mcp__linear__list_projects",
                json!({}),
                "Listed Linear projects",
                "Linear projects",
            ),
            (
                "mcp__linear__get_project",
                json!({"id": "P-HY-2"}),
                "Read Linear project P-HY-2",
                "Linear project",
            ),
            (
                "mcp__linear__list_comments",
                json!({"issueId": "HY-489"}),
                "Listed comments on Linear issue HY-489",
                "Linear comments",
            ),
            (
                "mcp__linear__list_documents",
                json!({"query": "protocol"}),
                "Searched Linear documents for “protocol”",
                "Linear documents",
            ),
            (
                "mcp__linear__get_document",
                json!({"id": "doc-1"}),
                "Read Linear document doc-1",
                "Linear document",
            ),
            (
                "mcp__linear__search_documentation",
                json!({"query": "webhooks"}),
                "Searched Linear docs for “webhooks”",
                "Linear docs",
            ),
            (
                "mcp__exa__web_search_exa",
                json!({"query": "ratatui 0.30"}),
                "Searched the web via Exa for “ratatui 0.30”",
                "the web via Exa",
            ),
            (
                "mcp__exa__web_search_exa",
                json!({}),
                "Searched the web via Exa",
                "the web via Exa",
            ),
            (
                "mcp__exa__web_fetch_exa",
                json!({"url": "https://example.org/post"}),
                "Read https://example.org/post via Exa",
                "web page via Exa",
            ),
            (
                "mcp__exa__crawling_exa",
                json!({"urls": ["https://example.org/a"]}),
                "Read https://example.org/a via Exa",
                "web page via Exa",
            ),
            (
                "mcp__openaiDeveloperDocs__search_openai_docs",
                json!({"query": "responses api"}),
                "Searched OpenAI docs for “responses api”",
                "OpenAI docs",
            ),
            (
                "mcp__openai-docs__fetch_openai_doc",
                json!({"url": "https://platform.openai.com/docs/guides/responses"}),
                "Read OpenAI doc https://platform.openai.com/docs/guides/responses",
                "OpenAI doc",
            ),
            (
                "mcp__playwright__browser_navigate",
                json!({"url": "https://example.org"}),
                "Opened https://example.org in Playwright",
                "Playwright browser",
            ),
            (
                "mcp__playwright__browser_snapshot",
                json!({}),
                "Read Playwright page snapshot",
                "Playwright page snapshot",
            ),
            (
                "mcp__playwright__browser_take_screenshot",
                json!({"type": "png"}),
                "Captured Playwright screenshot",
                "Playwright screenshot",
            ),
            (
                "mcp__playwright__browser_click",
                json!({"element": "Submit button", "ref": "e12"}),
                "Clicked Submit button in Playwright",
                "Playwright page",
            ),
            (
                "mcp__playwright__browser_type",
                json!({"ref": "e3", "text": "secret"}),
                "Typed into e3 in Playwright",
                "Playwright page",
            ),
            (
                "mcp__playwright__browser_console_messages",
                json!({}),
                "Read Playwright console messages",
                "Playwright console messages",
            ),
            (
                "mcp__playwright__browser_network_requests",
                json!({}),
                "Read Playwright network requests",
                "Playwright network requests",
            ),
        ] {
            for arguments in [args.clone(), bounded_tool_arguments(name, &args)] {
                let card = ToolCardSnapshot::requested(
                    &ToolCallInput {
                        call_id: "call".into(),
                        name: name.into(),
                        arguments,
                        detail_source: ToolDetailSource::None,
                    },
                    ToolStatus::Done,
                );
                assert!(card.has_friendly_action_label(), "{name}");
                assert_eq!(card.mcp_group_label(), Some(group_target), "{name}");
                assert_eq!(
                    format!("{} {}", card.action_verb(), card.action_line_arguments()),
                    expected,
                    "{name}"
                );
                assert!(card.action().starts_with("MCP      "), "{name}");
            }
        }

        // Playwright typed secret stays out of the friendly subject while preserved in detail.
        let pw_type = ToolCardSnapshot::requested(
            &ToolCallInput {
                call_id: "pw".into(),
                name: "mcp__playwright__browser_type".into(),
                arguments: json!({"ref": "e3", "text": "secret"}),
                detail_source: ToolDetailSource::None,
            },
            ToolStatus::Done,
        );
        assert!(pw_type.action_arguments.contains("text=secret"));

        // Sanitize control and bidi characters in friendly MCP subjects.
        let dirty = ToolCardSnapshot::requested(
            &ToolCallInput {
                call_id: "dirty".into(),
                name: "mcp__linear__list_issues".into(),
                arguments: json!({"query": "\u{202e}visual\nrefresh\u{1b}"}),
                detail_source: ToolDetailSource::None,
            },
            ToolStatus::Done,
        );
        assert_eq!(
            format!("{} {}", dirty.action_verb(), dirty.action_line_arguments()),
            "Searched Linear issues for “visual refresh”"
        );

        // Status transitions use the friendly verb forms.
        for (status, expected_verb) in [
            (ToolStatus::Running, "Reading"),
            (ToolStatus::AwaitingApproval, "Read"),
            (ToolStatus::Denied, "Read"),
            (ToolStatus::Error, "Read failed:"),
        ] {
            let card = ToolCardSnapshot::requested(
                &ToolCallInput {
                    call_id: "state".into(),
                    name: "mcp__linear__get_issue".into(),
                    arguments: json!({"id": "HY-489"}),
                    detail_source: ToolDetailSource::None,
                },
                status,
            );
            assert_eq!(card.action_verb(), expected_verb);
            assert_eq!(card.action_line_arguments(), "Linear issue HY-489");
        }

        // Ambiguous save_*, unknown tools/servers, unsupported shapes, and omitted keys keep the exact fallback.
        for (name, args, expected_verb, expected_target, expected_args) in [
            (
                "mcp__linear__save_issue",
                json!({"id": "HY-489", "title": "Fix"}),
                "Called",
                "linear/save_issue",
                "HY-489",
            ),
            (
                "mcp__linear__save_comment",
                json!({"issueId": "HY-489", "body": "Done"}),
                "Called",
                "linear/save_comment",
                "HY-489",
            ),
            (
                "mcp__playwright__browser_evaluate",
                json!({"function": "() => 1"}),
                "Called",
                "playwright/browser_evaluate",
                "function=() => 1",
            ),
            (
                "mcp__custom__lookup",
                json!({"query": "test"}),
                "Called",
                "custom/lookup",
                "test",
            ),
            (
                "mcp__linear__list_issues",
                json!({"query": 123}),
                "Called",
                "linear/list_issues",
                "123",
            ),
            (
                "mcp__linear__get_issue",
                json!({"id": 42}),
                "Called",
                "linear/get_issue",
                "42",
            ),
            (
                "mcp__linear__list_issues",
                json!({"query": ["astro"]}),
                "Called",
                "linear/list_issues",
                "query=[1 items]",
            ),
            (
                "mcp__linear__list_issues",
                json!({"query": {"bad": 1}}),
                "Called",
                "linear/list_issues",
                "query={1 fields}",
            ),
            (
                "mcp__exa__crawling_exa",
                json!({"urls": [123]}),
                "Called",
                "exa/crawling_exa",
                "urls=[1 items]",
            ),
        ] {
            for arguments in [args.clone(), bounded_tool_arguments(name, &args)] {
                let card = ToolCardSnapshot::requested(
                    &ToolCallInput {
                        call_id: "fallback".into(),
                        name: name.into(),
                        arguments,
                        detail_source: ToolDetailSource::None,
                    },
                    ToolStatus::Done,
                );
                assert!(!card.has_friendly_action_label(), "{name}");
                assert_eq!(card.mcp_group_label(), None, "{name}");
                assert_eq!(card.action_verb(), expected_verb, "{name}");
                assert_eq!(
                    card.mcp_target().as_deref(),
                    Some(expected_target),
                    "{name}"
                );
                assert_eq!(card.action_line_arguments(), expected_args, "{name}");
            }
        }

        // Bounded arguments that clipped away `query` do not claim an unfiltered list.
        let clipped = bounded_tool_arguments(
            "mcp__linear__list_issues",
            &json!({
                "a": 1, "b": 2, "c": 3, "d": 4, "e": 5, "f": 6, "g": 7, "h": 8,
                "query": "visual refresh"
            }),
        );
        let clipped_card = ToolCardSnapshot::requested(
            &ToolCallInput {
                call_id: "clipped".into(),
                name: "mcp__linear__list_issues".into(),
                arguments: clipped,
                detail_source: ToolDetailSource::None,
            },
            ToolStatus::Done,
        );
        assert!(!clipped_card.has_friendly_action_label());
        assert_eq!(clipped_card.action_verb(), "Called");

        // Primary key match succeeds even when a secondary key was clipped or non-string.
        let primary_over_omitted = bounded_tool_arguments(
            "mcp__playwright__browser_click",
            &json!({
                "a": 1, "b": 2, "c": 3, "d": 4, "e": 5,
                "element": "Submit button",
                "f": 6, "g": 7, "h": 8,
                "ref": 123
            }),
        );
        let click_card = ToolCardSnapshot::requested(
            &ToolCallInput {
                call_id: "click-primary".into(),
                name: "mcp__playwright__browser_click".into(),
                arguments: primary_over_omitted,
                detail_source: ToolDetailSource::None,
            },
            ToolStatus::Done,
        );
        assert!(click_card.has_friendly_action_label());
        assert_eq!(
            format!(
                "{} {}",
                click_card.action_verb(),
                click_card.action_line_arguments()
            ),
            "Clicked Submit button in Playwright"
        );

        // Missing request / unavailable arguments keep the exact fallback.
        let mut missing_request_result = result("ok");
        missing_request_result.call_id = "missing-req".into();
        missing_request_result.name = "mcp__linear__list_issues".into();
        let no_req = ToolCardSnapshot::result_without_request(&missing_request_result);
        assert!(!no_req.arguments_available);
        assert!(!no_req.has_friendly_action_label());
        assert_eq!(no_req.action_verb(), "Called");
    }

    #[test]
    fn command_summaries_do_not_hide_shell_separators_or_clipped_suffixes() {
        for command in [
            "pytest & deploy".to_owned(),
            "pytest\ndeploy".into(),
            "pytest && deploy".into(),
            format!("pytest {} ; deploy", "x".repeat(300)),
        ] {
            let input = ToolCallInput {
                call_id: "test".into(),
                name: "bash".into(),
                arguments: serde_json::json!({"command": command}),
                detail_source: ToolDetailSource::None,
            };
            let card = ToolCardSnapshot::requested(&input, ToolStatus::Requested);
            assert_eq!(card.display_arguments(), card.action_arguments);
            assert!(card.command_summary.is_none());
        }
    }

    #[test]
    fn historical_merges_keep_known_process_task_labels() {
        let older = ProcessCardSnapshot::new("process-1".into());
        let mut live = older.clone();
        live.task_label = Some("Python tests".into());
        live.launch_kind = Some(ActionKind::Test);
        live.prepend_historical_older(&older);
        assert_eq!(live.task_label.as_deref(), Some("Python tests"));
        live.merge_historical_newer(&older);
        assert_eq!(live.task_label.as_deref(), Some("Python tests"));
        assert_eq!(live.launch_kind, Some(ActionKind::Test));
    }

    fn result(output: &str) -> ToolResultInput {
        ToolResultInput {
            nested: Default::default(),
            call_id: "call-1".into(),
            name: "read".into(),
            output: output.into(),
            output_tail: None,
            output_source_bytes: output.len() as u64,
            output_source_lines: logical_line_count(output),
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
    fn card_labels_stay_short() {
        let mut transcript = crate::transcript::Transcript::default();
        let call = |name: &str| ToolCallInput {
            call_id: name.into(),
            name: name.into(),
            arguments: serde_json::json!({}),
            detail_source: ToolDetailSource::None,
        };
        for (name, label) in [("bash", "Bash"), ("grep", "Search"), ("find", "Search")] {
            let id = transcript.observe_tool_call(call(name));
            let card = transcript.entry(id).unwrap().tool_card().unwrap();
            assert_eq!(card.action_label(), label);
            assert_eq!(card.chip_label().len(), CHIP_LABEL_CHARS);
            assert_eq!(card.status_note(), None);
        }
        let long = "extension_".repeat(5);
        let id = transcript.observe_approval_requested(call(&long));
        let card = transcript.entry(id).unwrap().tool_card().unwrap();
        assert_eq!(card.action_label().chars().count(), TOOL_LABEL_MAX_CHARS);
        assert_eq!(card.status_note(), Some("awaiting approval"));
    }

    #[test]
    fn proxied_arguments_need_matching_target() {
        let inner = serde_json::json!({"issue_id": 412});
        let proxied = serde_json::json!({"name": "mcp__devhub__get_issue", "arguments": inner});
        assert_eq!(
            proxied_arguments("mcp_call", &proxied, "mcp__devhub__get_issue"),
            Some(&inner)
        );
        for (name, arguments, target) in [
            ("mcp_search", proxied.clone(), "mcp__devhub__get_issue"),
            ("mcp_call", proxied.clone(), "mcp__devhub__close_issue"),
            (
                "mcp_call",
                serde_json::json!({"name": "mcp__devhub__get_issue"}),
                "mcp__devhub__get_issue",
            ),
            (
                "mcp_call",
                serde_json::json!({"name": "mcp__devhub__get_issue", "arguments": "412"}),
                "mcp__devhub__get_issue",
            ),
        ] {
            assert_eq!(proxied_arguments(name, &arguments, target), None);
        }
    }

    #[test]
    fn mcp_chip_names_its_target() {
        let mut transcript = crate::transcript::Transcript::default();
        let id = transcript.observe_tool_call(ToolCallInput {
            call_id: "mcp".into(),
            name: "mcp__github__create_pull_request".into(),
            arguments: serde_json::json!({"title": "Fix"}),
            detail_source: ToolDetailSource::None,
        });
        let card = transcript.entry(id).unwrap().tool_card().unwrap();
        assert_eq!(card.action_label(), "MCP");
        assert_eq!(
            card.action(),
            "MCP      github/create_pull_request  title=Fix"
        );
    }

    #[test]
    fn argument_formatting_never_retains_write_or_edit_payloads() {
        let huge = "secret".repeat(100_000);
        let write = serde_json::json!({"path": "/tmp/file", "content": huge});
        let edit = serde_json::json!({
            "path": "/tmp/file",
            "edits": [{"oldText": huge, "newText": huge}]
        });

        assert_eq!(format_tool_arguments("write", &write), "/tmp/file");
        assert_eq!(format_tool_arguments("edit", &edit), "/tmp/file");
        assert!(format_tool_arguments("extension", &edit).len() <= GENERIC_ACTION_MAX_CHARS + 3);
    }

    #[test]
    fn bounded_text_respects_utf8_byte_and_line_limits() {
        let source = format!("{}\n{}", "界".repeat(1_000), "tail\n".repeat(20));
        let head = BoundedText::head(&source, 101, 3);
        let tail = BoundedText::tail(&source, 101, 3);

        assert!(head.text.len() <= 101);
        assert!(tail.text.len() <= 101);
        assert!(head.text.is_char_boundary(head.text.len()));
        assert!(tail.text.is_char_boundary(0));
        assert!(logical_line_count(&head.text) <= 3);
        assert!(logical_line_count(&tail.text) <= 3);
        assert_eq!(tail.base_offset, tail.dropped_bytes);

        let exact_lines = "line\n".repeat(TOOL_PREVIEW_MAX_LINES);
        let exact_tail =
            BoundedText::tail(&exact_lines, TOOL_PREVIEW_MAX_BYTES, TOOL_PREVIEW_MAX_LINES);
        assert_eq!(exact_tail.text, exact_lines);
        assert_eq!(exact_tail.base_offset, 0);
        assert_eq!(exact_tail.dropped_bytes, 0);
        assert_eq!(exact_tail.dropped_lines, 0);

        let exact_head =
            BoundedText::head(&exact_lines, TOOL_PREVIEW_MAX_BYTES, TOOL_PREVIEW_MAX_LINES);
        assert_eq!(exact_head.text, exact_lines);
        assert_eq!(exact_head.dropped_bytes, 0);
        assert_eq!(exact_head.dropped_lines, 0);

        let oversized_lines =
            "line 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\nline 8\nline 9\n";
        let oversized_tail = BoundedText::tail(
            oversized_lines,
            TOOL_PREVIEW_MAX_BYTES,
            TOOL_PREVIEW_MAX_LINES,
        );
        assert_eq!(
            oversized_tail.text,
            "line 2\nline 3\nline 4\nline 5\nline 6\nline 7\nline 8\nline 9\n"
        );
        assert_eq!(oversized_tail.dropped_lines, 1);
        assert_eq!(oversized_tail.dropped_bytes, "line 1\n".len() as u64);
    }

    #[test]
    fn out_of_range_integer_metadata_uses_consistent_number_rounding() {
        let first = ToolCallInput {
            call_id: "large-number".into(),
            name: "extension".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::from_str(r#"{"value":18446744073709551616}"#).unwrap(),
        };
        let second = ToolCallInput {
            arguments: serde_json::from_str(r#"{"value":18446744073709551617}"#).unwrap(),
            ..first.clone()
        };
        let mut card = ToolCardSnapshot::requested(&first, ToolStatus::Requested);
        let original_action = card.action_arguments.clone();

        assert!(card.enrich_call(&second));
        assert_eq!(card.status, ToolStatus::Requested);
        assert_eq!(card.action_arguments, original_action);
    }

    #[test]
    fn generic_action_reserves_a_truthful_omission_marker() {
        let arguments = (0..12)
            .map(|index| (format!("key-{index:02}"), Value::String("x".repeat(64))))
            .collect::<Map<_, _>>();
        let bounded = bounded_tool_arguments("extension", &Value::Object(arguments));
        let card = ToolCardSnapshot::requested(
            &ToolCallInput {
                call_id: "omitted".into(),
                name: "extension".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: bounded,
            },
            ToolStatus::Requested,
        );

        assert!(card.action_arguments.ends_with("… +4 fields"));
        assert!(card.action_arguments.chars().count() <= GENERIC_ACTION_MAX_CHARS);
    }

    #[test]
    fn clipped_generic_key_collisions_are_reported_as_omissions() {
        let prefix = "k".repeat(64);
        let arguments = [
            (format!("{prefix}a"), Value::from(1)),
            (format!("{prefix}b"), Value::from(2)),
        ]
        .into_iter()
        .collect::<Map<_, _>>();
        let bounded = bounded_tool_arguments("extension", &Value::Object(arguments));
        let card = ToolCardSnapshot::requested(
            &ToolCallInput {
                call_id: "collision".into(),
                name: "extension".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: bounded,
            },
            ToolStatus::Requested,
        );

        assert!(card.action_arguments.ends_with("… +1 fields"));
    }

    #[test]
    fn tool_cards_are_monotonic_and_results_are_bounded() {
        let input = ToolCallInput {
            call_id: "call-1".into(),
            name: "read".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({"path": "README.md"}),
        };
        let mut card = ToolCardSnapshot::requested(&input, ToolStatus::Requested);
        assert!(card.approval_requested());
        assert!(card.approval_resolved(true, None));
        let mut completed = result(&"line\n".repeat(20_000));
        completed.summary = Some("Read 20,000 lines".into());
        assert!(card.apply_result(&completed));
        assert_eq!(card.status, ToolStatus::Done);
        assert!(card.retained_output.text.len() <= TOOL_OUTPUT_MAX_BYTES);
        assert_eq!(card.detail, "Read 20,000 lines");
        assert!(!card.approval_resolved(false, Some("late")));
    }

    #[test]
    fn tool_previews_count_retained_lines_separately_from_omitted_output() {
        for name in ["read", "bash"] {
            let input = ToolCallInput {
                call_id: "call-1".into(),
                name: name.into(),
                detail_source: ToolDetailSource::None,
                arguments: serde_json::json!({}),
            };
            let mut card = ToolCardSnapshot::requested(&input, ToolStatus::Requested);
            let mut completed = result(&"界\r\n".repeat(TOOL_PREVIEW_MAX_LINES));
            completed.name = name.into();
            completed.output_source_lines += 12;
            assert!(card.apply_result(&completed));
            assert_eq!(card.detail, "界\n".repeat(TOOL_PREVIEW_MAX_LINES));
            assert_eq!(card.retained_output.dropped_lines, 12);
            assert_eq!(
                card.retained_output.source_lines,
                TOOL_PREVIEW_MAX_LINES as u64 + 12
            );
        }
    }

    #[test]
    fn newline_normalization_does_not_report_phantom_omitted_bytes() {
        let input = ToolCallInput {
            call_id: "call-1".into(),
            name: "read".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({}),
        };
        let mut card = ToolCardSnapshot::requested(&input, ToolStatus::Requested);
        let mut completed = result("one\r\ntwo\rthree");
        completed.output_source_bytes = completed.output.len() as u64;

        assert!(card.apply_result(&completed));
        assert_eq!(card.retained_output.text, "one\ntwo\nthree");
        assert_eq!(card.retained_output.source_bytes, 13);
        assert_eq!(card.retained_output.dropped_bytes, 0);
    }

    #[test]
    fn delayed_approval_request_does_not_regress_running_state() {
        let input = ToolCallInput {
            call_id: "call-1".into(),
            name: "read".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({}),
        };
        let mut card = ToolCardSnapshot::requested(&input, ToolStatus::Requested);
        assert!(card.approval_requested());
        assert!(card.approval_resolved(true, None));

        assert!(!card.approval_requested());
        assert!(!card.approval_resolved(false, Some("late duplicate")));
        assert_eq!(card.status, ToolStatus::Running);
    }

    #[test]
    fn denial_is_not_overwritten_by_the_synthetic_result() {
        let input = ToolCallInput {
            call_id: "call-1".into(),
            name: "read".into(),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            arguments: serde_json::json!({}),
        };
        let mut card = ToolCardSnapshot::requested(&input, ToolStatus::AwaitingApproval);
        assert!(card.approval_resolved(false, Some("policy")));
        assert!(!card.apply_result(&result("denied")));
        assert_eq!(card.status, ToolStatus::Denied);
        assert_eq!(card.detail, "policy");
    }

    #[test]
    fn process_calls_are_identified_only_from_poll_or_cancel_arguments() {
        let whitespace = bounded_tool_arguments(
            "bash",
            &serde_json::json!({"operation": "poll", "process_id": "   "}),
        );
        assert!(process_call_identity("bash", &whitespace).is_none());

        let oversized_multibyte_blank = bounded_tool_arguments(
            "bash",
            &serde_json::json!({
                "operation": "poll",
                "process_id": "\u{3000}".repeat(1_500),
            }),
        );
        assert!(process_call_identity("bash", &oversized_multibyte_blank).is_none());

        let control_separator = bounded_tool_arguments(
            "bash",
            &serde_json::json!({
                "operation": "poll",
                "process_id": "\u{001c}\u{001d}\u{001e}\u{001f}",
            }),
        );
        assert!(process_call_identity("bash", &control_separator).is_some());

        assert_eq!(
            process_call_identity(
                "bash",
                &serde_json::json!({"operation": "poll", "process_id": "abc"})
            ),
            Some(ProcessCallIdentity {
                process_id: "abc".into(),
                operation: ProcessOperation::Poll,
            })
        );
        assert!(
            process_call_identity("bash", &serde_json::json!({"operation": "start"})).is_none()
        );
        assert!(process_call_identity("read", &serde_json::json!({"process_id": "abc"})).is_none());
    }

    #[test]
    fn process_errors_and_recovery_are_retained_alongside_stream_output() {
        let mut card = ProcessCardSnapshot::new("process-1".into());
        card.begin(ProcessOperation::Poll, 0);
        let mut failed = result("generated failure envelope");
        failed.name = "bash".into();
        failed.process_id = Some("process-1".into());
        failed.process_state = Some("failed".into());
        failed.process_error = Some("cleanup failed after reading output".into());
        failed.recovery_hint = Some("restart the command".into());
        failed.stdout = Some("buffered stdout".into());

        card.observe(ProcessOperation::Poll, &failed, 0);

        assert!(card.retained_output.text.contains("buffered stdout"));
        assert!(card.retained_output.text.contains("cleanup failed"));
        assert!(card.retained_output.text.contains("restart the command"));
        assert!(
            !card
                .retained_output
                .text
                .contains("generated failure envelope")
        );
    }

    #[test]
    fn silent_structured_polls_do_not_retain_generated_status_envelopes() {
        let mut card = ProcessCardSnapshot::new("process-1".into());
        for sequence in 0..600 {
            card.begin(ProcessOperation::Poll, sequence);
            let mut silent = result("Process process-1 is still running");
            silent.name = "bash".into();
            silent.process_id = Some("process-1".into());
            silent.process_state = Some("running".into());
            card.observe(ProcessOperation::Poll, &silent, sequence);
        }

        assert!(card.retained_output.text.is_empty());
        assert_eq!(card.retained_output.source_bytes, 0);
        assert_eq!(card.retained_output.source_lines, 0);
    }

    #[test]
    fn process_fallback_output_accounts_for_projection_omissions() {
        let mut card = ProcessCardSnapshot::new("process".into());
        assert!(card.begin(ProcessOperation::Poll, 1));
        let mut input = result("retained head");
        input.name = "bash".into();
        input.output_tail = Some("retained tail".into());
        input.output_source_bytes = 100;

        assert!(card.observe(ProcessOperation::Poll, &input, 1));
        assert_eq!(card.backend_dropped_bytes, 87);
        assert_eq!(card.retained_output.text, "retained tail");
    }

    #[test]
    fn process_lifecycle_coalesces_output_with_a_bounded_tail() {
        let mut card = ProcessCardSnapshot::new("process-1".into());
        card.begin(ProcessOperation::Poll, 0);
        let mut first = result("");
        first.name = "bash".into();
        first.process_id = Some("process-1".into());
        first.process_state = Some("running".into());
        first.stdout = Some("first".into());
        card.observe(ProcessOperation::Poll, &first, 0);
        assert_eq!(card.display_state, ProcessDisplayState::Running);
        assert!(card.retained_output.text.contains("stdout:\nfirst"));

        card.begin(ProcessOperation::Poll, 1);
        let mut second = first.clone();
        second.stdout = Some("x\n".repeat(100_000));
        second.process_state = Some("completed".into());
        card.observe(ProcessOperation::Poll, &second, 1);

        assert_eq!(card.display_state, ProcessDisplayState::Completed);
        assert_eq!(card.call_count, 2);
        assert_eq!(card.poll_count, 2);
        assert!(card.retained_output.text.len() <= TOOL_OUTPUT_MAX_BYTES);
        assert!(logical_line_count(&card.retained_output.text) <= TOOL_OUTPUT_MAX_LINES as u64);
        assert!(card.retained_output.base_offset > 0);
    }

    #[test]
    fn process_stream_labels_reappear_after_tail_eviction_and_blank_chunks_are_visible() {
        let mut card = ProcessCardSnapshot::new("process-1".into());
        card.append_stream("stdout:", &"x".repeat(TOOL_OUTPUT_MAX_BYTES + 100));
        assert!(!card.retained_output.text.contains("stdout:"));
        assert_eq!(card.last_stream_label, None);

        card.append_stream("stdout:", "next");
        assert!(card.retained_output.text.contains("stdout:\nnext"));
        card.append_stream("stderr:", "\n\n");
        assert!(card.retained_output.text.contains("stderr:"));
    }

    #[test]
    fn merged_process_output_counts_inserted_blank_lines() {
        let mut older = ProcessCardSnapshot::new("process-1".into());
        older.append_unlabelled("\n\n");
        let mut newer = ProcessCardSnapshot::new("process-1".into());
        newer.append_unlabelled("next");

        older.merge_historical_newer(&newer);

        assert_eq!(older.retained_output.text, "\n\nnext");
        assert_eq!(older.retained_output.source_lines, 3);
        assert_eq!(older.retained_output.dropped_lines, 0);
    }

    #[test]
    fn bounded_identity_namespaces_raw_and_hashed_values() {
        let long = "x".repeat(IDENTITY_MAX_BYTES + 1);
        let hashed = bounded_identity(&long);
        let raw_lookalike = bounded_identity(&hashed);

        assert!(hashed.starts_with("h:"));
        assert!(raw_lookalike.starts_with('r'));
        assert_ne!(hashed, raw_lookalike);
        assert_eq!(identity_for_display(&bounded_identity("call-1")), "call-1");
    }

    #[test]
    fn completed_process_with_failed_exit_is_terminal_failure() {
        let mut card = ProcessCardSnapshot::new("process-1".into());
        card.begin(ProcessOperation::Poll, 0);
        let mut failed = result("failed");
        failed.name = "bash".into();
        failed.exit_code = Some(2);
        failed.process_id = Some("process-1".into());
        failed.process_state = Some("completed".into());

        assert!(card.observe(ProcessOperation::Poll, &failed, 0));
        assert_eq!(card.display_state, ProcessDisplayState::Failed);
        assert!(card.display_state.terminal());
        assert_eq!(card.exit_code, Some(2));
    }

    #[test]
    fn managed_notes_survive_a_repeat_poll() {
        let mut card = ProcessCardSnapshot::new("process-1".into());
        card.begin(ProcessOperation::Poll, 0);
        let mut input = result("output");
        input.name = "bash".into();
        input.exit_code = Some(1);
        input.process_id = Some("process-1".into());
        input.process_state = Some("completed".into());
        input.summary = Some("Environment".into());
        card.observe(ProcessOperation::Poll, &input, 0);
        assert_eq!(card.status_note(), Some("environment"));
        input.summary = None;
        card.observe(ProcessOperation::Poll, &input, 1);
        assert_eq!(card.status_note(), Some("environment"));
        assert_eq!(card.exit_code, Some(1));
        let mut older = ProcessCardSnapshot::new("process-1".into());
        older.merge_historical_newer(&card);
        assert_eq!(older.status_note(), Some("environment"));
    }

    #[test]
    fn running_process_has_no_exit() {
        let mut card = ProcessCardSnapshot::new("process-1".into());
        card.begin(ProcessOperation::Poll, 0);
        let mut running = result("partial");
        running.name = "bash".into();
        running.exit_code = Some(0);
        running.process_id = Some("process-1".into());
        running.process_state = Some("running".into());

        assert!(card.observe(ProcessOperation::Poll, &running, 0));
        assert_eq!(card.exit_code, None);
    }

    #[test]
    fn failure_notes_use_typed_facts_even_without_an_output_envelope() {
        for (error, code, exit, state, expected) in [
            (true, Some("stale_input"), None, None, "stale input"),
            (
                true,
                Some("invalid_arguments"),
                None,
                None,
                "invalid arguments",
            ),
            (false, None, Some(101), None, "command exited 101"),
            (false, None, Some(124), Some("timed_out"), "timed out"),
        ] {
            let mut card = ToolCardSnapshot::requested(
                &ToolCallInput {
                    call_id: "call-1".into(),
                    name: "read".into(),
                    arguments: serde_json::json!({}),
                    detail_source: ToolDetailSource::None,
                },
                ToolStatus::Requested,
            );
            let mut input = result("diagnostic text never determines the classification");
            input.is_error = error;
            input.failure_code = code.map(str::to_owned);
            input.exit_code = exit;
            input.process_state = state.map(str::to_owned);
            assert!(card.apply_result(&input));
            assert_eq!(card.status_note(), Some(expected));
            assert_eq!(card.status, ToolStatus::Error);
            assert_eq!(
                card.exit_code, None,
                "the output envelope contract is unchanged"
            );
        }
    }

    #[test]
    fn result_status_matches_shared_python_semantics() {
        let mut value = result("ok");
        assert_eq!(tool_result_status(&value), ToolStatus::Done);
        value.exit_code = Some(2);
        assert_eq!(tool_result_status(&value), ToolStatus::Error);
        value.exit_code = None;
        value.process_state = Some("cancelled".into());
        assert_eq!(tool_result_status(&value), ToolStatus::Cancelled);
    }

    #[test]
    fn skill_call_captures_loaded_skill_name() {
        let direct = ToolCardSnapshot::requested(
            &ToolCallInput {
                call_id: "call-1".into(),
                name: "skill".into(),
                arguments: serde_json::json!({"name": "quality-gates"}),
                detail_source: ToolDetailSource::None,
            },
            ToolStatus::Requested,
        );
        assert_eq!(direct.loaded_skill.as_deref(), Some("quality-gates"));

        let resource = ToolCardSnapshot::requested(
            &ToolCallInput {
                call_id: "call-2".into(),
                name: "skill".into(),
                arguments: serde_json::json!({"name": "quality-gates", "resource": "CHECKLIST.md"}),
                detail_source: ToolDetailSource::None,
            },
            ToolStatus::Requested,
        );
        assert_eq!(resource.loaded_skill.as_deref(), Some("quality-gates"));

        let empty = ToolCardSnapshot::requested(
            &ToolCallInput {
                call_id: "call-3".into(),
                name: "skill".into(),
                arguments: serde_json::json!({"name": "   "}),
                detail_source: ToolDetailSource::None,
            },
            ToolStatus::Requested,
        );
        assert_eq!(empty.loaded_skill, None);

        let non_skill = ToolCardSnapshot::requested(
            &ToolCallInput {
                call_id: "call-4".into(),
                name: "read".into(),
                arguments: serde_json::json!({"name": "quality-gates"}),
                detail_source: ToolDetailSource::None,
            },
            ToolStatus::Requested,
        );
        assert_eq!(non_skill.loaded_skill, None);

        let wrapped = ToolCardSnapshot::requested(
            &ToolCallInput {
                call_id: "call-5".into(),
                name: "skill".into(),
                arguments: bounded_tool_arguments(
                    "skill",
                    &serde_json::json!({"name": "  quality-gates  "}),
                ),
                detail_source: ToolDetailSource::None,
            },
            ToolStatus::Requested,
        );
        assert_eq!(wrapped.loaded_skill.as_deref(), Some("quality-gates"));

        let wrapped_non_string = ToolCardSnapshot::requested(
            &ToolCallInput {
                call_id: "call-6".into(),
                name: "skill".into(),
                arguments: bounded_tool_arguments("skill", &serde_json::json!({"name": 42})),
                detail_source: ToolDetailSource::None,
            },
            ToolStatus::Requested,
        );
        assert_eq!(wrapped_non_string.loaded_skill, None);
    }

    #[test]
    fn ty_check_venv_and_uv_no_sync_classify_and_supersede_by_scope() {
        let card_for = |command: &str, exit: i64| {
            let mut card = ToolCardSnapshot::requested(
                &ToolCallInput {
                    call_id: command.into(),
                    name: "bash".into(),
                    arguments: serde_json::json!({"command": command}),
                    detail_source: ToolDetailSource::None,
                },
                ToolStatus::Running,
            );
            let mut res = result(&format!("Command exited with code {exit}"));
            res.call_id = command.into();
            res.name = "bash".into();
            res.exit_code = Some(exit);
            res.output_has_exit_status = true;
            card.apply_result(&res);
            card
        };

        let ty_data = card_for(".venv/bin/ty check src/quantrl_lab/data", 1);
        let ty_src = card_for("uv run --no-sync ty check src", 0);
        let ty_exit_zero = card_for("ty check --exit-zero src", 0);
        let pytest_data = card_for("uv run --no-sync pytest tests/data", 1);
        let pytest_tests = card_for("pytest tests", 0);
        let pytest_bare = card_for("pytest", 0);
        let pytest_extra = card_for("pytest src/test_extra.py", 1);
        let cargo_a = card_for("cargo test a", 1);
        let cargo_b = card_for("cargo test b", 0);
        let cargo_all = card_for("cargo test", 0);
        let script_fail = card_for("python run.py", 1);

        assert_eq!(ty_data.action_kind(), ActionKind::Check);
        assert!(ty_data.is_check_finding());
        assert_eq!(ty_src.action_kind(), ActionKind::Check);
        assert!(ty_exit_zero.command_summary.is_none());
        assert_eq!(pytest_data.action_kind(), ActionKind::Test);
        assert!(pytest_data.is_check_finding());
        assert!(!script_fail.is_check_finding());

        assert!(ty_src.supersedes_check(&ty_data));
        assert!(!ty_data.supersedes_check(&ty_src));
        assert!(pytest_tests.supersedes_check(&pytest_data));
        // Bare `pytest` relies on config defaults (`testpaths`) and must not claim to cover explicit targets.
        assert!(!pytest_bare.supersedes_check(&pytest_extra));
        assert!(cargo_all.supersedes_check(&cargo_a));
        assert!(!cargo_b.supersedes_check(&cargo_a));
        assert!(!pytest_tests.supersedes_check(&ty_data));

        // Filtered, option-mismatched, or subsetted runs never supersede broader runs.
        let pytest_filtered = card_for("pytest -k test_ok tests/data", 0);
        let ruff_src = card_for("ruff check src", 1);
        let ruff_select_all = card_for("ruff check --select=ALL src", 1);
        let ruff_plain_pass = card_for("ruff check src", 0);
        let ruff_ignore = card_for("ruff check --ignore F401 src", 0);
        let fmt_all = card_for("cargo fmt --all --check", 1);
        let fmt_local = card_for("cargo fmt --check", 0);
        let cargo_ws = card_for("cargo test --workspace", 1);
        let cargo_feats = card_for("cargo test --all-features", 0);
        let cargo_special = card_for("cargo test --features special", 1);
        let cargo_ws_feats = card_for("cargo test --workspace --all-features", 0);
        assert!(!pytest_filtered.supersedes_check(&pytest_data));
        assert!(!ruff_ignore.supersedes_check(&ruff_src));
        assert!(!ruff_plain_pass.supersedes_check(&ruff_select_all));
        assert!(!fmt_local.supersedes_check(&fmt_all));
        assert!(!cargo_feats.supersedes_check(&cargo_ws));
        assert!(!cargo_all.supersedes_check(&cargo_special));
        assert!(cargo_ws_feats.supersedes_check(&cargo_ws));

        // Parent traversal or outside-cwd paths never match broader relative scopes.
        let pytest_traversal = card_for("pytest tests/../other_tests", 1);
        let ruff_outside = card_for("ruff check ../other", 1);
        let ruff_dot = card_for("ruff check .", 0);
        assert!(!pytest_tests.supersedes_check(&pytest_traversal));
        assert!(!ruff_dot.supersedes_check(&ruff_outside));

        // Per-command cwd mismatch never supersedes.
        let card_in_cwd = |command: &str, cwd: &str, exit: i64| {
            let mut card = ToolCardSnapshot::requested(
                &ToolCallInput {
                    call_id: format!("{cwd}:{command}"),
                    name: "bash".into(),
                    arguments: serde_json::json!({"command": command, "cwd": cwd}),
                    detail_source: ToolDetailSource::None,
                },
                ToolStatus::Running,
            );
            let mut res = result(&format!("Command exited with code {exit}"));
            res.call_id = format!("{cwd}:{command}");
            res.name = "bash".into();
            res.exit_code = Some(exit);
            res.output_has_exit_status = true;
            card.apply_result(&res);
            card
        };
        let pkg_a = card_in_cwd("ty check src/data", "pkg_a", 1);
        let pkg_b = card_in_cwd("ty check src", "pkg_b", 0);
        let pkg_a_pass = card_in_cwd("ty check src", "pkg_a", 0);
        assert!(!pkg_b.supersedes_check(&pkg_a));
        assert!(pkg_a_pass.supersedes_check(&pkg_a));

        // Runner usage/internal errors, crashes, missing binaries, and shell errors stay real failures.
        let pytest_internal = card_for("pytest tests", 3);
        let pytest_usage = card_for("pytest --bogus", 4);
        let ty_panic = card_for("ty check src", 101);
        let ruff_cli_err = card_for("ruff check src", 2);
        let cargo_test_fail = card_for("cargo test", 101);
        let missing_bin = card_for("ty check src", 127);
        let oom_kill = card_for("pytest", 137);
        let mut env_err = card_for("pytest", 1);
        env_err.shell_note = Some("environment");
        assert!(!pytest_internal.is_check_finding());
        assert!(!pytest_usage.is_check_finding());
        assert!(!ty_panic.is_check_finding());
        assert!(!ruff_cli_err.is_check_finding());
        assert!(cargo_test_fail.is_check_finding());
        assert!(!missing_bin.is_check_finding());
        assert!(!oom_kill.is_check_finding());
        assert!(!env_err.is_check_finding());
    }
}
