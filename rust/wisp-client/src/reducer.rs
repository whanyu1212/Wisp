//! Deterministic, terminal-independent state transitions for the native TUI.

use serde_json::Value;
use thiserror::Error;
use wisp_protocol::ProtocolDecodeError;
use wisp_protocol::events::{
    ConnectionCatalogSnapshot, DeviceCodeChallenge, DeviceCodeProgress, ModelCatalogSnapshot,
};

use crate::composer_images::{self, ComposerImages};
use crate::tool_cards::{
    BoundedText, ToolCallInput, ToolProgressInput, ToolResultInput, bounded_identity,
};
pub use crate::tool_detail::ToolDetailSource;
use crate::transcript::SharedTranscript;
use wisp_protocol::commands::{
    ApprovalScope, ModelConfiguration, QueueKind, WispTypedClientRpcCommands,
};

pub use wisp_protocol::commands::{AgentMode, SessionTreeView};
pub mod background_processes;
mod command_controls;
mod context;
mod discovery;
mod plugins;
use command_controls::{PendingModeChange, PendingRead};
mod event_projection;
pub mod git_diff;
mod model_selection;
pub mod project_files;
pub mod queue_management;
mod reload;
mod session_catalog;
mod working_directory;
use model_selection::ModelOperation;

pub use command_controls::CommandCatalog;
pub use context::ContextState;
pub use discovery::{Inspection, McpSignInState};
pub use event_projection::{EventProjectionError, HistoryPage};
pub use plugins::{PluginState, PluginsReport};

pub const DEFAULT_FRONTEND_LABEL: &str = "client";
const CANCELLED_TRUST_REASON: &str = "Trust prompt cancelled";
const RPC_CANCELLED_PREFIX: &str = "RPC command cancelled:";
pub const SESSION_CATALOG_LIMIT: usize = 50;
pub const SESSION_TREE_PAGE_LIMIT: usize = 200;
pub const SESSION_TREE_RETAINED_LIMIT: usize = 400;
pub const SESSION_ID_MAX_BYTES: usize = 4 * 1024;
const SESSION_PATH_MAX_BYTES: usize = 4 * 1024;
const SESSION_LABEL_MAX_BYTES: usize = 512;
const SESSION_UPDATED_AT_MAX_BYTES: usize = 128;
const SESSION_ENTRY_COUNT_MAX: u32 = 1_000_000_000;
const SESSION_NOTICE_MAX_BYTES: usize = 1024;
pub const API_KEY_MAX_BYTES: usize = 8_192;
pub const QUEUE_MESSAGE_LIMIT: usize = 100;
pub const QUEUE_CONTENT_BYTES_LIMIT: usize = 8 * 1024 * 1024;
const QUEUE_ECHO_PRESENTATION_LIMIT: usize = 32;
const QUEUE_ECHO_PRESENTATION_BYTES_LIMIT: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionIdentity {
    pub session_id: String,
    pub session_path: String,
    pub session_name: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionSummary {
    pub session_id: String,
    pub session_path: String,
    pub name: Option<String>,
    pub updated_at: String,
    pub entry_count: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SavedSessionAttachment {
    pub session_id: String,
    pub label: String,
}

pub(crate) const MAX_RECENT_SHELL_OUTPUTS: usize = 16;
pub(crate) const MAX_ATTACHED_SHELL_OUTPUTS: usize = 4;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShellOutputAttachment {
    pub command_id: String,
    pub entry_id: crate::transcript::TranscriptEntryId,
    pub command: String,
    pub exit_code: Option<i64>,
    pub output: String,
    pub truncated: bool,
    pub timed_out: bool,
    pub cancelled: bool,
}

impl ShellOutputAttachment {
    pub fn chip_label(&self) -> String {
        let short = crate::text_sanitize::single_line_truncated(&self.command, 14);
        format!("! {short}")
    }

    pub(crate) fn format_for_prompt(&self) -> String {
        let status = if self.timed_out {
            "timed out".to_owned()
        } else if self.cancelled {
            "cancelled".to_owned()
        } else if let Some(code) = self.exit_code {
            format!("exit {code}")
        } else {
            "completed".to_owned()
        };
        let mut body = self.output.trim();
        if let Some(code) = self.exit_code {
            let prefix = format!("Command exited with code {code}");
            if let Some(rest) = body.strip_prefix(&prefix) {
                body = rest.trim_start_matches(['\n', '\r']);
            }
        }
        if body.is_empty() {
            format!("[User shell output: !{} ({status})]", self.command)
        } else {
            format!("[User shell output: !{} ({status})]\n{body}", self.command)
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ActiveUserShell {
    command_id: String,
    command: String,
    entry_id: crate::transcript::TranscriptEntryId,
    progress_sequence: u64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CatalogNavigation {
    pub next_cursor: Option<String>,
    pub previous_cursor: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SessionMessages {
    /// Bounded wire page kept until command completion; overlapping process cards
    /// need their missing fragments projected before their output is combined.
    pub source_messages: std::sync::Arc<[Value]>,
    pub session: Option<SessionIdentity>,
    pub active_leaf_id: Option<String>,
    pub truncated: bool,
    pub stream_before_entry_id: Option<String>,
    pub next_before_entry_id: Option<String>,
    pub next_after_entry_id: Option<String>,
    pub durable_entry_ids: Vec<String>,
    pub exact_tool_result: Option<Box<ToolResultInput>>,
    pub transcript: SharedTranscript,
}

/// Raw pages arrive newest first; the transcript is built once after the oldest page.
#[derive(Clone, Debug, PartialEq)]
pub struct HistoryHydration {
    /// Only text survives: interactive IDs belong to the final chronological projection.
    preview: Vec<String>,
    report: SessionMessages,
    pages: Vec<std::sync::Arc<[Value]>>,
    seen_entry_ids: std::collections::HashSet<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionTreeNodeKind {
    Message,
    Event,
    Compaction,
}

impl SessionTreeNodeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::Event => "event",
            Self::Compaction => "compaction",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionTreeNode {
    pub entry_id: String,
    pub parent_id: Option<String>,
    pub created_at: String,
    pub kind: SessionTreeNodeKind,
    pub role: Option<String>,
    pub preview: String,
    pub preview_truncated: bool,
}

impl SessionTreeNode {
    pub fn is_user_prompt(&self) -> bool {
        self.kind == SessionTreeNodeKind::Message && self.role.as_deref() == Some("user")
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionTreePage {
    pub session: Option<SessionIdentity>,
    pub active_leaf_id: Option<String>,
    pub total_node_count: u32,
    pub nodes: Vec<SessionTreeNode>,
    pub truncated: bool,
    pub next_after_entry_id: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionDerivation {
    pub source: SessionIdentity,
    pub source_active_leaf_id: Option<String>,
    pub session: SessionIdentity,
    pub active_leaf_id: Option<String>,
    pub entry_count: u32,
    pub selected_entry_id: Option<String>,
    pub selected_prompt: Option<String>,
    /// The forked prompt's images, by reference into the new session's store.
    pub selected_images: ComposerImages,
}

/// A prompt returned to the composer after a session change, such as the message a
/// fork-to-edit selected.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RestoredDraft {
    pub text: String,
    pub images: ComposerImages,
}

#[cfg(any(test, feature = "test-support"))]
impl From<&str> for RestoredDraft {
    fn from(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            images: ComposerImages::default(),
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl From<String> for RestoredDraft {
    fn from(text: String) -> Self {
        text.as_str().into()
    }
}

impl RestoredDraft {
    /// The draft a session change returns to the composer, if it returns one.
    fn from_reported(text: Option<String>, images: ComposerImages) -> Option<Self> {
        if text.is_none() && images.is_empty() {
            return None;
        }
        Some(Self {
            text: text.unwrap_or_default(),
            images,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionNameChange {
    pub session: SessionIdentity,
    pub previous_name: Option<String>,
    pub entry_count: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionDeletion {
    pub session: SessionIdentity,
    pub scratch_removed: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionTreeNavigation {
    pub session: SessionIdentity,
    pub selected_entry_id: String,
    pub previous_active_leaf_id: Option<String>,
    pub active_leaf_id: Option<String>,
    pub editor_text: Option<String>,
    pub editor_images: ComposerImages,
    pub changed: bool,
    pub entry_count: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionTreeUnrevert {
    pub session: SessionIdentity,
    pub source_transition_id: String,
    pub previous_active_leaf_id: Option<String>,
    pub active_leaf_id: Option<String>,
    pub entry_count: u32,
}

#[cfg(test)]
const TUI_TRANSCRIPT_RETAINED_ENTRY_LIMIT: usize = 1_200;

#[derive(Clone, Debug, PartialEq)]
pub struct ActiveExactDetail {
    pub target: crate::transcript::TranscriptEntryId,
    pub presentation: crate::tool_detail::ToolDetailPresentation,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct HistoryWindow {
    pub session: Option<SessionIdentity>,
    pub active_leaf_id: Option<String>,
    pub oldest_cursor: Option<String>,
    pub newest_cursor: Option<String>,
    pub represented_durable_entry_ids: std::collections::BTreeSet<String>,
    pub represented_durable_entry_order: Vec<String>,
    pub tail_evicted: bool,
    pub active_exact_detail: Option<ActiveExactDetail>,
}

#[derive(Clone, Debug, PartialEq)]
struct HistoryRequest {
    command_id: String,
    kind: HistoryRequestKind,
    active_leaf_may_advance: bool,
    report: Option<SessionMessages>,
    completion: Option<SessionCompletion>,
}

#[derive(Clone, Debug, PartialEq)]
enum HistoryRequestKind {
    RecoverLive {
        gap: crate::transcript::LiveHistoryGap,
    },
    Older {
        cursor: String,
    },
    Newer {
        cursor: String,
    },
    Latest,
    PostPromptSync,
    ExactDetail {
        target: crate::transcript::TranscriptEntryId,
        entry_id: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionCompletion {
    pub ok: bool,
    pub error: Option<String>,
}

#[derive(Clone, Eq, PartialEq)]
pub struct ApiKey(String);

impl std::fmt::Debug for ApiKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ApiKey(<redacted>)")
    }
}

impl ApiKey {
    pub fn new(value: String) -> Option<Self> {
        (!value.trim().is_empty() && value.len() <= API_KEY_MAX_BYTES).then_some(Self(value))
    }

    fn as_str(&self) -> &str {
        &self.0
    }
}

/// Text that must never be shown, logged, or kept in the transcript: an MCP
/// environment value or a pasted config snippet. `Debug` is redacted.
#[derive(Clone, Eq, PartialEq)]
pub struct SecretText(String);

impl std::fmt::Debug for SecretText {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SecretText(<redacted>)")
    }
}

impl SecretText {
    /// Wrap `value` if it is non-empty and at most `max_bytes` long.
    pub fn new(value: String, max_bytes: usize) -> Option<Self> {
        (!value.is_empty() && value.len() <= max_bytes).then_some(Self(value))
    }

    /// Wrap an environment value, which may be empty: a variable set to the
    /// empty string differs from one that is not set.
    pub fn env_value(value: String, max_bytes: usize) -> Option<Self> {
        (value.len() <= max_bytes).then_some(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// An MCP server change, answered with the resulting MCP status.
#[derive(Clone, Debug, PartialEq)]
pub enum McpChange {
    /// Save a server the user confirmed. `env` and `headers` hold the values
    /// the user entered.
    Add {
        name: String,
        launch: wisp_protocol::events::McpServerLaunch,
        env: Vec<(String, SecretText)>,
        headers: Vec<(String, SecretText)>,
        replace: bool,
    },
    Remove(String),
    /// Enabling carries the launch settings the user confirmed.
    SetEnabled {
        name: String,
        enabled: bool,
        expected: Option<wisp_protocol::events::McpServerLaunch>,
    },
    /// Mark the hinted tools the user confirmed read-only.
    MarkReadOnly {
        name: String,
        tool_names: Vec<String>,
    },
    Reconnect,
    /// Sign in to an HTTP server with OAuth in the browser.
    Login(String),
    /// Forget an HTTP server's OAuth sign-in.
    Logout(String),
}

pub struct SecretCommand(WispTypedClientRpcCommands);

impl std::fmt::Debug for SecretCommand {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SecretCommand(<redacted>)")
    }
}

impl SecretCommand {
    pub fn into_inner(self) -> WispTypedClientRpcCommands {
        self.0
    }
}

#[derive(Clone, Debug, PartialEq)]
enum ConnectionOperation {
    Catalog {
        command_id: String,
        command_type: &'static str,
        report: Option<ConnectionCatalogSnapshot>,
        completion: Option<SessionCompletion>,
    },
    DeviceCode {
        command_id: String,
        provider: String,
        report: Option<ConnectionCatalogSnapshot>,
        challenge: Option<DeviceCodeChallenge>,
        progress: Option<DeviceCodeProgress>,
        completion: Option<SessionCompletion>,
        cancel_requested: bool,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum SessionOperation {
    StartupHydration {
        initial_excerpt: Vec<String>,
        command_id: String,
        report: Option<SessionMessages>,
        loaded: Option<HistoryHydration>,
        completion: Option<SessionCompletion>,
    },
    LoadingCatalog {
        command_id: String,
        navigation: CatalogNavigation,
        sessions: Option<Vec<SessionSummary>>,
        selected_session_id: Option<Option<String>>,
        completion: Option<SessionCompletion>,
    },
    SelectingSession {
        command_id: String,
        requested_session_id: String,
        selected: Option<SessionIdentity>,
        completion: Option<SessionCompletion>,
    },
    HydratingSelection {
        command_id: String,
        selected: SessionIdentity,
        restore_draft: Option<RestoredDraft>,
        committed_operation: &'static str,
        report: Option<SessionMessages>,
        loaded: Option<HistoryHydration>,
        completion: Option<SessionCompletion>,
    },
    NamingSession {
        command_id: String,
        changed: Option<SessionNameChange>,
        completion: Option<SessionCompletion>,
    },
    CloningSession {
        command_id: String,
        derived: Option<SessionDerivation>,
        completion: Option<SessionCompletion>,
    },
    ForkingSession {
        command_id: String,
        requested_entry_id: String,
        derived: Option<SessionDerivation>,
        completion: Option<SessionCompletion>,
    },
    LoadingTree {
        view: SessionTreeView,
        command_id: String,
        after_entry_id: Option<String>,
        page: Option<SessionTreePage>,
        completion: Option<SessionCompletion>,
    },
    NavigatingTree {
        command_id: String,
        requested_entry_id: String,
        navigation: Option<SessionTreeNavigation>,
        completion: Option<SessionCompletion>,
    },
    UnrevertingTree {
        command_id: String,
        unreverted: Option<SessionTreeUnrevert>,
        completion: Option<SessionCompletion>,
    },
    CreatingSession {
        command_id: String,
    },
}

impl SessionOperation {
    pub fn label(&self) -> &'static str {
        match self {
            Self::StartupHydration { .. } => "Loading session history…",
            Self::LoadingCatalog { .. } => "Loading sessions…",
            Self::SelectingSession { .. } => "Selecting session…",
            Self::HydratingSelection { .. } => "Loading session history…",
            Self::NamingSession { .. } => "Naming session…",
            Self::CloningSession { .. } => "Cloning session…",
            Self::ForkingSession { .. } => "Forking session…",
            Self::LoadingTree { .. } => "Loading session tree…",
            Self::NavigatingTree { .. } => "Navigating session tree…",
            Self::UnrevertingTree { .. } => "Restoring session tree…",
            Self::CreatingSession { .. } => "Creating new session…",
        }
    }
}

pub fn valid_saved_session_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub fn valid_session_id(session_id: &str) -> bool {
    !session_id.is_empty() && session_id.len() <= SESSION_ID_MAX_BYTES
}

fn bounded_session_text(value: &str, max_bytes: usize) -> String {
    BoundedText::head(value, max_bytes, 8).text
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ViewStatus {
    #[default]
    Idle,
    Running,
    WaitingForApproval,
    WaitingForTrust,
    Error,
}

impl ViewStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::WaitingForApproval => "waiting_for_approval",
            Self::WaitingForTrust => "waiting_for_trust",
            Self::Error => "error",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum InteractionStatus {
    #[default]
    Idle,
    Running,
    Compacting,
    WaitingForApproval,
    WaitingForTrust,
    Exiting,
}

impl InteractionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Compacting => "compacting",
            Self::WaitingForApproval => "waiting_for_approval",
            Self::WaitingForTrust => "waiting_for_trust",
            Self::Exiting => "exiting",
        }
    }

    pub fn input_mode(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running | Self::Compacting => "running",
            Self::WaitingForApproval => "approval",
            Self::WaitingForTrust => "trust",
            Self::Exiting => "exiting",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActiveCommandType {
    Prompt,
    /// A prompt run the backend started by itself; it behaves as a prompt does.
    Wake,
    Init,
    Compact,
    RunShell,
}

impl ActiveCommandType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Prompt => "prompt",
            Self::Wake => "process_wake",
            Self::Init => "init",
            Self::Compact => "compact",
            Self::RunShell => "run_shell",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActiveCommand {
    pub id: String,
    pub command_type: ActiveCommandType,
}

/// Arguments retained only for inspection of the current request. The transcript
/// receives the much smaller card projection, never this copy.
#[derive(Clone, PartialEq)]
pub struct ApprovalArguments(std::sync::Arc<serde_json::Map<String, Value>>);

impl std::fmt::Debug for ApprovalArguments {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ApprovalArguments(<redacted>)")
    }
}

impl ApprovalArguments {
    /// Original arguments of the effective tool, including exact line endings.
    pub fn fields(&self) -> &serde_json::Map<String, Value> {
        &self.0
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PendingApproval {
    pub call_id: String,
    pub name: String,
    pub arguments: Value,
    pub detail_source: ToolDetailSource,
    pub safety: String,
    /// False for tools that need a confirmation on every call: only a one-time
    /// confirmation or a denial is offered.
    pub grants_allowed: bool,
    /// True in the home folder or a folder above it, where choosing YOLO lasts
    /// for the session and is not saved.
    pub session_only_yolo: bool,
    /// Canonical bash command prefix that can be saved as a per-project allow rule.
    pub command_prefix: Option<String>,
    /// The backend's explanation for this exact call, even for a nested request.
    pub prompt_reason: Option<String>,
    /// Only a positive assertion identifies an unrestricted shell launch.
    pub outside_sandbox: bool,
    /// Absent when the input exceeded the inspection budget or requires a
    /// dedicated confirmation, which has its own complete-or-disabled display.
    pub inspection: Option<ApprovalArguments>,
}

/// One queue item retained by the reducer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueuedMessage {
    pub content: String,
    /// How many images the message carries; the backend holds the images themselves.
    pub image_count: usize,
    pub local_order: Option<u64>,
    local_display: Option<String>,
    identity: u64,
}

impl QueuedMessage {
    /// A short note such as `[2 images]` for queue rows, when the message has images.
    pub fn image_note(&self) -> Option<String> {
        match self.image_count {
            0 => None,
            1 => Some("[1 image]".into()),
            count => Some(format!("[{count} images]")),
        }
    }
}

/// Authoritative queue contents plus local identity and ordering metadata.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct QueueState {
    pub steering: Vec<QueuedMessage>,
    pub follow_up: Vec<QueuedMessage>,
    pub management: queue_management::Management,
    next_identity: u64,
}

impl QueueState {
    fn messages(&self, kind: QueueKind) -> &[QueuedMessage] {
        match kind {
            QueueKind::Steering => &self.steering,
            QueueKind::FollowUp => &self.follow_up,
        }
    }

    fn messages_mut(&mut self, kind: QueueKind) -> &mut Vec<QueuedMessage> {
        match kind {
            QueueKind::Steering => &mut self.steering,
            QueueKind::FollowUp => &mut self.follow_up,
        }
    }

    /// Replace one queue with the backend's contents; `image_counts` is empty or
    /// aligned with `contents`.
    fn replace(
        &mut self,
        kind: QueueKind,
        contents: Vec<String>,
        image_counts: Vec<usize>,
    ) -> Vec<u64> {
        let previous = std::mem::take(self.messages_mut(kind));
        let mut previous = previous.into_iter().map(Some).collect::<Vec<_>>();
        let mut replacement = Vec::with_capacity(contents.len());
        let mut new_identities = Vec::new();
        let image_counts = image_counts.into_iter().chain(std::iter::repeat(0));

        for (content, image_count) in contents.into_iter().zip(image_counts) {
            if let Some(index) = previous.iter().position(|message| {
                message.as_ref().is_some_and(|message| {
                    message.content == content && message.image_count == image_count
                })
            }) {
                replacement.push(previous[index].take().expect("matched queue item exists"));
            } else {
                let identity = self.next_identity;
                self.next_identity = self
                    .next_identity
                    .checked_add(1)
                    .expect("queue item identity exhausted");
                replacement.push(QueuedMessage {
                    content,
                    image_count,
                    local_order: None,
                    local_display: None,
                    identity,
                });
                new_identities.push(identity);
            }
        }
        *self.messages_mut(kind) = replacement;
        new_identities
    }

    fn assign_local_metadata(
        &mut self,
        kind: QueueKind,
        identity: u64,
        local_order: u64,
        local_display: Option<String>,
    ) {
        if let Some(message) = self
            .messages_mut(kind)
            .iter_mut()
            .find(|message| message.identity == identity)
        {
            message.local_order = Some(local_order);
            message.local_display =
                local_display.filter(|display| !display.is_empty() && display != &message.content);
        }
    }

    fn item_matches(&self, kind: QueueKind, identity: u64, content: &str) -> bool {
        self.messages(kind)
            .iter()
            .any(|message| message.identity == identity && message.content == content)
    }

    fn remove_first(&mut self, kind: QueueKind, content: &str) -> Option<QueuedMessage> {
        let messages = self.messages_mut(kind);
        let index = messages
            .iter()
            .position(|message| message.content == content)?;
        Some(messages.remove(index))
    }

    fn remove_last(&mut self, kind: QueueKind, content: &str) -> bool {
        let messages = self.messages_mut(kind);
        let Some(index) = messages
            .iter()
            .rposition(|message| message.content == content)
        else {
            return false;
        };
        messages.remove(index);
        true
    }

    fn newest_kind(&self) -> Option<QueueKind> {
        let newest = self
            .steering
            .iter()
            .map(|message| (QueueKind::Steering, message))
            .chain(
                self.follow_up
                    .iter()
                    .map(|message| (QueueKind::FollowUp, message)),
            )
            .filter_map(|(kind, message)| message.local_order.map(|order| (kind, order)))
            .max_by_key(|(_, order)| *order)
            .map(|(kind, _)| kind);
        newest.or_else(|| {
            self.follow_up
                .last()
                .map(|_| QueueKind::FollowUp)
                .or_else(|| self.steering.last().map(|_| QueueKind::Steering))
        })
    }

    fn newest(&self) -> Option<(QueueKind, &QueuedMessage)> {
        let kind = self.newest_kind()?;
        self.messages(kind).last().map(|message| (kind, message))
    }

    fn clear_local_presentations(&mut self) {
        for message in self.steering.iter_mut().chain(self.follow_up.iter_mut()) {
            message.local_display = None;
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QueueRemovalOperation {
    Pop,
    Clear,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PendingQueueSubmission {
    kind: QueueKind,
    content: String,
    // Kept until the backend accepts the message, so a rejected one returns to the
    // composer with its images as well as its text.
    images: ComposerImages,
    local_display: Option<String>,
    local_order: u64,
    observed_queue_update: bool,
    completion: Option<bool>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PendingQueueRestore {
    command_id: String,
    kind: QueueKind,
    removal_received: bool,
    removed_content: Option<String>,
    removed_images: ComposerImages,
    completion: Option<bool>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QueueSubmissionPreflightError {
    Empty,
    Full,
}

impl QueueSubmissionPreflightError {
    pub const fn notice(self) -> &'static str {
        match self {
            Self::Empty => "Enter non-empty text before queueing.",
            Self::Full => "Queue is full (100 messages or 8 MiB); kept your draft.",
        }
    }
}

/// The run in progress, as the status line counts it: the prompt that started it,
/// the agent turn it has reached, and output tokens streamed so far. Steers and
/// follow-ups injected mid-run join the run rather than starting a new one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RunProgress {
    pub prompt: crate::transcript::TranscriptEntryId,
    pub turn: u64,
    /// Provider-reported (or fallback-estimated) output tokens from completed responses in this run.
    pub completed_output_tokens: u64,
    /// UTF-8 bytes received on `message.delta` (text + thinking) for the current in-flight response.
    pub streaming_bytes: u64,
}

impl RunProgress {
    pub(crate) fn new(prompt: crate::transcript::TranscriptEntryId) -> Self {
        Self {
            prompt,
            turn: 0,
            completed_output_tokens: 0,
            streaming_bytes: 0,
        }
    }

    pub fn streamed_tokens(self) -> u64 {
        self.completed_output_tokens
            .saturating_add(self.streaming_bytes.div_ceil(4))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct UiState {
    pub view_status: ViewStatus,
    pub interaction_status: InteractionStatus,
    pub input_ready: bool,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Where the session's commands run, as the backend last reported it.
    pub workspace_cwd: Option<String>,
    /// The Git branch checked out there, or the short commit for a detached HEAD.
    pub git_branch: Option<String>,
    /// Shared session store `images` directory reported at startup so fresh or `/new`
    /// sessions can resolve stored frames before `selected_session` is committed.
    pub default_session_images_dir: Option<std::path::PathBuf>,
    pub mode: AgentMode,
    pub mode_confirmed: bool,
    pub command_catalog: Option<CommandCatalog>,
    pub command_catalog_error: Option<String>,
    command_catalog_read: Option<PendingRead<CommandCatalog>>,
    mode_read: Option<PendingRead<AgentMode>>,
    search_read: Option<PendingRead<bool>>,
    search_change: Option<(String, bool)>,
    /// The pending `/cd` command's id.
    directory_change: Option<String>,
    settings_reload: Option<(String, Option<Box<reload::ReloadReport>>)>,
    mode_change: Option<PendingModeChange>,
    pub last_session: Option<String>,
    pub selected_session: Option<SessionIdentity>,
    pub saved_session_attachment: Option<SavedSessionAttachment>,
    active_user_shell: Option<ActiveUserShell>,
    recent_shell_outputs: Vec<ShellOutputAttachment>,
    pub attached_shell_outputs: Vec<ShellOutputAttachment>,
    pub session_operation: Option<SessionOperation>,
    pub connection_catalog: ConnectionCatalogSnapshot,
    pub model_catalog: Option<ModelCatalogSnapshot>,
    pub model_selection_stale: bool,
    model_operation: Option<ModelOperation>,
    connection_operation: Option<ConnectionOperation>,
    connection_catalog_reload_pending: bool,
    pub queue: QueueState,
    /// The session's running background processes and the exits seen so far.
    pub background_processes: background_processes::BackgroundProcesses,
    /// A wake run that started while this frontend's own prompt was on its way. The
    /// backend cancels it for that prompt, so its run events are not shown.
    ignored_wake: Option<String>,
    pub current_command: Option<ActiveCommand>,
    pub pending_approval: Option<PendingApproval>,
    pub pending_trust_request_id: Option<String>,
    pub pending_trust_project_path: Option<String>,
    pub cancel_requested: bool,
    pub exit_requested: bool,
    pub transcript: SharedTranscript,
    /// Queue streamed reply text for the live terminal to reveal at an even pace instead
    /// of showing each delta as it arrives. Off by default, so reductions stay immediate.
    pub stream_pacing: bool,
    pub run_progress: Option<RunProgress>,
    /// What the last finished run's replies cost, added up when it completed: once a
    /// history sync replaces the transcript, its prompt id no longer finds its replies.
    pub finished_run_cost: Option<crate::web_search::CostTotal>,
    pub history: HistoryWindow,
    history_request: Option<HistoryRequest>,
    post_prompt_session_sync_pending: bool,
    /// Why the last prompt failed, shown under the transcript until another command
    /// starts. A failed prompt returns to `Idle` so the user can fix the cause (for
    /// example with `/connect`) and retry; only a closed transport is terminal.
    pub last_command_error: Option<String>,
    /// Whether the last command of any kind ended in failure (not cancellation), kept as
    /// long as `last_command_error`. Compaction and init failures report through their own
    /// notices and set no error, so this is what tells them apart from success.
    pub last_command_failed: bool,
    pub context: context::ContextState,
    pub skills: discovery::Inspection<wisp_protocol::events::SkillCatalogSnapshot>,
    pub plugins: plugins::PluginState,
    pub mcp: discovery::Inspection<wisp_protocol::events::McpStatusSnapshot>,
    pub mcp_preview: discovery::Inspection<Vec<wisp_protocol::events::McpServerPreview>>,
    /// An MCP sign-in waiting for the user's browser.
    pub mcp_sign_in: Option<McpSignInState>,
    pub permissions: discovery::Inspection<wisp_protocol::events::PermissionState>,
    pub codemode: discovery::Inspection<wisp_protocol::events::CodemodeState>,
    /// A slash-command presentation choice waiting for the initial availability read.
    pending_codemode_presentation: Option<wisp_protocol::commands::CodemodePresentation>,
    pub subagents: discovery::Inspection<wisp_protocol::events::SubagentsState>,
    pub git_diff: git_diff::GitDiff,
    /// Whether the side panel is on screen, so the changed files stay loaded and
    /// refresh after each run.
    pub side_panel_visible: bool,
    /// Whether the `/codemode` picker is open, which shows the codemode snapshot.
    pub codemode_picker_open: bool,
    pub project_files: project_files::ProjectFiles,
    pending_queue_submissions: std::collections::BTreeMap<String, PendingQueueSubmission>,
    pending_queue_restore: Option<PendingQueueRestore>,
    next_queue_order: u64,
    frontend_label: String,
}

impl UiState {
    pub fn history_preview(&self) -> Option<&[String]> {
        let lines = match &self.session_operation {
            Some(
                SessionOperation::StartupHydration {
                    loaded: Some(load), ..
                }
                | SessionOperation::HydratingSelection {
                    loaded: Some(load), ..
                },
            ) => &load.preview,
            Some(SessionOperation::StartupHydration {
                initial_excerpt, ..
            }) => initial_excerpt,
            _ => return None,
        };
        (!lines.is_empty()).then_some(lines)
    }

    pub fn new(provider: String, model: Option<String>, effort: Option<String>) -> Self {
        Self::with_provider(Some(provider), model, effort)
    }

    pub fn unconfigured() -> Self {
        Self::with_provider(None, None, None)
    }

    pub fn with_frontend_label(mut self, label: impl Into<String>) -> Self {
        let label = label.into();
        let trimmed = label.trim();
        self.frontend_label = if trimmed.is_empty() {
            DEFAULT_FRONTEND_LABEL.to_owned()
        } else {
            trimmed.to_owned()
        };
        self
    }

    pub fn default_denial_reason(&self) -> String {
        format!("Denied from {}", self.frontend_label)
    }

    pub fn cancelled_approval_reason(&self) -> String {
        format!("Denied from {}: cancelled", self.frontend_label)
    }

    pub fn cancelling_approval_reason(&self) -> String {
        format!("Denied from {}: cancelling", self.frontend_label)
    }

    pub fn connection_request_active(&self) -> bool {
        self.connection_operation.is_some()
    }

    /// Whether `command_id` is the history read that refreshes session metadata after a prompt.
    pub fn is_post_prompt_sync(&self, command_id: &str) -> bool {
        self.history_request.as_ref().is_some_and(|request| {
            request.command_id == command_id
                && matches!(request.kind, HistoryRequestKind::PostPromptSync)
        })
    }

    fn with_provider(
        provider: Option<String>,
        model: Option<String>,
        effort: Option<String>,
    ) -> Self {
        Self {
            view_status: ViewStatus::Idle,
            interaction_status: InteractionStatus::Idle,
            input_ready: true,
            provider,
            model,
            effort,
            workspace_cwd: None,
            git_branch: None,
            default_session_images_dir: None,
            mode: AgentMode::Build,
            mode_confirmed: false,
            command_catalog: None,
            command_catalog_error: None,
            command_catalog_read: None,
            mode_read: None,
            search_read: None,
            search_change: None,
            directory_change: None,
            settings_reload: None,
            mode_change: None,
            last_session: None,
            selected_session: None,
            saved_session_attachment: None,
            active_user_shell: None,
            recent_shell_outputs: Vec::new(),
            attached_shell_outputs: Vec::new(),
            session_operation: None,
            connection_catalog: ConnectionCatalogSnapshot {
                providers: Vec::new(),
            },
            connection_operation: None,
            model_catalog: None,
            model_selection_stale: false,
            model_operation: None,
            connection_catalog_reload_pending: false,
            queue: QueueState::default(),
            background_processes: Default::default(),
            ignored_wake: None,
            current_command: None,
            pending_approval: None,
            pending_trust_request_id: None,
            pending_trust_project_path: None,
            cancel_requested: false,
            exit_requested: false,
            transcript: SharedTranscript::default(),
            stream_pacing: false,
            run_progress: None,
            finished_run_cost: None,
            history: HistoryWindow::default(),
            history_request: None,
            post_prompt_session_sync_pending: false,
            last_command_error: None,
            last_command_failed: false,
            context: context::ContextState::default(),
            skills: discovery::Inspection::default(),
            plugins: plugins::PluginState::default(),
            mcp: discovery::Inspection::default(),
            mcp_preview: discovery::Inspection::default(),
            mcp_sign_in: None,
            permissions: discovery::Inspection::default(),
            codemode: discovery::Inspection::default(),
            pending_codemode_presentation: None,
            subagents: discovery::Inspection::default(),
            project_files: project_files::ProjectFiles::default(),
            git_diff: git_diff::GitDiff::default(),
            side_panel_visible: false,
            codemode_picker_open: false,
            pending_queue_submissions: std::collections::BTreeMap::new(),
            pending_queue_restore: None,
            next_queue_order: 0,
            frontend_label: DEFAULT_FRONTEND_LABEL.to_owned(),
        }
    }

    pub fn queue_management_pending(&self) -> bool {
        self.pending_queue_restore.is_some() || self.queue.management.pending.is_some()
    }

    pub fn queue_management_available(&self, token: &str) -> bool {
        self.active_prompt_editable()
            && !self.queue_management_pending()
            && self.queue.management.token.as_deref() == Some(token)
    }

    pub fn queued_steering(&self) -> usize {
        self.queue.steering.len()
    }

    pub fn queued_follow_ups(&self) -> usize {
        self.queue.follow_up.len()
    }

    pub fn history_request_direction(&self) -> Option<bool> {
        match self.history_request.as_ref()?.kind {
            HistoryRequestKind::Older { .. } | HistoryRequestKind::RecoverLive { .. } => Some(true),
            HistoryRequestKind::Newer { .. } => Some(false),
            HistoryRequestKind::Latest
            | HistoryRequestKind::PostPromptSync
            | HistoryRequestKind::ExactDetail { .. } => None,
        }
    }

    pub fn editor_editable(&self) -> bool {
        !self.exit_requested
            && !self.configuration_active()
            && self.input_ready
            && self.session_operation.is_none()
            && match self.current_command.as_ref() {
                None => self.view_status == ViewStatus::Idle,
                Some(ActiveCommand {
                    command_type: ActiveCommandType::Prompt | ActiveCommandType::Wake,
                    ..
                }) => {
                    self.view_status == ViewStatus::Running
                        && self.interaction_status == InteractionStatus::Running
                        && !self.cancel_requested
                }
                Some(_) => false,
            }
    }

    pub fn active_prompt_editable(&self) -> bool {
        self.editor_editable() && self.current_command.is_some()
    }

    pub fn queue_restore_candidate(&self) -> Option<(QueueKind, &QueuedMessage)> {
        self.pending_queue_restore
            .is_none()
            .then(|| self.queue.newest())
            .flatten()
    }

    pub fn queue_submission_preflight(
        &self,
        content: &str,
        has_images: bool,
    ) -> Result<(), QueueSubmissionPreflightError> {
        if content.trim().is_empty() && !has_images {
            return Err(QueueSubmissionPreflightError::Empty);
        }
        let (count, bytes) = self
            .queue_items()
            .map(|(_, _, content)| content)
            .chain(
                self.unobserved_queue_submissions()
                    .map(|(_, content)| content),
            )
            .fold((0usize, 0usize), |(count, bytes), content| {
                (count.saturating_add(1), bytes.saturating_add(content.len()))
            });
        if count.saturating_add(1) > QUEUE_MESSAGE_LIMIT
            || bytes.saturating_add(content.len()) > QUEUE_CONTENT_BYTES_LIMIT
        {
            return Err(QueueSubmissionPreflightError::Full);
        }
        Ok(())
    }

    pub fn queue_items(&self) -> impl Iterator<Item = (QueueKind, u64, &str)> {
        self.queue
            .steering
            .iter()
            .map(|message| {
                (
                    QueueKind::Steering,
                    message.identity,
                    message.content.as_str(),
                )
            })
            .chain(self.queue.follow_up.iter().map(|message| {
                (
                    QueueKind::FollowUp,
                    message.identity,
                    message.content.as_str(),
                )
            }))
    }

    pub fn unobserved_queue_submissions(&self) -> impl Iterator<Item = (QueueKind, &str)> {
        self.pending_queue_submissions
            .values()
            .filter(|pending| !pending.observed_queue_update)
            .map(|pending| (pending.kind, pending.content.as_str()))
    }

    pub fn pending_queue_restore_item(&self) -> Option<(QueueKind, &str)> {
        let pending = self.pending_queue_restore.as_ref()?;
        pending
            .removed_content
            .as_deref()
            .map(|content| (pending.kind, content))
    }

    pub fn input_mode(&self) -> &'static str {
        self.interaction_status.input_mode()
    }

    pub fn is_streaming_text(&self) -> bool {
        self.transcript.is_streaming_text()
    }

    pub fn latest_assistant_text(&self) -> Option<&str> {
        self.transcript.latest_assistant_text()
    }

    pub fn toggle_shell_output_attachment(
        &mut self,
        entry_id: Option<crate::transcript::TranscriptEntryId>,
    ) -> Result<bool, &'static str> {
        let target = match entry_id {
            Some(id) => {
                if let Some(pos) = self
                    .attached_shell_outputs
                    .iter()
                    .position(|item| item.entry_id == id)
                {
                    let removed = self.attached_shell_outputs.remove(pos);
                    self.transcript
                        .set_user_shell_attached(removed.entry_id, false);
                    return Ok(false);
                }
                self.recent_shell_outputs
                    .iter()
                    .find(|item| item.entry_id == id)
                    .cloned()
                    .ok_or("Select a completed ! shell command card to attach its output.")?
            }
            None => self
                .recent_shell_outputs
                .last()
                .cloned()
                .ok_or("Run a ! shell command first before attaching its output.")?,
        };
        if let Some(pos) = self
            .attached_shell_outputs
            .iter()
            .position(|item| item.command_id == target.command_id)
        {
            self.attached_shell_outputs.remove(pos);
            self.transcript
                .set_user_shell_attached(target.entry_id, false);
            return Ok(false);
        }
        if self.attached_shell_outputs.len() >= MAX_ATTACHED_SHELL_OUTPUTS {
            return Err("At most 4 shell outputs can be attached to one prompt.");
        }
        self.transcript
            .set_user_shell_attached(target.entry_id, true);
        self.attached_shell_outputs.push(target);
        Ok(true)
    }

    pub fn pop_last_attached_shell_output(&mut self) -> bool {
        let Some(removed) = self.attached_shell_outputs.pop() else {
            return false;
        };
        self.transcript
            .set_user_shell_attached(removed.entry_id, false);
        true
    }

    pub(crate) fn clear_attached_shell_outputs(&mut self) {
        let attached = std::mem::take(&mut self.attached_shell_outputs);
        for item in attached {
            self.transcript
                .set_user_shell_attached(item.entry_id, false);
        }
    }

    pub fn compose_prompt_with_shell_outputs(
        &self,
        prompt: &str,
        presentation: Option<&str>,
    ) -> (String, Option<String>) {
        if self.attached_shell_outputs.is_empty() {
            return (prompt.to_owned(), presentation.map(str::to_owned));
        }
        let prefix = self
            .attached_shell_outputs
            .iter()
            .map(ShellOutputAttachment::format_for_prompt)
            .collect::<Vec<_>>()
            .join("\n\n");
        let wire = if prompt.trim().is_empty() {
            prefix
        } else {
            format!("{prefix}\n\n{prompt}")
        };
        let chips = self
            .attached_shell_outputs
            .iter()
            .map(|item| format!("[{}]", item.chip_label()))
            .collect::<Vec<_>>()
            .join(" ");
        let shown = presentation.unwrap_or(prompt);
        let display = if shown.trim().is_empty() {
            chips
        } else {
            format!("{chips}\n{shown}")
        };
        (wire, Some(display))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommandKind {
    Prompt,
    Init,
    Compact,
    Steer,
    FollowUp,
    PopQueue,
    SetQueueMode,
    ClearQueue,
    GetQueueState,
    Approval,
    Cancel,
    Trust,
    GetSessionStats,
    GetSkills,
    GetPlugins,
    AddPluginMarketplace,
    RemovePluginMarketplace,
    UpdatePluginMarketplace,
    InstallPlugin,
    UninstallPlugin,
    SetPluginEnabled,
    UpdatePlugin,
    SetPluginMcpServerApproved,
    GetMcpStatus,
    PreviewMcpSnippet,
    ChangeMcpServers,
    Permissions,
    Codemode,
    Subagents,
    GetProjectFiles,
    GetGitDiff,
    GetSessions,
    NewSession,
    SelectSession,
    GetMessages,
    SetSessionName,
    CloneSession,
    ForkSession,
    GetSessionTree,
    NavigateSessionTree,
    UnrevertSessionTree,
    GetConnectionCatalog,
    GetModelCatalog,
    GetCommands,
    GetState,
    Configure,
    ChangeDirectory,
    Reload,
    CancelProcess,
    BackgroundToolCall,
    GetProcesses,
    GetProcessOutput,
    StoreApiKey,
    DisconnectProvider,
    BeginDeviceCode,
    RunShell,
}

impl CommandKind {
    pub fn prefix(self) -> &'static str {
        match self {
            Self::Prompt => "prompt",
            Self::Init => "init",
            Self::Compact => "compact",
            Self::Steer => "steer",
            Self::FollowUp => "follow_up",
            Self::PopQueue => "pop_queue",
            Self::SetQueueMode => "set_queue_mode",
            Self::ClearQueue => "clear_queue",
            Self::GetQueueState => "get_queue_state",
            Self::Approval => "approval",
            Self::Cancel => "cancel",
            Self::Trust => "trust",
            Self::GetSessionStats => "get_session_stats",
            Self::GetSkills => "get_skills",
            Self::GetPlugins => "get_plugins",
            Self::AddPluginMarketplace => "add_plugin_marketplace",
            Self::RemovePluginMarketplace => "remove_plugin_marketplace",
            Self::UpdatePluginMarketplace => "update_plugin_marketplace",
            Self::InstallPlugin => "install_plugin",
            Self::UninstallPlugin => "uninstall_plugin",
            Self::SetPluginEnabled => "set_plugin_enabled",
            Self::UpdatePlugin => "update_plugin",
            Self::SetPluginMcpServerApproved => "set_plugin_mcp_server_approved",
            Self::GetMcpStatus => "get_mcp_status",
            Self::PreviewMcpSnippet => "preview_mcp_snippet",
            Self::ChangeMcpServers => "mcp_change",
            Self::Permissions => "permissions",
            Self::Codemode => "codemode",
            Self::Subagents => "subagents",
            Self::GetGitDiff => "get_git_diff",
            Self::GetProjectFiles => "get_project_files",
            Self::GetSessions => "get_sessions",
            Self::NewSession => "new_session",
            Self::SelectSession => "select_session",
            Self::GetMessages => "get_messages",
            Self::SetSessionName => "set_session_name",
            Self::CloneSession => "clone_session",
            Self::ForkSession => "fork_session",
            Self::GetSessionTree => "get_session_tree",
            Self::NavigateSessionTree => "navigate_session_tree",
            Self::UnrevertSessionTree => "unrevert_session_tree",
            Self::GetConnectionCatalog => "get_connection_catalog",
            Self::GetModelCatalog => "get_model_catalog",
            Self::GetCommands => "get_commands",
            Self::GetState => "get_state",
            Self::Configure => "configure",
            Self::ChangeDirectory => "change_directory",
            Self::Reload => "reload",
            Self::CancelProcess => "cancel_process",
            Self::BackgroundToolCall => "background_tool_call",
            Self::GetProcesses => "get_processes",
            Self::GetProcessOutput => "get_process_output",
            Self::StoreApiKey => "store_api_key",
            Self::DisconnectProvider => "disconnect_provider",
            Self::BeginDeviceCode => "begin_device_code",
            Self::RunShell => "run_shell",
        }
    }
}

pub trait CommandIdSource {
    fn next_id(&mut self, kind: CommandKind) -> String;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MessageContentKind {
    Text,
    Thinking,
    Other(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum BackendEvent {
    /// Session-assigned origin accompanying one ordinary live event.
    MessageOrigin {
        entry_id: String,
        tool_call_ids: Vec<String>,
        event: Box<BackendEvent>,
    },
    /// Carries a session-assigned result origin; presentation waits for `tool.result`.
    ToolExecutionEnded {
        call_id: String,
    },
    /// The end of a running call's output so far; newer sequences replace older ones.
    ToolExecutionProgress {
        call_id: String,
        progress: ToolProgressInput,
    },
    /// A codemode script made a call, which may still be waiting to run.
    ScriptCallStarted {
        parent_call_id: String,
        call_id: String,
        tool: String,
        arguments: serde_json::Value,
    },
    /// A call a codemode script made finished.
    ScriptCallEnded {
        parent_call_id: String,
        call: crate::script_card::ScriptCall,
    },
    GitDiffReported {
        command_id: String,
        snapshot: git_diff::GitDiffReport,
    },
    ProjectFilesReported {
        command_id: String,
        directory: Option<String>,
        in_progress: bool,
        snapshot: project_files::ProjectFilesReport,
    },
    ProjectFilesInvalidated(u64),
    SkillCatalogReported {
        command_id: String,
        catalog: discovery::SkillReport,
    },
    SkillCatalogUpdated(discovery::SkillReport),
    PluginsReported {
        command_id: String,
        snapshot: plugins::PluginsReport,
    },
    PluginsCatalogUpdated(plugins::PluginsReport),
    PermissionsReported {
        command_id: String,
        permissions: Result<std::sync::Arc<wisp_protocol::events::PermissionState>, String>,
    },
    TrustReported {
        command_id: String,
        trust: Result<std::sync::Arc<wisp_protocol::events::TrustState>, String>,
    },
    UpdateStatusReported {
        command_id: String,
        update: std::sync::Arc<wisp_protocol::events::UpdateStatusSnapshot>,
    },
    UpdateInstalled {
        command_id: String,
        installed: std::sync::Arc<wisp_protocol::events::UpdateInstalled>,
    },
    SettingsReported {
        command_id: String,
        settings: std::sync::Arc<wisp_protocol::events::SettingsSnapshot>,
    },
    CodemodeReported {
        command_id: String,
        codemode: Result<std::sync::Arc<wisp_protocol::events::CodemodeState>, String>,
    },
    SubagentsReported {
        command_id: String,
        subagents: Result<std::sync::Arc<wisp_protocol::events::SubagentsState>, String>,
    },
    McpStatusReported {
        command_id: String,
        status: discovery::McpReport,
    },
    /// Servers that were still connecting when the backend started have settled.
    McpStatusUpdated(discovery::McpReport),
    /// The session's background processes, running or ended, from `get_processes`.
    ProcessesReported {
        command_id: String,
        processes: Vec<background_processes::ProcessReport>,
    },
    /// One process's latest output, from `get_process_output`.
    ProcessOutputReported {
        command_id: String,
        output: std::sync::Arc<background_processes::ProcessOutput>,
    },
    /// A background process stopped on its own, during a run or between runs.
    ProcessEnded {
        process_id: String,
        command: String,
        state: crate::tool_cards::ProcessDisplayState,
        exit_code: Option<i32>,
        duration_ms: u64,
    },
    McpSnippetPreviewed {
        command_id: String,
        servers: discovery::McpPreviewReport,
    },
    /// Signing in needs the user in their browser at `authorization_url`.
    McpLoginStarted {
        command_id: String,
        name: String,
        authorization_url: String,
    },
    SessionStatsReported {
        command_id: String,
        stats: Box<wisp_protocol::events::SessionStats>,
    },
    ContextEstimated(wisp_protocol::events::ContextEstimated),
    CompactionStarted(wisp_protocol::events::CompactionStarted),
    CompactionCompleted(wisp_protocol::events::CompactionCompleted),
    MessageStarted {
        turn: u64,
    },
    MessageDelta {
        turn: u64,
        delta: String,
        content_kind: MessageContentKind,
    },
    WebSearch {
        turn: u64,
        search: crate::web_search::WebSearch,
    },
    MessageCompleted {
        turn: u64,
        content: String,
        cost: Option<crate::web_search::MessageCost>,
        output_tokens: Option<u64>,
    },
    /// Where the session's commands run and the branch checked out there.
    WorkspaceReported {
        cwd: String,
        git_branch: Option<String>,
        session_images_dir: Option<std::path::PathBuf>,
    },
    /// The session moved from `previous` to `cwd`; the transcript shows a divider after
    /// its last entry.
    DirectoryChanged {
        previous: String,
        cwd: String,
    },
    /// A run finished; its totals close the run's last reply.
    RunCompleted(crate::transcript::RunTotals),
    ToolCall(ToolCallInput),
    /// The tool a proxied call (on-demand MCP's `mcp_call`) runs, with its own arguments.
    ToolTargetResolved(ToolCallInput),
    ToolApprovalRequested(PendingApproval),
    /// An automatic grant never opens or closes a human approval overlay.
    ToolAutoApproved {
        call_id: String,
        note: Option<String>,
    },
    ToolApprovalReviewed {
        call_id: String,
        note: String,
    },
    ToolApprovalResolved {
        call_id: String,
        name: String,
        approved: bool,
        reason: Option<String>,
    },
    ToolResult(Box<ToolResultInput>),
    TrustRequested {
        request_id: String,
        project_path: String,
    },
    SettingsReloaded {
        command_id: String,
        report: Box<reload::ReloadReport>,
    },
    ProjectConfigApplied {
        provider: String,
        model: Option<String>,
        effort: Option<String>,
    },
    ConnectionCatalogReported {
        command_id: String,
        catalog: ConnectionCatalogSnapshot,
    },
    ModelCatalogReported {
        command_id: String,
        catalog: ModelCatalogSnapshot,
    },
    CommandCatalogReported {
        command_id: String,
        catalog: CommandCatalog,
    },
    StateReported {
        command_id: String,
        mode: AgentMode,
        web_search: bool,
        background_processes: Vec<background_processes::BackgroundProcess>,
    },
    Diagnostic(String),
    DeviceCodeReported {
        command_id: String,
        challenge: DeviceCodeChallenge,
    },
    DeviceCodeProgress {
        command_id: String,
        progress: DeviceCodeProgress,
    },
    QueueUpdated {
        steering: Vec<String>,
        follow_up: Vec<String>,
        /// Each message's image count, aligned with `steering` / `follow_up`; empty
        /// when none of them carries images.
        steering_image_counts: Vec<usize>,
        follow_up_image_counts: Vec<usize>,
    },
    QueueSnapshot(queue_management::Snapshot),
    QueueItemsRemoved {
        command_id: String,
        operation: QueueRemovalOperation,
        kind: Option<QueueKind>,
        steering: Vec<String>,
        follow_up: Vec<String>,
        /// Each removed message's images, aligned with `steering` / `follow_up`;
        /// empty when none of them carries images.
        steering_images: Vec<ComposerImages>,
        follow_up_images: Vec<ComposerImages>,
    },
    QueueMessageInjected {
        kind: QueueKind,
        content: String,
        /// Transcript lines for the message's images, one per image.
        images: Vec<String>,
        /// Stored image references for thumbnail rendering, when complete.
        image_parts: Vec<composer_images::TranscriptImage>,
    },
    SessionsReported {
        command_id: String,
        navigation: CatalogNavigation,
        sessions: Vec<SessionSummary>,
        selected_session: Option<SessionIdentity>,
    },
    SessionSelected {
        command_id: String,
        session: SessionIdentity,
    },
    SessionTitleGenerated(SessionIdentity),
    SessionNameChanged {
        command_id: String,
        changed: SessionNameChange,
    },
    SessionDeleted {
        command_id: String,
        deleted: SessionDeletion,
    },
    SessionCloned {
        command_id: String,
        derived: SessionDerivation,
    },
    SessionForked {
        command_id: String,
        derived: SessionDerivation,
    },
    SessionTreeReported {
        command_id: String,
        page: SessionTreePage,
    },
    SessionTreeNavigated {
        command_id: String,
        navigation: SessionTreeNavigation,
    },
    SessionTreeUnreverted {
        command_id: String,
        unreverted: SessionTreeUnrevert,
    },
    StartupHistoryPreview {
        lines: Vec<String>,
    },
    /// The reducer decides whether this wire page needs its own transcript.
    HistoryPageReceived {
        command_id: String,
        page: HistoryPage,
    },
    MessagesReported {
        command_id: String,
        messages: SessionMessages,
    },
    MessagesProjectionFailed {
        command_id: String,
        error: String,
    },
    CommandFinished {
        command_id: String,
        command_type: String,
        ok: bool,
        error: Option<String>,
    },
    ShellProgress {
        command_id: String,
        stdout_tail: String,
        stderr_tail: String,
        stdout_bytes: u64,
        stderr_bytes: u64,
    },
    ShellCompleted {
        command_id: String,
        command: String,
        exit_code: Option<i64>,
        output: String,
        truncated: bool,
        timed_out: bool,
        cancelled: bool,
        duration_ms: u64,
        error: Option<String>,
    },
    /// A run the backend started by itself, because a background process the agent
    /// asked to hear about stopped while the session was idle.
    WakeStarted {
        command_id: String,
    },
    Other {
        event_type: String,
    },
}

/// Which command a draft with images goes out as.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImageMessageTarget {
    Prompt,
    Steer,
    FollowUp,
}

#[derive(Clone, Debug, PartialEq)]
pub enum UiAction {
    Submit(String),
    SubmitPresented {
        content: String,
        presentation: String,
    },
    Init,
    LoadSkills,
    Plugin(crate::commands::PluginCommand),
    SetPluginMcpApproved {
        spec: String,
        server_name: String,
        approved: bool,
        expected: Option<wisp_protocol::events::McpServerLaunch>,
    },
    LoadMcpStatus,
    /// Parse a pasted MCP config snippet without saving it.
    PreviewMcpSnippet(SecretText),
    ChangeMcpServers(McpChange),
    /// Stop waiting for an MCP sign-in.
    CancelMcpSignIn,
    Permissions(Option<wisp_protocol::commands::PermissionMode>),
    /// Remove one saved per-project bash command-prefix allow rule.
    RevokeCommandRule(String),
    /// Read the codemode setting, or apply and save a new one.
    Codemode(Option<wisp_protocol::commands::CodemodeSetting>),
    /// Save the tool presentation without changing availability.
    CodemodePresentation(wisp_protocol::commands::CodemodePresentation),
    /// Read the subagents setting, or turn subagents on or off and save that.
    Subagents(Option<bool>),
    /// Choose the model fresh subagents use; `None` clears the choice.
    SubagentModel(Option<String>),
    SetProjectFilesOpen(bool),
    SetProjectFilesPanelOpen(bool),
    SetProjectFilesView {
        filter: bool,
        folders: Vec<String>,
    },
    RetryProjectFileDirectory(String),
    RefreshProjectFiles,
    LoadContext,
    SetGitDiffOpen(bool),
    RefreshGitDiff,
    /// The side panel appeared or went away, docked or as an overlay.
    SetSidePanelVisible(bool),
    ConfigureAutoCompaction(bool),
    Search(Option<bool>),
    ChangeDirectory(String),
    ReloadSettings,
    RunShell(String),
    /// `/kill`: stop a background process, by its `/ps` number or its id.
    StopBackgroundProcess(String),
    /// Move the newest running foreground shell command to the background.
    BackgroundRunningCommand,
    /// Read the session's background processes, running or ended.
    LoadBackgroundProcesses,
    /// Open the side panel's peek on this process, or close it with `None`.
    PeekProcess(Option<String>),
    /// Read the peeked process's latest output again, while it runs.
    PollProcessPeek,
    Compact(Option<String>),
    Steer(String),
    SteerPresented {
        content: String,
        presentation: String,
    },
    FollowUp(String),
    FollowUpPresented {
        content: String,
        presentation: String,
    },
    /// Send the draft with the images attached to it; text-only drafts use the
    /// variants above.
    SendWithImages {
        target: ImageMessageTarget,
        content: String,
        presentation: Option<String>,
        images: ComposerImages,
    },
    RestoreNewestQueueDraft,
    ManageQueue {
        operation: queue_management::Operation,
        expected_token: String,
    },
    RefreshQueueState,
    StartupHydration,
    OpenConnectionPanel,
    LoadConnectionCatalog,
    LoadModelCatalog,
    LoadCommandCatalog,
    LoadInitialMode,
    ConfigureMode(AgentMode),
    OpenModelPicker,
    ConfigureModel(ModelConfiguration),
    RejectModelRequest {
        command_id: String,
        error: String,
    },
    StoreApiKey {
        provider: String,
        api_key: ApiKey,
    },
    DisconnectProvider {
        provider: String,
    },
    BeginDeviceCode {
        provider: String,
    },
    CancelDeviceCode,
    LoadSessionCatalog,
    SearchSessionCatalog {
        query: String,
        cursor: Option<String>,
        read_only: bool,
    },
    SelectSession {
        session_id: String,
    },
    NewSession,
    SetSessionName(String),
    CloneSession,
    ForkSession {
        expected_active_leaf_id: Option<String>,
        entry_id: String,
    },
    LoadSessionTree {
        view: SessionTreeView,
        after_entry_id: Option<String>,
    },
    NavigateSessionTree {
        entry_id: String,
    },
    UnrevertSessionTree,
    RejectCommittedHydration {
        command_id: String,
        limit: usize,
    },
    RejectPostPromptSessionSync {
        command_id: String,
        limit: usize,
    },
    SkipStatsRefresh {
        command_id: String,
    },
    LoadOlderHistory,
    RecoverLiveHistory,
    LoadNewerHistory,
    ReloadLatestHistory,
    LoadExactDetail {
        target: crate::transcript::TranscriptEntryId,
    },
    ReleaseExactDetail,
    ApprovalDecision {
        call_id: String,
        approved: bool,
        reason: Option<String>,
        scope: Option<ApprovalScope>,
    },
    TrustDecision {
        request_id: String,
        trusted: bool,
        reason: Option<String>,
        transient: Option<bool>,
    },
    Cancel,
    BackendEvent(BackendEvent),
    TransportClosed {
        error: Option<String>,
    },
}

#[derive(Debug)]
pub enum UiEffect {
    SendCommand(WispTypedClientRpcCommands),
    RecordPromptHistory(String),
    SendSecretCommand(SecretCommand),
    ShowConnectionPanel(ConnectionCatalogSnapshot),
    ConnectionCatalogUpdated(ConnectionCatalogSnapshot),
    ShowModelPicker,
    ModelCatalogUpdated(ModelCatalogSnapshot),
    InvalidateModelCatalog,
    ModelCatalogUnavailable,
    ModelConfigurationApplied,
    CommandCatalogChanged,
    SkillCatalogChanged,
    PluginsSnapshotChanged,
    ConfirmPluginMcp {
        plugin_id: String,
        server_name: String,
        launch: wisp_protocol::events::McpServerLaunch,
    },
    ProjectFilesChanged,
    ModeConfigurationApplied,
    AutoCompactionConfigured,
    ShowDeviceCode(DeviceCodeChallenge),
    DeviceCodeProgress(DeviceCodeProgress),
    FinishDeviceCode,
    RestoreDraft {
        content: String,
        local_order: Option<u64>,
        images: ComposerImages,
    },
    SessionCatalogStarted(String),
    SessionCatalogFailed {
        command_id: String,
        error: String,
    },
    ShowSessionPicker {
        command_id: String,
        navigation: CatalogNavigation,
        sessions: Vec<SessionSummary>,
        selected_session_id: Option<String>,
    },
    ShowSessionTreePage {
        view: SessionTreeView,
        page: SessionTreePage,
        append: bool,
    },
    CloseSessionTree,
    RestoreSessionDraft(RestoredDraft),
    /// Remove attached images held by reference, which the newly selected session's
    /// image store may not have.
    DropStoredImages,
    SendCommittedHydration {
        command: WispTypedClientRpcCommands,
        session_id: String,
    },
    SendPostPromptSessionSync(WispTypedClientRpcCommands),
    ReplaceTranscript,
    HistoryWindowChanged {
        older: bool,
    },
    ReanchorTranscript {
        from: crate::transcript::TranscriptEntryId,
        to: crate::transcript::TranscriptEntryId,
    },
    HistoryRequestFailed,
    OpenExactDetail(crate::transcript::TranscriptEntryId),
    Notice(String),
    Diagnostic(String),
    RequestRender,
    Exit,
}

#[derive(Debug, Error)]
pub enum ReduceError {
    #[error("cannot submit a prompt while command {0:?} is active")]
    PromptAlreadyActive(String),
    #[error("no pending approval matches call {0:?}")]
    NoMatchingApproval(String),
    #[error("no pending trust request matches {0:?}")]
    NoMatchingTrust(String),
    #[error("invalid generated RPC command: {0}")]
    Protocol(#[from] ProtocolDecodeError),
    #[error("session operation is active")]
    SessionOperationActive,
}

pub fn reduce(
    state: &mut UiState,
    action: UiAction,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    let mut effects = match action {
        UiAction::ReloadSettings => Ok(reload::start(state, ids)?),
        UiAction::RunShell(command) => run_shell(state, command, ids),
        UiAction::LoadSkills => Ok(discovery::load_skills(state, ids)?),
        UiAction::Plugin(command) => Ok(plugins::start(state, command, ids)?),
        UiAction::SetPluginMcpApproved {
            spec,
            server_name,
            approved,
            expected,
        } => Ok(plugins::set_mcp_approved(
            state,
            spec,
            server_name,
            approved,
            expected,
            ids,
        )?),
        UiAction::LoadMcpStatus => Ok(discovery::load_mcp(state, ids)?),
        UiAction::PreviewMcpSnippet(snippet) => {
            Ok(discovery::preview_mcp_snippet(state, snippet, ids)?)
        }
        UiAction::ChangeMcpServers(change) => Ok(discovery::change_mcp(state, change, ids)?),
        UiAction::CancelMcpSignIn => Ok(discovery::cancel_mcp_sign_in(state, ids)?),
        UiAction::Permissions(mode) => Ok(discovery::permissions(state, mode, ids)?),
        UiAction::RevokeCommandRule(prefix) => {
            Ok(discovery::revoke_command_rule(state, &prefix, ids)?)
        }
        UiAction::Codemode(setting) => Ok(discovery::codemode(state, setting, ids)?),
        UiAction::CodemodePresentation(presentation) => {
            Ok(discovery::codemode_presentation(state, presentation, ids)?)
        }
        UiAction::Subagents(enabled) => Ok(discovery::subagents(state, enabled, ids)?),
        UiAction::SubagentModel(model) => {
            Ok(discovery::subagent_model(state, model.as_deref(), ids)?)
        }
        UiAction::SetProjectFilesOpen(open) => {
            state.project_files.set_open(open);
            Ok(vec![UiEffect::ProjectFilesChanged, UiEffect::RequestRender])
        }
        UiAction::SetProjectFilesPanelOpen(panel) => {
            state.project_files.set_panel(panel);
            Ok(vec![UiEffect::ProjectFilesChanged, UiEffect::RequestRender])
        }
        UiAction::SetProjectFilesView { filter, folders } => {
            state.project_files.set_view(filter, folders);
            Ok(vec![UiEffect::RequestRender])
        }
        UiAction::RetryProjectFileDirectory(path) => {
            state.project_files.retry_directory(path);
            Ok(vec![UiEffect::RequestRender])
        }
        UiAction::RefreshProjectFiles => {
            state.project_files.refresh();
            state.git_diff.refresh();
            Ok(vec![UiEffect::ProjectFilesChanged, UiEffect::RequestRender])
        }
        UiAction::SetGitDiffOpen(open) => {
            state.git_diff.set_open(open);
            Ok(vec![UiEffect::RequestRender])
        }
        UiAction::RefreshGitDiff => {
            state.git_diff.refresh();
            Ok(vec![UiEffect::RequestRender])
        }
        UiAction::SetSidePanelVisible(visible) => Ok(set_side_panel_visible(state, visible, ids)?),
        UiAction::LoadContext => Ok(context::request(state)),
        UiAction::Search(enabled) => Ok(command_controls::search(state, enabled, ids)?),
        UiAction::ChangeDirectory(path) => Ok(working_directory::change(state, path, ids)?),
        UiAction::StopBackgroundProcess(target) => {
            Ok(background_processes::stop(state, &target, ids)?)
        }
        UiAction::BackgroundRunningCommand => Ok(background_processes::move_running(state, ids)?),
        UiAction::LoadBackgroundProcesses => Ok(background_processes::load(state, ids)?),
        UiAction::PeekProcess(process_id) => {
            Ok(background_processes::set_peek(state, process_id, ids)?)
        }
        UiAction::PollProcessPeek => Ok(background_processes::poll_peek(state, ids)?),
        UiAction::ConfigureAutoCompaction(enabled) => {
            Ok(context::configure_auto(state, enabled, ids)?)
        }
        UiAction::Compact(instructions) => Ok(context::compact(state, instructions, ids)?),
        UiAction::Submit(content) => submit(state, content, None, &ComposerImages::default(), ids),
        UiAction::SubmitPresented {
            content,
            presentation,
        } => submit(
            state,
            content,
            Some(presentation),
            &ComposerImages::default(),
            ids,
        ),
        UiAction::Init => init_project(state, ids),
        UiAction::Steer(content) => queue_submission(
            state,
            QueueKind::Steering,
            content,
            None,
            &ComposerImages::default(),
            ids,
        ),
        UiAction::SteerPresented {
            content,
            presentation,
        } => queue_submission(
            state,
            QueueKind::Steering,
            content,
            Some(presentation),
            &ComposerImages::default(),
            ids,
        ),
        UiAction::FollowUp(content) => queue_submission(
            state,
            QueueKind::FollowUp,
            content,
            None,
            &ComposerImages::default(),
            ids,
        ),
        UiAction::FollowUpPresented {
            content,
            presentation,
        } => queue_submission(
            state,
            QueueKind::FollowUp,
            content,
            Some(presentation),
            &ComposerImages::default(),
            ids,
        ),
        UiAction::SendWithImages {
            target,
            content,
            presentation,
            images,
        } => match target {
            ImageMessageTarget::Prompt => submit(state, content, presentation, &images, ids),
            ImageMessageTarget::Steer => queue_submission(
                state,
                QueueKind::Steering,
                content,
                presentation,
                &images,
                ids,
            ),
            ImageMessageTarget::FollowUp => queue_submission(
                state,
                QueueKind::FollowUp,
                content,
                presentation,
                &images,
                ids,
            ),
        },
        UiAction::RestoreNewestQueueDraft => restore_newest_queue_draft(state, ids),
        UiAction::RefreshQueueState => refresh_queue_state(state, ids),
        UiAction::ManageQueue {
            operation,
            expected_token,
        } => queue_management::request(state, operation, expected_token, ids),
        UiAction::StartupHydration => start_startup_hydration(state, ids),
        UiAction::OpenConnectionPanel => Ok(vec![
            UiEffect::ShowConnectionPanel(state.connection_catalog.clone()),
            UiEffect::RequestRender,
        ]),
        UiAction::LoadConnectionCatalog => load_connection_catalog(state, ids),
        UiAction::LoadCommandCatalog => Ok(command_controls::load_catalog(state, ids)?),
        UiAction::LoadInitialMode => Ok(command_controls::load_mode(state, ids)?),
        UiAction::ConfigureMode(mode) => Ok(command_controls::configure_mode(state, mode, ids)?),
        UiAction::LoadModelCatalog => Ok(model_selection::load(state, ids)?),
        UiAction::OpenModelPicker => Ok(model_selection::open(state, ids)?),
        UiAction::ConfigureModel(configuration) => {
            Ok(model_selection::configure(state, configuration, ids)?)
        }
        UiAction::RejectModelRequest { command_id, error } => {
            Ok(model_selection::reject(state, &command_id, error))
        }
        UiAction::StoreApiKey { provider, api_key } => store_api_key(state, provider, api_key, ids),
        UiAction::DisconnectProvider { provider } => disconnect_provider(state, provider, ids),
        UiAction::BeginDeviceCode { provider } => begin_device_code(state, provider, ids),
        UiAction::CancelDeviceCode => cancel_device_code(state, ids),
        UiAction::LoadSessionCatalog => session_catalog::load(state, ids, "", None, false),
        UiAction::SearchSessionCatalog {
            query,
            cursor,
            read_only,
        } => session_catalog::load(state, ids, &query, cursor.as_deref(), read_only),
        UiAction::SelectSession { session_id } => select_session(state, session_id, ids),
        UiAction::NewSession => new_session(state, ids),
        UiAction::SetSessionName(name) => set_session_name(state, name, ids),
        UiAction::CloneSession => clone_session(state, ids),
        UiAction::ForkSession {
            entry_id,
            expected_active_leaf_id,
        } => fork_session(state, entry_id, expected_active_leaf_id, ids),
        UiAction::LoadSessionTree {
            view,
            after_entry_id,
        } => load_session_tree(state, view, after_entry_id, ids),
        UiAction::NavigateSessionTree { entry_id } => navigate_session_tree(state, entry_id, ids),
        UiAction::UnrevertSessionTree => unrevert_session_tree(state, ids),
        UiAction::RejectCommittedHydration { command_id, limit } => {
            reject_committed_hydration(state, &command_id, limit)
        }
        UiAction::RejectPostPromptSessionSync { command_id, limit } => {
            reject_post_prompt_session_sync(state, &command_id, limit)
        }
        UiAction::SkipStatsRefresh { command_id } => Ok(context::skip(state, &command_id, ids)?),
        UiAction::RecoverLiveHistory => recover_live_history(state, ids),
        UiAction::LoadOlderHistory => load_older_history(state, ids),
        UiAction::LoadNewerHistory => load_newer_history(state, ids),
        UiAction::ReloadLatestHistory => reload_latest_history(state, ids),
        UiAction::LoadExactDetail { target } => load_exact_detail(state, target, ids),
        UiAction::ReleaseExactDetail => {
            state.history.active_exact_detail = None;
            Ok(vec![UiEffect::RequestRender])
        }
        UiAction::ApprovalDecision {
            call_id,
            approved,
            reason,
            scope,
        } => answer_approval(state, call_id, approved, reason, scope, ids),
        UiAction::TrustDecision {
            request_id,
            trusted,
            reason,
            transient,
        } => answer_trust(state, request_id, trusted, reason, transient, ids),
        UiAction::Cancel => cancel(state, ids),
        UiAction::BackendEvent(event) => Ok(handle_backend_event(state, event, ids)?),
        UiAction::TransportClosed { .. } => Ok(close_transport(state)),
    }?;
    effects.extend(context::refresh_if_ready(state, ids)?);
    effects.extend(project_files::refresh_if_ready(state, ids)?);
    effects.extend(git_diff::refresh_if_ready(state, ids)?);
    Ok(effects)
}

/// Settles everything still waiting on the backend once its event stream
/// closes, then exits.
fn close_transport(state: &mut UiState) -> Vec<UiEffect> {
    state.context.close();
    state.skills.close();
    state.plugins.close();
    state.mcp.close();
    state.mcp_preview.close();
    state.permissions.close();
    state.codemode.close();
    state.pending_codemode_presentation = None;
    state.subagents.close();
    state.project_files.close();
    state.git_diff.close();
    state.model_operation = None;
    state.mode_change = None;
    state.mode_read = None;
    state.search_read = None;
    state.search_change = None;
    state.directory_change = None;
    state.command_catalog_read = None;
    state.active_user_shell = None;
    state.clear_attached_shell_outputs();
    state.recent_shell_outputs.clear();
    state.queue.clear_local_presentations();
    for pending in state.pending_queue_submissions.values_mut() {
        pending.local_display = None;
    }
    state.view_status = ViewStatus::Error;
    state.transcript.finish_active_response();
    state
        .transcript
        .settle_unresolved_tools("event stream closed");
    vec![UiEffect::RequestRender, UiEffect::Exit]
}

fn submit(
    state: &mut UiState,
    content: String,
    local_display: Option<String>,
    images: &ComposerImages,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    // The backend would hold the prompt until the browser returns, for minutes.
    if state.mcp_sign_in.is_some() {
        return Ok(vec![
            UiEffect::Notice(
                "Finish signing in to the MCP server first, or cancel it with Esc in /mcp.".into(),
            ),
            UiEffect::RequestRender,
        ]);
    }
    if state.configuration_active() {
        return Ok(vec![
            UiEffect::Notice("Wait for configuration to finish.".into()),
            UiEffect::RequestRender,
        ]);
    }
    if content.trim().is_empty() && images.is_empty() && state.attached_shell_outputs.is_empty() {
        return Ok(Vec::new());
    }
    if session_sync_pending(state) {
        return Ok(vec![
            UiEffect::Notice("Wait for the current session metadata refresh to finish.".into()),
            UiEffect::RequestRender,
        ]);
    }
    if state.session_operation.is_some() {
        return Err(ReduceError::SessionOperationActive);
    }
    if state.history_request.is_some() {
        return Ok(vec![
            UiEffect::Notice("Wait for the current history request to finish.".into()),
            UiEffect::RequestRender,
        ]);
    }
    if let Some(current) = &state.current_command {
        return Err(ReduceError::PromptAlreadyActive(current.id.clone()));
    }
    let (wire_content, composed_display) =
        state.compose_prompt_with_shell_outputs(&content, local_display.as_deref());
    let id = ids.next_id(CommandKind::Prompt);
    let command = WispTypedClientRpcCommands::prompt_with_attachments(
        &id,
        &wire_content,
        &images.wire_images(),
        state
            .saved_session_attachment
            .as_ref()
            .map(|source| source.session_id.as_str()),
    )?;
    state.saved_session_attachment = None;
    state.clear_attached_shell_outputs();
    state.last_command_error = None;
    state.last_command_failed = false;
    state.view_status = ViewStatus::Running;
    state.interaction_status = InteractionStatus::Running;
    state.current_command = Some(ActiveCommand {
        id,
        command_type: ActiveCommandType::Prompt,
    });
    state.pending_approval = None;
    state.cancel_requested = false;
    state.context.operation_started();
    let local_display = display_with_images(&wire_content, composed_display, images);
    let prompt = state.transcript.append_prompt_with_images(
        wire_content,
        local_display,
        images.transcript_images(),
    );
    state.run_progress = Some(RunProgress::new(prompt));
    state.finished_run_cost = None;
    let mut effects = vec![UiEffect::SendCommand(command)];
    // An image- or shell-only prompt has no typed text worth recalling from history.
    if !content.trim().is_empty() {
        effects.push(UiEffect::RecordPromptHistory(content));
    }
    effects.push(UiEffect::RequestRender);
    Ok(effects)
}

/// The transcript text for a sent message: its own display, then its image lines.
fn display_with_images(
    content: &str,
    local_display: Option<String>,
    images: &ComposerImages,
) -> Option<String> {
    if images.is_empty() {
        return local_display;
    }
    let base = local_display.as_deref().unwrap_or(content);
    Some(composer_images::with_image_lines(
        base,
        &images.transcript_lines(),
    ))
}

/// Keep what the side panel shows loaded while it is on screen: the changed files
/// follow it, and MCP status and the permission mode are read each time it appears.
fn set_side_panel_visible(
    state: &mut UiState,
    visible: bool,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ProtocolDecodeError> {
    if state.side_panel_visible == visible {
        return Ok(Vec::new());
    }
    state.side_panel_visible = visible;
    state.git_diff.set_panel(visible);
    let mut effects = vec![UiEffect::RequestRender];
    if visible {
        effects.extend(discovery::load_mcp(state, ids)?);
        effects.extend(plugins::load_passive(state, ids)?);
        effects.extend(discovery::permissions(state, None, ids)?);
        effects.extend(discovery::codemode(state, None, ids)?);
    }
    Ok(effects)
}

fn run_shell(
    state: &mut UiState,
    command_text: String,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    if state.mcp_sign_in.is_some() {
        return Ok(vec![
            UiEffect::Notice(
                "Finish signing in to the MCP server first, or cancel it with Esc in /mcp.".into(),
            ),
            UiEffect::RequestRender,
        ]);
    }
    if state.configuration_active() {
        return Ok(vec![
            UiEffect::Notice("Wait for configuration to finish.".into()),
            UiEffect::RequestRender,
        ]);
    }
    if session_sync_pending(state) {
        return Ok(vec![
            UiEffect::Notice("Wait for the current session metadata refresh to finish.".into()),
            UiEffect::RequestRender,
        ]);
    }
    if state.session_operation.is_some() {
        return Err(ReduceError::SessionOperationActive);
    }
    if state.history_request.is_some() {
        return Ok(vec![
            UiEffect::Notice("Wait for the current history request to finish.".into()),
            UiEffect::RequestRender,
        ]);
    }
    if let Some(current) = &state.current_command {
        return Err(ReduceError::PromptAlreadyActive(current.id.clone()));
    }
    let trimmed = command_text.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let id = ids.next_id(CommandKind::RunShell);
    let rpc = WispTypedClientRpcCommands::run_shell(&id, trimmed)?;
    state.last_command_error = None;
    state.last_command_failed = false;
    state.view_status = ViewStatus::Running;
    state.interaction_status = InteractionStatus::Running;
    state.current_command = Some(ActiveCommand {
        id: id.clone(),
        command_type: ActiveCommandType::RunShell,
    });
    state.pending_approval = None;
    state.cancel_requested = false;
    let entry_id = state.transcript.append_user_shell_command(&id, trimmed);
    state.active_user_shell = Some(ActiveUserShell {
        command_id: id,
        command: trimmed.to_owned(),
        entry_id,
        progress_sequence: 0,
    });
    Ok(vec![
        UiEffect::SendCommand(rpc),
        UiEffect::RecordPromptHistory(format!("!{trimmed}")),
        UiEffect::RequestRender,
    ])
}

fn init_project(
    state: &mut UiState,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    if !state.can_select_model() {
        return Ok(vec![
            UiEffect::Notice(
                "Wait for the current operation before initializing the project.".into(),
            ),
            UiEffect::RequestRender,
        ]);
    }
    let id = ids.next_id(CommandKind::Init);
    let command = WispTypedClientRpcCommands::init(&id)?;
    state.last_command_error = None;
    state.last_command_failed = false;
    state.view_status = ViewStatus::Running;
    state.interaction_status = InteractionStatus::Running;
    state.current_command = Some(ActiveCommand {
        id,
        command_type: ActiveCommandType::Init,
    });
    state.pending_approval = None;
    state.cancel_requested = false;
    state.context.operation_started();
    let prompt = state.transcript.append_prompt("/init".into());
    state.run_progress = Some(RunProgress::new(prompt));
    state.finished_run_cost = None;
    Ok(vec![
        UiEffect::SendCommand(command),
        UiEffect::RequestRender,
    ])
}

fn queue_submission(
    state: &mut UiState,
    kind: QueueKind,
    content: String,
    local_display: Option<String>,
    images: &ComposerImages,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    let (wire_content, composed_display) =
        state.compose_prompt_with_shell_outputs(&content, local_display.as_deref());
    if let Err(error) = state.queue_submission_preflight(&wire_content, !images.is_empty()) {
        return Ok(vec![
            UiEffect::Notice(error.notice().into()),
            UiEffect::RequestRender,
        ]);
    }
    let id = ids.next_id(match kind {
        QueueKind::Steering => CommandKind::Steer,
        QueueKind::FollowUp => CommandKind::FollowUp,
    });
    let encoded = images.wire_images();
    let command = match kind {
        QueueKind::Steering => {
            WispTypedClientRpcCommands::steer_with_images(&id, &wire_content, &encoded)?
        }
        QueueKind::FollowUp => {
            WispTypedClientRpcCommands::follow_up_with_images(&id, &wire_content, &encoded)?
        }
    };
    state.clear_attached_shell_outputs();
    let local_order = state.next_queue_order;
    state.next_queue_order = state
        .next_queue_order
        .checked_add(1)
        .expect("queue submission order exhausted");
    state.pending_queue_submissions.insert(
        id,
        PendingQueueSubmission {
            kind,
            content: wire_content,
            images: images.clone(),
            local_display: composed_display,
            local_order,
            observed_queue_update: false,
            completion: None,
        },
    );
    enforce_queue_echo_presentation_budget(state);
    Ok(vec![
        UiEffect::SendCommand(command),
        UiEffect::RequestRender,
    ])
}

fn restore_newest_queue_draft(
    state: &mut UiState,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    if state.pending_queue_restore.is_some() {
        return Ok(vec![
            UiEffect::Notice("A queued item is already being restored.".into()),
            UiEffect::RequestRender,
        ]);
    }
    let Some(kind) = state.queue.newest_kind() else {
        return Ok(vec![
            UiEffect::Notice("No queued steering or follow-up to restore.".into()),
            UiEffect::RequestRender,
        ]);
    };
    let Some(token) = state.queue.management.token.clone() else {
        return Ok(vec![
            UiEffect::Notice("Refresh queues before restoring a queued item.".into()),
            queue_state_effect(state, ids)?,
            UiEffect::RequestRender,
        ]);
    };
    queue_management::request(
        state,
        queue_management::Operation::Restore(kind),
        token,
        ids,
    )
}

fn restore_queue_draft(
    state: &mut UiState,
    kind: QueueKind,
    token: &str,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    if state.queue.messages(kind).is_empty() {
        return Ok(vec![
            UiEffect::Notice("No queued item to restore.".into()),
            UiEffect::RequestRender,
        ]);
    }
    let id = ids.next_id(CommandKind::PopQueue);
    let command = WispTypedClientRpcCommands::guarded_pop_queue(&id, kind, token)?;
    state.pending_queue_restore = Some(PendingQueueRestore {
        command_id: id,
        kind,
        removal_received: false,
        removed_content: None,
        removed_images: ComposerImages::default(),
        completion: None,
    });
    Ok(vec![
        UiEffect::SendCommand(command),
        UiEffect::RequestRender,
    ])
}

fn refresh_queue_state(
    state: &mut UiState,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    if state.queue.management.refresh.is_some() {
        return Ok(vec![UiEffect::RequestRender]);
    }
    state.queue.management.error = None;
    Ok(vec![
        queue_state_effect(state, ids)?,
        UiEffect::RequestRender,
    ])
}

fn queue_state_effect(
    state: &mut UiState,
    ids: &mut impl CommandIdSource,
) -> Result<UiEffect, ProtocolDecodeError> {
    let id = ids.next_id(CommandKind::GetQueueState);
    state.queue.management.refresh = Some(id.clone());
    Ok(UiEffect::SendCommand(
        WispTypedClientRpcCommands::get_queue_state(&id)?,
    ))
}

fn clear_queue_cache(state: &mut UiState) {
    state.queue = QueueState::default();
    state.pending_queue_submissions.clear();
    state.pending_queue_restore = None;
}

enum QueueEchoPresentationLocation {
    Queued { kind: QueueKind, identity: u64 },
    Pending { command_id: String },
}

fn enforce_queue_echo_presentation_budget(state: &mut UiState) {
    loop {
        let mut retained_count = 0usize;
        let mut retained_bytes = 0usize;
        let mut oldest: Option<(u64, QueueEchoPresentationLocation)> = None;
        for (kind, message) in state
            .queue
            .steering
            .iter()
            .map(|message| (QueueKind::Steering, message))
            .chain(
                state
                    .queue
                    .follow_up
                    .iter()
                    .map(|message| (QueueKind::FollowUp, message)),
            )
        {
            let Some(display) = message.local_display.as_ref() else {
                continue;
            };
            retained_count = retained_count.saturating_add(1);
            retained_bytes = retained_bytes
                .saturating_add(message.content.len())
                .saturating_add(display.len());
            let order = message.local_order.unwrap_or(u64::MAX);
            if oldest.as_ref().is_none_or(|(oldest, _)| order < *oldest) {
                oldest = Some((
                    order,
                    QueueEchoPresentationLocation::Queued {
                        kind,
                        identity: message.identity,
                    },
                ));
            }
        }
        for (command_id, pending) in &state.pending_queue_submissions {
            let Some(display) = pending.local_display.as_ref() else {
                continue;
            };
            retained_count = retained_count.saturating_add(1);
            retained_bytes = retained_bytes
                .saturating_add(pending.content.len())
                .saturating_add(display.len());
            if oldest
                .as_ref()
                .is_none_or(|(oldest, _)| pending.local_order < *oldest)
            {
                oldest = Some((
                    pending.local_order,
                    QueueEchoPresentationLocation::Pending {
                        command_id: command_id.clone(),
                    },
                ));
            }
        }
        if retained_count <= QUEUE_ECHO_PRESENTATION_LIMIT
            && retained_bytes <= QUEUE_ECHO_PRESENTATION_BYTES_LIMIT
        {
            break;
        }
        let Some((_, oldest)) = oldest else {
            break;
        };
        match oldest {
            QueueEchoPresentationLocation::Queued { kind, identity } => {
                if let Some(message) = state
                    .queue
                    .messages_mut(kind)
                    .iter_mut()
                    .find(|message| message.identity == identity)
                {
                    message.local_display = None;
                }
            }
            QueueEchoPresentationLocation::Pending { command_id } => {
                if let Some(pending) = state.pending_queue_submissions.get_mut(&command_id) {
                    pending.local_display = None;
                }
            }
        }
    }
}

fn begin_session_operation(state: &UiState) -> Result<Option<Vec<UiEffect>>, ReduceError> {
    if state.configuration_active() {
        return Ok(Some(vec![
            UiEffect::Notice("Wait for configuration to finish.".into()),
            UiEffect::RequestRender,
        ]));
    }
    if session_sync_pending(state) {
        return Ok(Some(vec![
            UiEffect::Notice("Wait for the current session metadata refresh to finish.".into()),
            UiEffect::RequestRender,
        ]));
    }
    if state.history_request.is_some() {
        return Ok(Some(vec![
            UiEffect::Notice("Wait for the current history request to finish.".into()),
            UiEffect::RequestRender,
        ]));
    }
    if state.session_operation.is_some() {
        return Err(ReduceError::SessionOperationActive);
    }
    if let Some(current) = &state.current_command {
        return Err(ReduceError::PromptAlreadyActive(current.id.clone()));
    }
    Ok(None)
}

fn start_startup_hydration(
    state: &mut UiState,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    if let Some(effects) = begin_session_operation(state)? {
        return Ok(effects);
    }
    let id = ids.next_id(CommandKind::GetMessages);
    let command = WispTypedClientRpcCommands::get_messages(&id, None)?;
    state.input_ready = false;
    state.session_operation = Some(SessionOperation::StartupHydration {
        initial_excerpt: Vec::new(),
        command_id: id,
        report: None,
        loaded: None,
        completion: None,
    });
    let mut effects = vec![UiEffect::SendCommand(command)];
    // History replays no process events, so the backend lists what still runs.
    effects.extend(background_processes::reload(state, ids)?);
    effects.push(UiEffect::RequestRender);
    Ok(effects)
}

fn connection_busy() -> Vec<UiEffect> {
    vec![
        UiEffect::Notice("Wait for the current connection request to finish.".into()),
        UiEffect::RequestRender,
    ]
}

fn valid_connection_provider(provider: &str) -> bool {
    !provider.is_empty() && provider.len() <= 128
}

fn connection_provider_error() -> Vec<UiEffect> {
    vec![
        UiEffect::Notice("Provider ID is empty or exceeds the 128-byte limit.".into()),
        UiEffect::RequestRender,
    ]
}

fn start_connection_catalog(
    state: &mut UiState,
    ids: &mut impl CommandIdSource,
) -> Result<UiEffect, ProtocolDecodeError> {
    let id = ids.next_id(CommandKind::GetConnectionCatalog);
    let command = WispTypedClientRpcCommands::get_connection_catalog(&id)?;
    state.connection_operation = Some(ConnectionOperation::Catalog {
        command_id: id,
        command_type: "get_connection_catalog",
        report: None,
        completion: None,
    });
    Ok(UiEffect::SendCommand(command))
}

fn load_connection_catalog(
    state: &mut UiState,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    if state.connection_operation.is_some() {
        return Ok(connection_busy());
    }
    Ok(vec![
        start_connection_catalog(state, ids)?,
        UiEffect::RequestRender,
    ])
}

fn reload_connection_catalog_after_configuration(
    state: &mut UiState,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ProtocolDecodeError> {
    if state.connection_operation.is_some() {
        state.connection_catalog_reload_pending = true;
        return Ok(vec![UiEffect::RequestRender]);
    }
    state.connection_catalog_reload_pending = false;
    let empty = ConnectionCatalogSnapshot {
        providers: Vec::new(),
    };
    state.connection_catalog = empty.clone();
    Ok(vec![
        start_connection_catalog(state, ids)?,
        UiEffect::ConnectionCatalogUpdated(empty),
        UiEffect::RequestRender,
    ])
}

fn store_api_key(
    state: &mut UiState,
    provider: String,
    api_key: ApiKey,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    if state.connection_operation.is_some() {
        return Ok(connection_busy());
    }
    if !valid_connection_provider(&provider) {
        return Ok(connection_provider_error());
    }
    let id = ids.next_id(CommandKind::StoreApiKey);
    let command = WispTypedClientRpcCommands::store_api_key(&id, &provider, api_key.as_str())?;
    drop(api_key);
    state.connection_operation = Some(ConnectionOperation::Catalog {
        command_id: id,
        command_type: "store_api_key",
        report: None,
        completion: None,
    });
    Ok(vec![
        UiEffect::SendSecretCommand(SecretCommand(command)),
        UiEffect::RequestRender,
    ])
}

fn disconnect_provider(
    state: &mut UiState,
    provider: String,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    if state.connection_operation.is_some() {
        return Ok(connection_busy());
    }
    if !valid_connection_provider(&provider) {
        return Ok(connection_provider_error());
    }
    let id = ids.next_id(CommandKind::DisconnectProvider);
    let command = WispTypedClientRpcCommands::disconnect_provider(&id, &provider)?;
    state.connection_operation = Some(ConnectionOperation::Catalog {
        command_id: id,
        command_type: "disconnect_provider",
        report: None,
        completion: None,
    });
    Ok(vec![
        UiEffect::SendCommand(command),
        UiEffect::RequestRender,
    ])
}

fn begin_device_code(
    state: &mut UiState,
    provider: String,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    if state.connection_operation.is_some() {
        return Ok(connection_busy());
    }
    if !valid_connection_provider(&provider) {
        return Ok(connection_provider_error());
    }
    let id = ids.next_id(CommandKind::BeginDeviceCode);
    let command = WispTypedClientRpcCommands::begin_device_code(&id, &provider)?;
    state.connection_operation = Some(ConnectionOperation::DeviceCode {
        command_id: id,
        provider,
        report: None,
        challenge: None,
        progress: None,
        completion: None,
        cancel_requested: false,
    });
    Ok(vec![
        UiEffect::SendCommand(command),
        UiEffect::RequestRender,
    ])
}

fn cancel_device_code(
    state: &mut UiState,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    let Some(target_id) =
        state
            .connection_operation
            .as_ref()
            .and_then(|operation| match operation {
                ConnectionOperation::DeviceCode {
                    command_id,
                    cancel_requested: false,
                    ..
                } => Some(command_id.clone()),
                _ => None,
            })
    else {
        return Ok(Vec::new());
    };
    let id = ids.next_id(CommandKind::Cancel);
    let command = WispTypedClientRpcCommands::cancel(&id, &target_id)?;
    if let Some(ConnectionOperation::DeviceCode {
        cancel_requested, ..
    }) = state.connection_operation.as_mut()
    {
        *cancel_requested = true;
    }
    Ok(vec![
        UiEffect::SendCommand(command),
        UiEffect::RequestRender,
    ])
}

fn select_session(
    state: &mut UiState,
    session_id: String,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    if !valid_session_id(&session_id) {
        return Ok(vec![
            UiEffect::Notice("Session ID is empty or exceeds the 4096-byte limit.".into()),
            UiEffect::RequestRender,
        ]);
    }
    if let Some(effects) = begin_session_operation(state)? {
        return Ok(effects);
    }
    let id = ids.next_id(CommandKind::SelectSession);
    let command = WispTypedClientRpcCommands::select_session(&id, &session_id)?;
    state.input_ready = false;
    state.session_operation = Some(SessionOperation::SelectingSession {
        command_id: id,
        requested_session_id: session_id,
        selected: None,
        completion: None,
    });
    Ok(vec![
        UiEffect::SendCommand(command),
        UiEffect::CloseSessionTree,
        UiEffect::RequestRender,
    ])
}

fn new_session(
    state: &mut UiState,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    if let Some(effects) = begin_session_operation(state)? {
        return Ok(effects);
    }
    let id = ids.next_id(CommandKind::NewSession);
    let command = WispTypedClientRpcCommands::new_session(&id)?;
    state.input_ready = false;
    state.session_operation = Some(SessionOperation::CreatingSession { command_id: id });
    Ok(vec![
        UiEffect::SendCommand(command),
        UiEffect::CloseSessionTree,
        UiEffect::RequestRender,
    ])
}

fn selected_session(state: &UiState) -> Result<&SessionIdentity, Vec<UiEffect>> {
    if session_sync_pending(state) {
        return Err(vec![
            UiEffect::Notice("Wait for the current session metadata refresh to finish.".into()),
            UiEffect::RequestRender,
        ]);
    }
    state.selected_session.as_ref().ok_or_else(|| {
        vec![
            UiEffect::Notice("No persisted session is selected.".into()),
            UiEffect::RequestRender,
        ]
    })
}

fn set_session_name(
    state: &mut UiState,
    name: String,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    if let Err(effects) = selected_session(state) {
        return Ok(effects);
    }
    if let Some(effects) = begin_session_operation(state)? {
        return Ok(effects);
    }
    let id = ids.next_id(CommandKind::SetSessionName);
    let command = WispTypedClientRpcCommands::set_session_name(&id, &name)?;
    state.input_ready = false;
    state.session_operation = Some(SessionOperation::NamingSession {
        command_id: id,
        changed: None,
        completion: None,
    });
    Ok(vec![
        UiEffect::SendCommand(command),
        UiEffect::CloseSessionTree,
        UiEffect::RequestRender,
    ])
}

fn clone_session(
    state: &mut UiState,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    if let Err(effects) = selected_session(state) {
        return Ok(effects);
    }
    if let Some(effects) = begin_session_operation(state)? {
        return Ok(effects);
    }
    let id = ids.next_id(CommandKind::CloneSession);
    let command = WispTypedClientRpcCommands::clone_session(&id)?;
    state.input_ready = false;
    state.session_operation = Some(SessionOperation::CloningSession {
        command_id: id,
        derived: None,
        completion: None,
    });
    Ok(vec![
        UiEffect::SendCommand(command),
        UiEffect::CloseSessionTree,
        UiEffect::RequestRender,
    ])
}

fn fork_session(
    state: &mut UiState,
    entry_id: String,
    expected_active_leaf_id: Option<String>,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    if !valid_session_id(&entry_id) {
        return Ok(vec![
            UiEffect::Notice("Tree entry ID is empty or exceeds the 4096-byte limit.".into()),
            UiEffect::RequestRender,
        ]);
    }
    if let Err(effects) = selected_session(state) {
        return Ok(effects);
    }
    if let Some(effects) = begin_session_operation(state)? {
        return Ok(effects);
    }
    if expected_active_leaf_id.is_some() && expected_active_leaf_id != state.history.active_leaf_id
    {
        return Ok(vec![
            UiEffect::Notice("The branch changed. Reopen rewind to select a prompt.".into()),
            UiEffect::RequestRender,
        ]);
    }
    let id = ids.next_id(CommandKind::ForkSession);
    let command = WispTypedClientRpcCommands::fork_session_at_leaf(
        &id,
        &entry_id,
        expected_active_leaf_id.as_deref(),
    )?;
    state.input_ready = false;
    state.session_operation = Some(SessionOperation::ForkingSession {
        command_id: id,
        requested_entry_id: entry_id,
        derived: None,
        completion: None,
    });
    Ok(vec![
        UiEffect::SendCommand(command),
        UiEffect::CloseSessionTree,
        UiEffect::RequestRender,
    ])
}

fn load_session_tree(
    state: &mut UiState,
    view: SessionTreeView,
    after_entry_id: Option<String>,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    if after_entry_id
        .as_deref()
        .is_some_and(|entry_id| !valid_session_id(entry_id))
    {
        return Ok(vec![
            UiEffect::Notice("Tree cursor is empty or exceeds the 4096-byte limit.".into()),
            UiEffect::RequestRender,
        ]);
    }
    if let Err(effects) = selected_session(state) {
        return Ok(effects);
    }
    if let Some(effects) = begin_session_operation(state)? {
        return Ok(effects);
    }
    let id = ids.next_id(CommandKind::GetSessionTree);
    let command =
        WispTypedClientRpcCommands::session_tree_page(&id, after_entry_id.as_deref(), view)?;
    state.input_ready = false;
    state.session_operation = Some(SessionOperation::LoadingTree {
        view,
        command_id: id,
        after_entry_id,
        page: None,
        completion: None,
    });
    Ok(vec![
        UiEffect::SendCommand(command),
        UiEffect::RequestRender,
    ])
}

fn navigate_session_tree(
    state: &mut UiState,
    entry_id: String,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    if !valid_session_id(&entry_id) {
        return Ok(vec![
            UiEffect::Notice("Tree entry ID is empty or exceeds the 4096-byte limit.".into()),
            UiEffect::RequestRender,
        ]);
    }
    if let Err(effects) = selected_session(state) {
        return Ok(effects);
    }
    if let Some(effects) = begin_session_operation(state)? {
        return Ok(effects);
    }
    let id = ids.next_id(CommandKind::NavigateSessionTree);
    let command = WispTypedClientRpcCommands::navigate_session_tree(&id, &entry_id)?;
    state.input_ready = false;
    state.session_operation = Some(SessionOperation::NavigatingTree {
        command_id: id,
        requested_entry_id: entry_id,
        navigation: None,
        completion: None,
    });
    Ok(vec![
        UiEffect::SendCommand(command),
        UiEffect::CloseSessionTree,
        UiEffect::RequestRender,
    ])
}

fn unrevert_session_tree(
    state: &mut UiState,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    if let Err(effects) = selected_session(state) {
        return Ok(effects);
    }
    if let Some(effects) = begin_session_operation(state)? {
        return Ok(effects);
    }
    let id = ids.next_id(CommandKind::UnrevertSessionTree);
    let command = WispTypedClientRpcCommands::unrevert_session_tree(&id)?;
    state.input_ready = false;
    state.session_operation = Some(SessionOperation::UnrevertingTree {
        command_id: id,
        unreverted: None,
        completion: None,
    });
    Ok(vec![
        UiEffect::SendCommand(command),
        UiEffect::CloseSessionTree,
        UiEffect::RequestRender,
    ])
}

fn reject_committed_hydration(
    state: &mut UiState,
    command_id: &str,
    limit: usize,
) -> Result<Vec<UiEffect>, ReduceError> {
    let Some(SessionOperation::HydratingSelection {
        command_id: pending,
        selected,
        committed_operation,
        ..
    }) = state.session_operation.as_ref()
    else {
        return Ok(Vec::new());
    };
    if pending != command_id {
        return Ok(Vec::new());
    }
    let session_id = selected.session_id.clone();
    let committed_operation = *committed_operation;
    state.session_operation = None;
    state.input_ready = true;
    Ok(vec![
        UiEffect::Notice(format!(
            "{committed_operation} committed session {session_id}, but its history request exceeds the negotiated {limit}-byte RPC frame limit. Reopen the session after reconnecting with a larger limit."
        )),
        UiEffect::RequestRender,
    ])
}

fn reject_post_prompt_session_sync(
    state: &mut UiState,
    command_id: &str,
    limit: usize,
) -> Result<Vec<UiEffect>, ReduceError> {
    let Some(request) = state.history_request.as_ref() else {
        return Ok(Vec::new());
    };
    if request.command_id != command_id
        || !matches!(request.kind, HistoryRequestKind::PostPromptSync)
    {
        return Ok(Vec::new());
    }
    state.history_request = None;
    state.post_prompt_session_sync_pending = false;
    Ok(vec![
        UiEffect::Notice(format!(
            "Session metadata refresh exceeds the negotiated {limit}-byte RPC frame limit; reopen the session to refresh its active branch."
        )),
        UiEffect::RequestRender,
    ])
}

fn history_session_id(state: &UiState) -> Option<&str> {
    state
        .history
        .session
        .as_ref()
        .or(state.selected_session.as_ref())
        .map(|session| session.session_id.as_str())
}

fn session_sync_pending(state: &UiState) -> bool {
    state.post_prompt_session_sync_pending || state.context.loading()
}

fn can_request_history(state: &UiState, allow_during_prompt: bool) -> bool {
    state.history_request.is_none()
        && !session_sync_pending(state)
        && state.session_operation.is_none()
        && match state.current_command.as_ref() {
            None => true,
            Some(ActiveCommand {
                command_type: ActiveCommandType::Prompt | ActiveCommandType::Wake,
                ..
            }) => allow_during_prompt,
            Some(_) => false,
        }
}

fn begin_history_request(
    state: &mut UiState,
    command_id: String,
    kind: HistoryRequestKind,
    command: WispTypedClientRpcCommands,
) -> Vec<UiEffect> {
    let active_leaf_may_advance = matches!(
        state.current_command,
        Some(ActiveCommand {
            command_type: ActiveCommandType::Prompt | ActiveCommandType::Wake,
            ..
        })
    ) || state.transcript.has_live_entries();
    state.history_request = Some(HistoryRequest {
        command_id,
        kind,
        active_leaf_may_advance,
        report: None,
        completion: None,
    });
    vec![UiEffect::SendCommand(command), UiEffect::RequestRender]
}

fn recover_live_history(
    state: &mut UiState,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    if let Some(gap) = state.transcript.live_history_gap().cloned() {
        if !can_request_history(state, false) {
            return Ok(Vec::new());
        }
        let id = ids.next_id(CommandKind::GetMessages);
        let command = match &gap.cursor {
            Some(cursor) => WispTypedClientRpcCommands::get_messages_older(
                &id,
                history_session_id(state),
                cursor,
            )?,
            None => WispTypedClientRpcCommands::get_message_snapshot(
                &id,
                history_session_id(state),
                &gap.newest,
            )?,
        };
        return Ok(begin_history_request(
            state,
            id,
            HistoryRequestKind::RecoverLive { gap },
            command,
        ));
    }
    Ok(Vec::new())
}

fn load_older_history(
    state: &mut UiState,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    if !can_request_history(state, true) {
        return Ok(Vec::new());
    }
    let Some(cursor) = state.history.oldest_cursor.clone() else {
        return Ok(Vec::new());
    };
    let id = ids.next_id(CommandKind::GetMessages);
    let command =
        WispTypedClientRpcCommands::get_messages_older(&id, history_session_id(state), &cursor)?;
    Ok(begin_history_request(
        state,
        id,
        HistoryRequestKind::Older { cursor },
        command,
    ))
}

fn load_newer_history(
    state: &mut UiState,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    if !state.history.tail_evicted {
        return Ok(Vec::new());
    }
    if !can_request_history(state, false) {
        return Ok(Vec::new());
    }
    if state.transcript.has_live_entries() {
        return reload_latest_history(state, ids);
    }
    let Some(cursor) = state.history.newest_cursor.clone() else {
        return reload_latest_history(state, ids);
    };
    let id = ids.next_id(CommandKind::GetMessages);
    let command =
        WispTypedClientRpcCommands::get_messages_newer(&id, history_session_id(state), &cursor)?;
    Ok(begin_history_request(
        state,
        id,
        HistoryRequestKind::Newer { cursor },
        command,
    ))
}

fn reload_latest_history(
    state: &mut UiState,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    if !can_request_history(state, false) {
        return Ok(Vec::new());
    }
    let id = ids.next_id(CommandKind::GetMessages);
    let command = WispTypedClientRpcCommands::get_messages(&id, history_session_id(state))?;
    Ok(begin_history_request(
        state,
        id,
        HistoryRequestKind::Latest,
        command,
    ))
}

fn start_post_prompt_session_sync(
    state: &mut UiState,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ProtocolDecodeError> {
    if state.history_request.is_some() {
        return Ok(Vec::new());
    }
    let id = ids.next_id(CommandKind::GetMessages);
    let command = WispTypedClientRpcCommands::get_messages(&id, history_session_id(state))?;
    state.history_request = Some(HistoryRequest {
        command_id: id,
        kind: HistoryRequestKind::PostPromptSync,
        active_leaf_may_advance: true,
        report: None,
        completion: None,
    });
    Ok(vec![
        UiEffect::SendPostPromptSessionSync(command),
        UiEffect::RequestRender,
    ])
}

fn load_exact_detail(
    state: &mut UiState,
    target: crate::transcript::TranscriptEntryId,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    if !can_request_history(state, true) {
        return Ok(Vec::new());
    }
    let Some(target) = state.transcript.exact_historical_detail_target(target) else {
        return Ok(Vec::new());
    };
    let Some(entry_id) = state.transcript.durable_entry_id(target).map(str::to_owned) else {
        return Ok(Vec::new());
    };
    let id = ids.next_id(CommandKind::GetMessages);
    let command =
        WispTypedClientRpcCommands::get_message_detail(&id, history_session_id(state), &entry_id)?;
    Ok(begin_history_request(
        state,
        id,
        HistoryRequestKind::ExactDetail { target, entry_id },
        command,
    ))
}

fn answer_approval(
    state: &mut UiState,
    call_id: String,
    approved: bool,
    reason: Option<String>,
    scope: Option<ApprovalScope>,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    if state
        .pending_approval
        .as_ref()
        .map(|pending| &pending.call_id)
        != Some(&call_id)
    {
        return Err(ReduceError::NoMatchingApproval(call_id));
    }
    let id = ids.next_id(CommandKind::Approval);
    let default_reason = (!approved && reason.is_none()).then(|| state.default_denial_reason());
    let selected_reason = if approved {
        None
    } else {
        reason.as_deref().or(default_reason.as_deref())
    };
    let selected_scope = if approved {
        match scope {
            None | Some(ApprovalScope::Once) => None,
            other => other,
        }
    } else {
        None
    };
    let command = WispTypedClientRpcCommands::approval(
        &id,
        &call_id,
        approved,
        selected_reason,
        selected_scope,
    )?;
    state.pending_approval = None;
    restore_active_or_idle(state);
    let mut effects = vec![UiEffect::SendCommand(command)];
    // Allowing every call or saving a command allow rule changes project permissions;
    // the backend applies the approval before it answers the read that follows it.
    if matches!(
        selected_scope,
        Some(
            ApprovalScope::AllSession
                | ApprovalScope::AllProject
                | ApprovalScope::CommandPrefixProject
        )
    ) {
        effects.extend(discovery::permissions(state, None, ids)?);
    }
    effects.push(UiEffect::RequestRender);
    Ok(effects)
}

fn answer_trust(
    state: &mut UiState,
    request_id: String,
    trusted: bool,
    reason: Option<String>,
    transient: Option<bool>,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    if state.pending_trust_request_id.as_ref() != Some(&request_id) {
        return Err(ReduceError::NoMatchingTrust(request_id));
    }
    let id = ids.next_id(CommandKind::Trust);
    let default_reason = (!trusted && reason.is_none()).then(|| state.default_denial_reason());
    let selected_reason = if trusted {
        None
    } else {
        reason.as_deref().or(default_reason.as_deref())
    };
    let selected_transient = Some(if trusted {
        false
    } else {
        transient.unwrap_or(false)
    });
    let command = WispTypedClientRpcCommands::trust(
        &id,
        &request_id,
        trusted,
        selected_reason,
        selected_transient,
    )?;
    state.pending_trust_request_id = None;
    state.pending_trust_project_path = None;
    restore_active_or_idle(state);
    Ok(vec![
        UiEffect::SendCommand(command),
        UiEffect::RequestRender,
    ])
}

fn cancel(
    state: &mut UiState,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ReduceError> {
    if let Some(request_id) = state.pending_trust_request_id.clone() {
        return answer_trust(
            state,
            request_id,
            false,
            Some(CANCELLED_TRUST_REASON.into()),
            Some(true),
            ids,
        );
    }
    if let Some(call_id) = state
        .pending_approval
        .as_ref()
        .map(|pending| pending.call_id.clone())
    {
        return answer_approval(
            state,
            call_id,
            false,
            Some(state.cancelled_approval_reason()),
            None,
            ids,
        );
    }
    let Some(current) = state.current_command.as_ref() else {
        return Ok(Vec::new());
    };
    if state.cancel_requested {
        return Ok(Vec::new());
    }
    let id = ids.next_id(CommandKind::Cancel);
    let command = WispTypedClientRpcCommands::cancel(&id, &current.id)?;
    state.cancel_requested = true;
    Ok(vec![
        UiEffect::SendCommand(command),
        UiEffect::RequestRender,
    ])
}

fn restore_active_or_idle(state: &mut UiState) {
    if let Some(command) = &state.current_command {
        state.view_status = ViewStatus::Running;
        state.interaction_status = if command.command_type == ActiveCommandType::Compact {
            InteractionStatus::Compacting
        } else {
            InteractionStatus::Running
        };
    } else {
        state.view_status = ViewStatus::Idle;
        state.interaction_status = InteractionStatus::Idle;
    }
}

fn capture_session_completion(
    event: &BackendEvent,
    command_id: &str,
    command_type: &str,
    completion: &mut Option<SessionCompletion>,
) -> SessionCapture {
    let BackendEvent::CommandFinished {
        command_id: received,
        command_type: received_type,
        ok,
        error,
    } = event
    else {
        return SessionCapture::Ignored;
    };
    if received != command_id || received_type != command_type {
        return SessionCapture::Ignored;
    }
    if completion.is_none() {
        *completion = Some(SessionCompletion {
            ok: *ok,
            error: error
                .as_deref()
                .map(|error| bounded_session_text(error, SESSION_NOTICE_MAX_BYTES)),
        });
    }
    SessionCapture::Captured
}

fn image_store_directory(session: &SessionIdentity) -> Option<&std::path::Path> {
    std::path::Path::new(&session.session_path).parent()
}

fn commit_session_and_hydrate(
    state: &mut UiState,
    selected: SessionIdentity,
    restore_draft: Option<RestoredDraft>,
    committed_operation: &'static str,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ProtocolDecodeError> {
    let id = ids.next_id(CommandKind::GetMessages);
    let command = WispTypedClientRpcCommands::get_messages(&id, Some(&selected.session_id))?;
    // Images restored by reference resolve only in the image store beside the session
    // files, which a session in another directory does not share.
    let image_store_changed = state.selected_session.as_ref().is_some_and(|previous| {
        image_store_directory(previous) != image_store_directory(&selected)
    });
    state.context.invalidate();
    state.selected_session = Some(selected.clone());
    state.saved_session_attachment = None;
    state.active_user_shell = None;
    state.clear_attached_shell_outputs();
    state.recent_shell_outputs.clear();
    state.last_session = Some(selected.session_id.clone());
    // Committing to another session (resume, clone, fork, tree navigation) drops the
    // previous session's failure; same-session history syncs keep it.
    state.last_command_error = None;
    state.last_command_failed = false;
    state.transcript = SharedTranscript::default();
    state.run_progress = None;
    state.finished_run_cost = None;
    state.history = HistoryWindow::default();
    clear_queue_cache(state);
    state.history_request = None;
    state.session_operation = Some(SessionOperation::HydratingSelection {
        command_id: id,
        selected: selected.clone(),
        restore_draft,
        committed_operation,
        report: None,
        loaded: None,
        completion: None,
    });
    let mut effects = vec![
        UiEffect::ReplaceTranscript,
        UiEffect::SendCommittedHydration {
            command,
            session_id: selected.session_id,
        },
        queue_state_effect(state, ids)?,
    ];
    if image_store_changed {
        effects.push(UiEffect::DropStoredImages);
    }
    // Leaving a session ends its grants, a session-only YOLO among them.
    effects.extend(discovery::permissions(state, None, ids)?);
    // History replays no process events, so the backend lists what still runs.
    effects.extend(background_processes::reload(state, ids)?);
    effects.push(UiEffect::RequestRender);
    Ok(effects)
}

fn handle_session_backend_event(
    state: &mut UiState,
    event: &BackendEvent,
    ids: &mut impl CommandIdSource,
) -> Result<Option<Vec<UiEffect>>, ProtocolDecodeError> {
    let Some(mut operation) = state.session_operation.take() else {
        return Ok(None);
    };

    match (&operation, event) {
        (
            SessionOperation::HydratingSelection {
                command_id,
                selected,
                committed_operation,
                ..
            },
            BackendEvent::MessagesProjectionFailed {
                command_id: received,
                error,
            },
        ) if received == command_id => {
            return Ok(Some(committed_hydration_failure(
                state,
                selected,
                committed_operation,
                error.clone(),
            )));
        }
        _ => {}
    }

    let projection_failure = match (&operation, event) {
        (
            SessionOperation::StartupHydration { command_id, .. },
            BackendEvent::MessagesProjectionFailed {
                command_id: received,
                error,
            },
        ) if received == command_id => Some(("startup history", error.clone())),
        _ => None,
    };
    if let Some((operation, error)) = projection_failure {
        return Ok(Some(session_failure(state, operation, Some(error))));
    }

    match capture_session_event(state, &mut operation, event) {
        SessionCapture::Ignored => {
            state.session_operation = Some(operation);
            Ok(None)
        }
        SessionCapture::Rejected(effects) => Ok(Some(effects)),
        SessionCapture::Captured => {
            finish_session_operation(state, operation, event, ids).map(Some)
        }
    }
}

/// What one backend event did to the pending session operation.
enum SessionCapture {
    /// The event belongs to no part of the operation.
    Ignored,
    /// The operation recorded the event, its report or its command's completion.
    Captured,
    /// The report contradicts the operation, which ends with these effects.
    Rejected(Vec<UiEffect>),
}

/// Records an event that belongs to the pending operation. A report is kept only
/// after checking that it matches the request and any previous chunks.
fn capture_session_event(
    state: &mut UiState,
    operation: &mut SessionOperation,
    event: &BackendEvent,
) -> SessionCapture {
    match operation {
        SessionOperation::StartupHydration {
            command_id,
            report,
            completion,
            loaded,
            ..
        } => capture_history(event, command_id, None, report, loaded, completion).unwrap_or_else(
            |error| {
                SessionCapture::Rejected(session_failure(state, "startup history", Some(error)))
            },
        ),
        SessionOperation::LoadingCatalog {
            command_id,
            navigation,
            sessions,
            selected_session_id,
            completion,
        } => capture_catalog(
            event,
            command_id,
            navigation,
            sessions,
            selected_session_id,
            completion,
        ),
        SessionOperation::SelectingSession {
            command_id,
            requested_session_id,
            selected,
            completion,
        } => capture_selection(
            state,
            event,
            command_id,
            requested_session_id,
            selected,
            completion,
        ),
        SessionOperation::HydratingSelection {
            command_id,
            selected,
            report,
            completion,
            committed_operation,
            loaded,
            ..
        } => capture_history(
            event,
            command_id,
            Some(selected),
            report,
            loaded,
            completion,
        )
        .unwrap_or_else(|error| {
            SessionCapture::Rejected(committed_hydration_failure(
                state,
                selected,
                committed_operation,
                error,
            ))
        }),
        SessionOperation::NamingSession {
            command_id,
            changed,
            completion,
        } => capture_naming(state, event, command_id, changed, completion),
        SessionOperation::CloningSession {
            command_id,
            derived,
            completion,
        } => capture_clone(state, event, command_id, derived, completion),
        SessionOperation::ForkingSession {
            command_id,
            requested_entry_id,
            derived,
            completion,
        } => capture_fork(
            state,
            event,
            command_id,
            requested_entry_id,
            derived,
            completion,
        ),
        SessionOperation::LoadingTree {
            command_id,
            after_entry_id,
            page,
            completion,
            ..
        } => capture_tree_page(
            state,
            event,
            command_id,
            after_entry_id.as_deref(),
            page,
            completion,
        ),
        SessionOperation::NavigatingTree {
            command_id,
            requested_entry_id,
            navigation,
            completion,
        } => capture_tree_navigation(
            state,
            event,
            command_id,
            requested_entry_id,
            navigation,
            completion,
        ),
        SessionOperation::UnrevertingTree {
            command_id,
            unreverted,
            completion,
        } => capture_unrevert(state, event, command_id, unreverted, completion),
        SessionOperation::CreatingSession { command_id } => {
            if matches!(
                event,
                BackendEvent::CommandFinished {
                    command_id: received,
                    command_type,
                    ..
                } if received == command_id && command_type == "new_session"
            ) {
                SessionCapture::Captured
            } else {
                SessionCapture::Ignored
            }
        }
    }
}

/// Ends the operation once its command has completed: as a failure, by committing
/// its report, or by putting it back until the rest arrives.
fn finish_session_operation(
    state: &mut UiState,
    operation: SessionOperation,
    event: &BackendEvent,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ProtocolDecodeError> {
    match operation {
        SessionOperation::StartupHydration {
            command_id,
            report,
            loaded,
            completion,
            initial_excerpt,
        } => finish_startup_hydration(
            state,
            command_id,
            report,
            loaded,
            completion,
            initial_excerpt,
            ids,
        ),
        SessionOperation::LoadingCatalog {
            command_id,
            navigation,
            sessions,
            selected_session_id,
            completion,
        } => Ok(finish_catalog(
            state,
            command_id,
            navigation,
            sessions,
            selected_session_id,
            completion,
        )),
        SessionOperation::SelectingSession {
            command_id,
            requested_session_id,
            selected,
            completion,
        } => finish_selection(
            state,
            command_id,
            requested_session_id,
            selected,
            completion,
            ids,
        ),
        SessionOperation::HydratingSelection {
            command_id,
            selected,
            restore_draft,
            committed_operation,
            report,
            loaded,
            completion,
        } => finish_hydration(
            state,
            command_id,
            selected,
            restore_draft,
            committed_operation,
            report,
            loaded,
            completion,
            ids,
        ),
        SessionOperation::NamingSession {
            command_id,
            changed,
            completion,
        } => Ok(finish_naming(state, command_id, changed, completion)),
        SessionOperation::CloningSession {
            command_id,
            derived,
            completion,
        } => finish_clone(state, command_id, derived, completion, ids),
        SessionOperation::ForkingSession {
            command_id,
            requested_entry_id,
            derived,
            completion,
        } => finish_fork(
            state,
            command_id,
            requested_entry_id,
            derived,
            completion,
            ids,
        ),
        SessionOperation::LoadingTree {
            view,
            command_id,
            after_entry_id,
            page,
            completion,
        } => Ok(finish_tree_page(
            state,
            view,
            command_id,
            after_entry_id,
            page,
            completion,
        )),
        SessionOperation::NavigatingTree {
            command_id,
            requested_entry_id,
            navigation,
            completion,
        } => finish_tree_navigation(
            state,
            command_id,
            requested_entry_id,
            navigation,
            completion,
            ids,
        ),
        SessionOperation::UnrevertingTree {
            command_id,
            unreverted,
            completion,
        } => finish_unrevert(state, command_id, unreverted, completion, ids),
        SessionOperation::CreatingSession { command_id } => {
            finish_new_session(state, command_id, event, ids)
        }
    }
}

/// The preview is a single report and completion in either order. The older
/// stream must deliver every chunk before its one successful completion.
fn capture_history(
    event: &BackendEvent,
    command_id: &str,
    selected: Option<&SessionIdentity>,
    report: &mut Option<SessionMessages>,
    loaded: &mut Option<HistoryHydration>,
    completion: &mut Option<SessionCompletion>,
) -> Result<SessionCapture, String> {
    match event {
        BackendEvent::MessagesReported {
            command_id: received,
            messages,
        } if received == command_id => {
            if report.is_some() {
                return Err("backend returned an extra history page".into());
            }
            if let Some(selected) = selected
                && !messages
                    .session
                    .as_ref()
                    .is_some_and(|session| same_session(session, selected))
            {
                return Err("backend returned another session".into());
            }
            if messages.truncated
                && (!messages
                    .session
                    .as_ref()
                    .is_some_and(|s| !s.session_id.is_empty() && !s.session_path.is_empty())
                    || messages.active_leaf_id.as_deref().is_none_or(str::is_empty))
            {
                return Err("backend omitted the history session or active leaf".into());
            }
            let expected = loaded
                .as_ref()
                .and_then(|prior| prior.report.next_before_entry_id.as_ref());
            if messages.stream_before_entry_id.as_ref() != expected {
                return Err("backend returned a discontinuous history stream".into());
            }
            if loaded.is_some() && messages.truncated {
                *loaded = Some(merge_hydration_page(loaded.take(), messages.clone())?);
            } else {
                // Keep the last page pending. Only a successful finish may project
                // the complete transcript and make it visible.
                *report = Some(messages.clone());
            }
            Ok(SessionCapture::Captured)
        }
        _ => {
            let capture = capture_session_completion(event, command_id, "get_messages", completion);
            if loaded.is_some() && report.is_none() && completion.as_ref().is_some_and(|c| c.ok) {
                return Err("history stream ended before its final page".into());
            }
            Ok(capture)
        }
    }
}

fn finish_startup_hydration(
    state: &mut UiState,
    command_id: String,
    report: Option<SessionMessages>,
    loaded: Option<HistoryHydration>,
    completion: Option<SessionCompletion>,
    initial_excerpt: Vec<String>,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ProtocolDecodeError> {
    match (report, completion) {
        (_, Some(completion)) if !completion.ok => {
            Ok(session_failure(state, "startup history", completion.error))
        }
        (Some(report), Some(_)) => {
            let hydration = match merge_hydration_page(loaded, report) {
                Ok(report) => report,
                Err(error) => return Ok(session_failure(state, "startup history", Some(error))),
            };
            if let Some(cursor) = &hydration.report.next_before_entry_id {
                let id = ids.next_id(CommandKind::GetMessages);
                let command = WispTypedClientRpcCommands::get_messages_hydration_older(
                    &id,
                    hydration
                        .report
                        .session
                        .as_ref()
                        .map(|session| session.session_id.as_str()),
                    cursor,
                )?;
                state.session_operation = Some(SessionOperation::StartupHydration {
                    initial_excerpt: Vec::new(),
                    command_id: id,
                    report: None,
                    loaded: Some(hydration),
                    completion: None,
                });
                return Ok(vec![
                    UiEffect::SendCommand(command),
                    UiEffect::RequestRender,
                ]);
            }
            let report = hydration.report;
            state.selected_session = report.session.clone();
            state.last_session = state
                .selected_session
                .as_ref()
                .map(|session| session.session_id.clone());
            clear_queue_cache(state);
            state.last_command_error = None;
            state.last_command_failed = false;
            install_history_snapshot(state, report);
            state.context.invalidate();
            state.input_ready = true;
            Ok(vec![
                UiEffect::ReplaceTranscript,
                queue_state_effect(state, ids)?,
                UiEffect::RequestRender,
            ])
        }
        (report, completion) => {
            state.session_operation = Some(SessionOperation::StartupHydration {
                initial_excerpt,
                command_id,
                report,
                loaded,
                completion,
            });
            Ok(Vec::new())
        }
    }
}

fn capture_catalog(
    event: &BackendEvent,
    command_id: &str,
    navigation: &mut CatalogNavigation,
    sessions: &mut Option<Vec<SessionSummary>>,
    selected_session_id: &mut Option<Option<String>>,
    completion: &mut Option<SessionCompletion>,
) -> SessionCapture {
    match event {
        BackendEvent::SessionsReported {
            command_id: received,
            sessions: received_sessions,
            navigation: received_navigation,
            selected_session,
        } if received == command_id => {
            if sessions.is_none() {
                *navigation = received_navigation.clone();
                *sessions = Some(received_sessions.clone());
                *selected_session_id = Some(
                    selected_session
                        .as_ref()
                        .map(|session| session.session_id.clone()),
                );
            }
            SessionCapture::Captured
        }
        _ => capture_session_completion(event, command_id, "get_sessions", completion),
    }
}

fn finish_catalog(
    state: &mut UiState,
    command_id: String,
    navigation: CatalogNavigation,
    sessions: Option<Vec<SessionSummary>>,
    selected_session_id: Option<Option<String>>,
    completion: Option<SessionCompletion>,
) -> Vec<UiEffect> {
    match (sessions, completion) {
        (_, Some(completion)) if !completion.ok => {
            state.input_ready = true;
            vec![
                UiEffect::SessionCatalogFailed {
                    command_id,
                    error: completion
                        .error
                        .unwrap_or_else(|| "Session catalog request failed".into()),
                },
                UiEffect::RequestRender,
            ]
        }
        (Some(sessions), Some(_)) => {
            state.input_ready = true;
            vec![
                UiEffect::ShowSessionPicker {
                    command_id,
                    navigation,
                    sessions,
                    selected_session_id: selected_session_id.flatten().or_else(|| {
                        state
                            .selected_session
                            .as_ref()
                            .map(|session| session.session_id.clone())
                    }),
                },
                UiEffect::RequestRender,
            ]
        }
        (sessions, completion) => {
            state.session_operation = Some(SessionOperation::LoadingCatalog {
                command_id,
                navigation,
                sessions,
                selected_session_id,
                completion,
            });
            Vec::new()
        }
    }
}

fn capture_selection(
    state: &mut UiState,
    event: &BackendEvent,
    command_id: &str,
    requested_session_id: &str,
    selected: &mut Option<SessionIdentity>,
    completion: &mut Option<SessionCompletion>,
) -> SessionCapture {
    match event {
        BackendEvent::SessionSelected {
            command_id: received,
            session,
        } if received == command_id => {
            if session.session_id != requested_session_id {
                return SessionCapture::Rejected(session_failure(
                    state,
                    "session selection",
                    Some("backend returned another session".into()),
                ));
            }
            if selected.is_none() {
                *selected = Some(session.clone());
            }
            SessionCapture::Captured
        }
        _ => capture_session_completion(event, command_id, "select_session", completion),
    }
}

fn finish_selection(
    state: &mut UiState,
    command_id: String,
    requested_session_id: String,
    selected: Option<SessionIdentity>,
    completion: Option<SessionCompletion>,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ProtocolDecodeError> {
    match (selected, completion) {
        (_, Some(completion)) if !completion.ok => Ok(session_failure(
            state,
            "session selection",
            completion.error,
        )),
        (Some(selected), Some(_)) => {
            commit_session_and_hydrate(state, selected, None, "Session selection", ids)
        }
        (selected, completion) => {
            state.session_operation = Some(SessionOperation::SelectingSession {
                command_id,
                requested_session_id,
                selected,
                completion,
            });
            Ok(Vec::new())
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_hydration(
    state: &mut UiState,
    command_id: String,
    selected: SessionIdentity,
    restore_draft: Option<RestoredDraft>,
    committed_operation: &'static str,
    report: Option<SessionMessages>,
    loaded: Option<HistoryHydration>,
    completion: Option<SessionCompletion>,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ProtocolDecodeError> {
    match (report, completion) {
        (_, Some(completion)) if !completion.ok => Ok(session_failure(
            state,
            "session history hydration",
            Some(format!(
                "{committed_operation} committed session {}, but history loading failed: {}. Use /resume {} to retry",
                selected.session_id,
                completion
                    .error
                    .unwrap_or_else(|| "backend reported failure".into()),
                selected.session_id,
            )),
        )),
        (Some(report), Some(_)) => {
            let hydration = match merge_hydration_page(loaded, report) {
                Ok(report) => report,
                Err(error) => {
                    return Ok(committed_hydration_failure(
                        state,
                        &selected,
                        committed_operation,
                        error,
                    ));
                }
            };
            if let Some(cursor) = &hydration.report.next_before_entry_id {
                let id = ids.next_id(CommandKind::GetMessages);
                let command = WispTypedClientRpcCommands::get_messages_hydration_older(
                    &id,
                    Some(&selected.session_id),
                    cursor,
                )?;
                state.session_operation = Some(SessionOperation::HydratingSelection {
                    command_id: id,
                    selected: selected.clone(),
                    restore_draft,
                    committed_operation,
                    report: None,
                    loaded: Some(hydration),
                    completion: None,
                });
                return Ok(vec![
                    UiEffect::SendCommittedHydration {
                        command,
                        session_id: selected.session_id,
                    },
                    UiEffect::RequestRender,
                ]);
            }
            let mut report = hydration.report;
            if let Some(history_session) = report
                .session
                .as_mut()
                .filter(|history_session| same_session(history_session, &selected))
            {
                history_session.session_name = selected.session_name;
            }
            install_history_snapshot(state, report);
            state.input_ready = true;
            let mut effects = vec![UiEffect::ReplaceTranscript];
            if let Some(draft) = restore_draft {
                effects.push(UiEffect::RestoreSessionDraft(draft));
            }
            effects.push(UiEffect::RequestRender);
            Ok(effects)
        }
        (report, completion) => {
            state.session_operation = Some(SessionOperation::HydratingSelection {
                command_id,
                selected,
                restore_draft,
                committed_operation,
                report,
                loaded,
                completion,
            });
            Ok(Vec::new())
        }
    }
}

fn capture_naming(
    state: &mut UiState,
    event: &BackendEvent,
    command_id: &str,
    changed: &mut Option<SessionNameChange>,
    completion: &mut Option<SessionCompletion>,
) -> SessionCapture {
    match event {
        BackendEvent::SessionNameChanged {
            command_id: received,
            changed: received_change,
        } if received == command_id => {
            if !state
                .selected_session
                .as_ref()
                .is_some_and(|selected| same_session(selected, &received_change.session))
            {
                return SessionCapture::Rejected(session_failure(
                    state,
                    "session naming",
                    Some("backend returned another session".into()),
                ));
            }
            if changed.is_none() {
                *changed = Some(received_change.clone());
            }
            SessionCapture::Captured
        }
        _ => capture_session_completion(event, command_id, "set_session_name", completion),
    }
}

fn finish_naming(
    state: &mut UiState,
    command_id: String,
    changed: Option<SessionNameChange>,
    completion: Option<SessionCompletion>,
) -> Vec<UiEffect> {
    match (changed, completion) {
        (_, Some(completion)) if !completion.ok => {
            session_failure(state, "session naming", completion.error)
        }
        (Some(changed), Some(_)) => {
            if let Some(selected) = state.selected_session.as_mut() {
                selected.session_name = changed.session.session_name.clone();
            }
            if let Some(history) = state
                .history
                .session
                .as_mut()
                .filter(|history| same_session(history, &changed.session))
            {
                history.session_name = changed.session.session_name;
            }
            state.input_ready = true;
            vec![UiEffect::RequestRender]
        }
        (changed, completion) => {
            state.session_operation = Some(SessionOperation::NamingSession {
                command_id,
                changed,
                completion,
            });
            Vec::new()
        }
    }
}

fn capture_clone(
    state: &mut UiState,
    event: &BackendEvent,
    command_id: &str,
    derived: &mut Option<SessionDerivation>,
    completion: &mut Option<SessionCompletion>,
) -> SessionCapture {
    match event {
        BackendEvent::SessionCloned {
            command_id: received,
            derived: received_derivation,
        } if received == command_id => {
            if !state
                .selected_session
                .as_ref()
                .is_some_and(|selected| same_session(selected, &received_derivation.source))
                || received_derivation.source_active_leaf_id != state.history.active_leaf_id
            {
                return SessionCapture::Rejected(session_failure(
                    state,
                    "session clone",
                    Some("backend returned another source session".into()),
                ));
            }
            if derived.is_none() {
                *derived = Some(received_derivation.clone());
            }
            SessionCapture::Captured
        }
        _ => capture_session_completion(event, command_id, "clone_session", completion),
    }
}

fn finish_clone(
    state: &mut UiState,
    command_id: String,
    derived: Option<SessionDerivation>,
    completion: Option<SessionCompletion>,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ProtocolDecodeError> {
    match (derived, completion) {
        (_, Some(completion)) if !completion.ok => {
            Ok(session_failure(state, "session clone", completion.error))
        }
        (Some(derived), Some(_)) => {
            commit_session_and_hydrate(state, derived.session, None, "Session clone", ids)
        }
        (derived, completion) => {
            state.session_operation = Some(SessionOperation::CloningSession {
                command_id,
                derived,
                completion,
            });
            Ok(Vec::new())
        }
    }
}

fn capture_fork(
    state: &mut UiState,
    event: &BackendEvent,
    command_id: &str,
    requested_entry_id: &str,
    derived: &mut Option<SessionDerivation>,
    completion: &mut Option<SessionCompletion>,
) -> SessionCapture {
    match event {
        BackendEvent::SessionForked {
            command_id: received,
            derived: received_derivation,
        } if received == command_id => {
            if !state
                .selected_session
                .as_ref()
                .is_some_and(|selected| same_session(selected, &received_derivation.source))
                || received_derivation.source_active_leaf_id != state.history.active_leaf_id
                || received_derivation.selected_entry_id.as_deref() != Some(requested_entry_id)
            {
                return SessionCapture::Rejected(session_failure(
                    state,
                    "session fork",
                    Some("backend returned another session or tree entry".into()),
                ));
            }
            if derived.is_none() {
                *derived = Some(received_derivation.clone());
            }
            SessionCapture::Captured
        }
        _ => capture_session_completion(event, command_id, "fork_session", completion),
    }
}

fn finish_fork(
    state: &mut UiState,
    command_id: String,
    requested_entry_id: String,
    derived: Option<SessionDerivation>,
    completion: Option<SessionCompletion>,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ProtocolDecodeError> {
    match (derived, completion) {
        (_, Some(completion)) if !completion.ok => {
            Ok(session_failure(state, "session fork", completion.error))
        }
        (Some(derived), Some(_)) => commit_session_and_hydrate(
            state,
            derived.session,
            RestoredDraft::from_reported(derived.selected_prompt, derived.selected_images),
            "Session fork",
            ids,
        ),
        (derived, completion) => {
            state.session_operation = Some(SessionOperation::ForkingSession {
                command_id,
                requested_entry_id,
                derived,
                completion,
            });
            Ok(Vec::new())
        }
    }
}

fn capture_tree_page(
    state: &mut UiState,
    event: &BackendEvent,
    command_id: &str,
    after_entry_id: Option<&str>,
    page: &mut Option<SessionTreePage>,
    completion: &mut Option<SessionCompletion>,
) -> SessionCapture {
    match event {
        BackendEvent::SessionTreeReported {
            command_id: received,
            page: received_page,
        } if received == command_id => {
            let requested_session = state.selected_session.as_ref();
            let invalid_scope = !matches!(
                (requested_session, received_page.session.as_ref()),
                (Some(selected), Some(received)) if same_session(selected, received)
            );
            let invalid_cursor = after_entry_id.is_some_and(|cursor| {
                received_page
                    .nodes
                    .iter()
                    .any(|node| node.entry_id == cursor)
                    || received_page.next_after_entry_id.as_deref() == Some(cursor)
            });
            if invalid_scope
                || received_page.active_leaf_id != state.history.active_leaf_id
                || invalid_cursor
            {
                return SessionCapture::Rejected(session_failure(
                    state,
                    "session tree",
                    Some("backend returned a stale or malformed page".into()),
                ));
            }
            if page.is_none() {
                *page = Some(received_page.clone());
            }
            SessionCapture::Captured
        }
        _ => capture_session_completion(event, command_id, "get_session_tree", completion),
    }
}

fn finish_tree_page(
    state: &mut UiState,
    view: SessionTreeView,
    command_id: String,
    after_entry_id: Option<String>,
    page: Option<SessionTreePage>,
    completion: Option<SessionCompletion>,
) -> Vec<UiEffect> {
    match (page, completion) {
        (_, Some(completion)) if !completion.ok => {
            session_failure(state, "session tree", completion.error)
        }
        (Some(page), Some(_)) => {
            if view == SessionTreeView::Prompts
                && ((!page.nodes.is_empty() && page.active_leaf_id.is_none())
                    || page.nodes.iter().any(|node| !node.is_user_prompt()))
            {
                return session_failure(
                    state,
                    "rewind",
                    Some("backend returned an invalid prompt page".into()),
                );
            }
            state.input_ready = true;
            vec![
                UiEffect::ShowSessionTreePage {
                    view,
                    page,
                    append: after_entry_id.is_some(),
                },
                UiEffect::RequestRender,
            ]
        }
        (page, completion) => {
            state.session_operation = Some(SessionOperation::LoadingTree {
                view,
                command_id,
                after_entry_id,
                page,
                completion,
            });
            Vec::new()
        }
    }
}

fn capture_tree_navigation(
    state: &mut UiState,
    event: &BackendEvent,
    command_id: &str,
    requested_entry_id: &str,
    navigation: &mut Option<SessionTreeNavigation>,
    completion: &mut Option<SessionCompletion>,
) -> SessionCapture {
    match event {
        BackendEvent::SessionTreeNavigated {
            command_id: received,
            navigation: received_navigation,
        } if received == command_id => {
            if received_navigation.selected_entry_id != requested_entry_id
                || !state
                    .selected_session
                    .as_ref()
                    .is_some_and(|selected| same_session(selected, &received_navigation.session))
                || received_navigation.previous_active_leaf_id != state.history.active_leaf_id
            {
                return SessionCapture::Rejected(session_failure(
                    state,
                    "session tree navigation",
                    Some("backend returned another session, entry, or active leaf".into()),
                ));
            }
            if navigation.is_none() {
                *navigation = Some(received_navigation.clone());
            }
            SessionCapture::Captured
        }
        _ => capture_session_completion(event, command_id, "navigate_session_tree", completion),
    }
}

fn finish_tree_navigation(
    state: &mut UiState,
    command_id: String,
    requested_entry_id: String,
    navigation: Option<SessionTreeNavigation>,
    completion: Option<SessionCompletion>,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ProtocolDecodeError> {
    match (navigation, completion) {
        (_, Some(completion)) if !completion.ok => Ok(session_failure(
            state,
            "session tree navigation",
            completion.error,
        )),
        (Some(navigation), Some(_)) if !navigation.changed => {
            state.input_ready = true;
            let mut effects = Vec::new();
            if let Some(draft) =
                RestoredDraft::from_reported(navigation.editor_text, navigation.editor_images)
            {
                effects.push(UiEffect::RestoreSessionDraft(draft));
            }
            effects.push(UiEffect::RequestRender);
            Ok(effects)
        }
        (Some(navigation), Some(_)) => {
            let mut selected = navigation.session;
            selected.session_name = state
                .selected_session
                .as_ref()
                .and_then(|session| session.session_name.clone());
            commit_session_and_hydrate(
                state,
                selected,
                RestoredDraft::from_reported(navigation.editor_text, navigation.editor_images),
                "Session tree navigation",
                ids,
            )
        }
        (navigation, completion) => {
            state.session_operation = Some(SessionOperation::NavigatingTree {
                command_id,
                requested_entry_id,
                navigation,
                completion,
            });
            Ok(Vec::new())
        }
    }
}

fn capture_unrevert(
    state: &mut UiState,
    event: &BackendEvent,
    command_id: &str,
    unreverted: &mut Option<SessionTreeUnrevert>,
    completion: &mut Option<SessionCompletion>,
) -> SessionCapture {
    match event {
        BackendEvent::SessionTreeUnreverted {
            command_id: received,
            unreverted: received_unrevert,
        } if received == command_id => {
            if !state
                .selected_session
                .as_ref()
                .is_some_and(|selected| same_session(selected, &received_unrevert.session))
                || received_unrevert.previous_active_leaf_id != state.history.active_leaf_id
            {
                return SessionCapture::Rejected(session_failure(
                    state,
                    "session tree unrevert",
                    Some("backend returned another session or active leaf".into()),
                ));
            }
            if unreverted.is_none() {
                *unreverted = Some(received_unrevert.clone());
            }
            SessionCapture::Captured
        }
        _ => capture_session_completion(event, command_id, "unrevert_session_tree", completion),
    }
}

fn finish_unrevert(
    state: &mut UiState,
    command_id: String,
    unreverted: Option<SessionTreeUnrevert>,
    completion: Option<SessionCompletion>,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ProtocolDecodeError> {
    match (unreverted, completion) {
        (_, Some(completion)) if !completion.ok => Ok(session_failure(
            state,
            "session tree unrevert",
            completion.error,
        )),
        (Some(unreverted), Some(_)) => {
            let mut selected = unreverted.session;
            selected.session_name = state
                .selected_session
                .as_ref()
                .and_then(|session| session.session_name.clone());
            commit_session_and_hydrate(state, selected, None, "Session tree unrevert", ids)
        }
        (unreverted, completion) => {
            state.session_operation = Some(SessionOperation::UnrevertingTree {
                command_id,
                unreverted,
                completion,
            });
            Ok(Vec::new())
        }
    }
}

fn finish_new_session(
    state: &mut UiState,
    command_id: String,
    event: &BackendEvent,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ProtocolDecodeError> {
    match event {
        BackendEvent::CommandFinished { ok: true, .. } => {
            state.context.invalidate();
            // A failure belongs to the session that produced it.
            state.last_command_error = None;
            state.last_command_failed = false;
            state.transcript = SharedTranscript::default();
            state.run_progress = None;
            state.finished_run_cost = None;
            state.selected_session = None;
            state.saved_session_attachment = None;
            state.active_user_shell = None;
            state.clear_attached_shell_outputs();
            state.recent_shell_outputs.clear();
            state.last_session = None;
            state.history = HistoryWindow::default();
            clear_queue_cache(state);
            state.history_request = None;
            state.input_ready = true;
            // The new session's directory is not known yet, so its image store may not
            // hold images restored from the one just left.
            let mut effects = vec![
                UiEffect::ReplaceTranscript,
                queue_state_effect(state, ids)?,
                UiEffect::DropStoredImages,
            ];
            // Leaving a session ends its grants, a session-only YOLO among them.
            effects.extend(discovery::permissions(state, None, ids)?);
            effects.extend(background_processes::reload(state, ids)?);
            effects.push(UiEffect::RequestRender);
            Ok(effects)
        }
        BackendEvent::CommandFinished { error, .. } => Ok(session_failure(
            state,
            "new session",
            error
                .as_deref()
                .map(|error| bounded_session_text(error, SESSION_NOTICE_MAX_BYTES)),
        )),
        _ => {
            state.session_operation = Some(SessionOperation::CreatingSession { command_id });
            Ok(Vec::new())
        }
    }
}

fn same_session(left: &SessionIdentity, right: &SessionIdentity) -> bool {
    left.session_id == right.session_id && left.session_path == right.session_path
}

fn session_failure(state: &mut UiState, operation: &str, error: Option<String>) -> Vec<UiEffect> {
    state.input_ready = true;
    let detail = error.unwrap_or_else(|| "backend reported failure".into());
    vec![
        UiEffect::Notice(bounded_session_text(
            &format!("{operation} failed: {detail}"),
            SESSION_NOTICE_MAX_BYTES,
        )),
        UiEffect::RequestRender,
    ]
}

fn committed_hydration_failure(
    state: &mut UiState,
    selected: &SessionIdentity,
    committed_operation: &str,
    error: String,
) -> Vec<UiEffect> {
    session_failure(
        state,
        "session history hydration",
        Some(format!(
            "{committed_operation} committed session {}, but history loading failed: {error}. Use /resume {} to retry",
            selected.session_id, selected.session_id,
        )),
    )
}

/// Accumulate source pages privately without rebuilding the growing transcript.
fn merge_hydration_page(
    loaded: Option<HistoryHydration>,
    mut page: SessionMessages,
) -> Result<HistoryHydration, String> {
    if page.next_after_entry_id.is_some()
        || page.truncated != page.next_before_entry_id.is_some()
        || page
            .next_before_entry_id
            .as_ref()
            .is_some_and(|cursor| page.durable_entry_ids.first() != Some(cursor))
    {
        return Err("backend returned a malformed history cursor".into());
    }
    let mut hydration = if let Some(mut loaded) = loaded {
        if !same_optional_session(&loaded.report.session, &page.session)
            || loaded.report.active_leaf_id != page.active_leaf_id
            || page.durable_entry_ids.is_empty()
            || page.next_before_entry_id == loaded.report.next_before_entry_id
        {
            return Err("history changed or the backend returned a duplicate page".into());
        }
        loaded.report = page;
        loaded
    } else {
        // A single page is already projected and needs no second pass.
        if !page.truncated {
            page.source_messages = Default::default();
            return Ok(HistoryHydration {
                preview: Vec::new(),
                report: page,
                pages: Vec::new(),
                seen_entry_ids: Default::default(),
            });
        }
        HistoryHydration {
            preview: crate::history::latest_conversation_excerpt(&page.transcript),
            report: page,
            pages: Vec::new(),
            seen_entry_ids: Default::default(),
        }
    };
    for id in std::mem::take(&mut hydration.report.durable_entry_ids) {
        if !hydration.seen_entry_ids.insert(id) {
            return Err("history changed or the backend returned a duplicate page".into());
        }
    }
    hydration
        .pages
        .push(std::mem::take(&mut hydration.report.source_messages));
    // Release the preview transcript. Only the raw pages are needed for final assembly.
    hydration.report.transcript = SharedTranscript::default();
    if !hydration.report.truncated {
        let started = std::time::Instant::now();
        let message_count = hydration.pages.iter().map(|page| page.len()).sum();
        let projected = crate::history::project_history_with_capacity(
            hydration.pages.iter().rev().flat_map(|page| page.iter()),
            message_count,
        )
        .map_err(|error| error.to_string())?;
        crate::hydration_profile::record("rust.final_projection", started.elapsed(), message_count);
        hydration.report.transcript = projected.transcript;
        hydration.report.durable_entry_ids = projected.durable_entry_ids;
        hydration.pages.clear();
        hydration.seen_entry_ids.clear();
    }
    Ok(hydration)
}

fn install_history_snapshot(state: &mut UiState, report: SessionMessages) {
    let started = std::time::Instant::now();
    let message_count = report.durable_entry_ids.len();
    state.transcript = report.transcript;
    let represented_durable_entry_ids = state.transcript.represented_durable_entry_ids();
    let represented_durable_entry_order = report
        .durable_entry_ids
        .into_iter()
        .filter(|entry_id| represented_durable_entry_ids.contains(entry_id))
        .collect::<Vec<_>>();
    let oldest_cursor = report.next_before_entry_id;
    state.history = HistoryWindow {
        session: report.session,
        active_leaf_id: report.active_leaf_id,
        oldest_cursor,
        newest_cursor: report.next_after_entry_id,
        represented_durable_entry_ids,
        represented_durable_entry_order,
        tail_evicted: false,
        active_exact_detail: None,
    };
    // History replays no process events, so its cards may still read running.
    background_processes::close_stopped_cards(state);
    crate::hydration_profile::record("rust.history_install", started.elapsed(), message_count);
}

fn same_optional_session(left: &Option<SessionIdentity>, right: &Option<SessionIdentity>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => same_session(left, right),
        (None, None) => true,
        _ => false,
    }
}

fn same_history_scope(
    history: &HistoryWindow,
    report: &SessionMessages,
    active_leaf_may_advance: bool,
) -> bool {
    same_optional_session(&history.session, &report.session)
        && (active_leaf_may_advance || history.active_leaf_id == report.active_leaf_id)
}

fn sync_represented_history(state: &mut UiState) {
    let retained = state.transcript.represented_durable_entry_ids();
    state
        .history
        .represented_durable_entry_order
        .retain(|entry_id| retained.contains(entry_id));
    state.history.represented_durable_entry_ids = retained;
}

fn clear_evicted_exact_detail(state: &mut UiState) {
    if state
        .history
        .active_exact_detail
        .as_ref()
        .is_some_and(|detail| state.transcript.entry(detail.target).is_none())
    {
        state.history.active_exact_detail = None;
    }
}

fn history_request_failure(error: String) -> Vec<UiEffect> {
    vec![
        UiEffect::Notice(bounded_session_text(
            &format!("Session history request failed: {error}"),
            SESSION_NOTICE_MAX_BYTES,
        )),
        UiEffect::HistoryRequestFailed,
        UiEffect::RequestRender,
    ]
}

fn finish_history_request_failure(
    state: &mut UiState,
    kind: &HistoryRequestKind,
    error: String,
) -> Vec<UiEffect> {
    if matches!(kind, HistoryRequestKind::PostPromptSync) {
        state.post_prompt_session_sync_pending = false;
    }
    history_request_failure(error)
}

fn handle_history_backend_event(
    state: &mut UiState,
    event: &BackendEvent,
) -> Option<Vec<UiEffect>> {
    let mut request = state.history_request.take()?;
    match capture_history_event(&mut request, event) {
        HistoryCapture::Ignored => {
            state.history_request = Some(request);
            return None;
        }
        HistoryCapture::Failed(error) => {
            return Some(finish_history_request_failure(state, &request.kind, error));
        }
        HistoryCapture::Captured => {}
    }
    if request.completion.is_none() || request.report.is_none() {
        state.history_request = Some(request);
        return Some(Vec::new());
    }
    let report = request.report.take().expect("checked above");
    Some(apply_history_report(
        state,
        request.kind,
        request.active_leaf_may_advance,
        report,
    ))
}

/// What one backend event did to the pending history request.
enum HistoryCapture {
    /// The event belongs to another command.
    Ignored,
    /// The request recorded the event's report or its command's completion.
    Captured,
    /// The event ends the request with this error.
    Failed(String),
}

/// Records the report or the `get_messages` completion of the pending request.
/// A second report, a projection failure or a failed command ends it.
fn capture_history_event(request: &mut HistoryRequest, event: &BackendEvent) -> HistoryCapture {
    match event {
        BackendEvent::MessagesReported {
            command_id,
            messages,
        } if command_id == &request.command_id => {
            if request.report.is_some() {
                return HistoryCapture::Failed("duplicate history report".into());
            }
            request.report = Some(messages.clone());
            HistoryCapture::Captured
        }
        BackendEvent::MessagesProjectionFailed { command_id, error }
            if command_id == &request.command_id =>
        {
            HistoryCapture::Failed(error.clone())
        }
        BackendEvent::CommandFinished {
            command_id,
            command_type,
            ok,
            error,
        } if command_id == &request.command_id && command_type == "get_messages" => {
            if !ok {
                return HistoryCapture::Failed(
                    error
                        .as_deref()
                        .map(|error| bounded_session_text(error, SESSION_NOTICE_MAX_BYTES))
                        .unwrap_or_else(|| "backend reported failure".into()),
                );
            }
            if request.completion.is_none() {
                request.completion = Some(SessionCompletion {
                    ok: true,
                    error: None,
                });
            }
            HistoryCapture::Captured
        }
        _ => HistoryCapture::Ignored,
    }
}

/// Applies a complete report to the kind of history request that asked for it.
fn apply_history_report(
    state: &mut UiState,
    kind: HistoryRequestKind,
    active_leaf_may_advance: bool,
    report: SessionMessages,
) -> Vec<UiEffect> {
    match kind {
        HistoryRequestKind::RecoverLive { gap } => {
            apply_live_recovery(state, gap, active_leaf_may_advance, report)
        }
        HistoryRequestKind::PostPromptSync => apply_post_prompt_sync(state, report),
        HistoryRequestKind::Older { cursor } | HistoryRequestKind::Newer { cursor }
            if is_stale_history_page(state, &cursor, active_leaf_may_advance, &report) =>
        {
            history_request_failure("stale, duplicate, or malformed history page".into())
        }
        HistoryRequestKind::Older { .. } => apply_older_page(state, report),
        HistoryRequestKind::Newer { .. } => apply_newer_page(state, report),
        HistoryRequestKind::Latest => apply_latest_history(state, active_leaf_may_advance, report),
        HistoryRequestKind::ExactDetail { target, entry_id } => {
            apply_exact_detail(state, target, &entry_id, active_leaf_may_advance, report)
        }
    }
}

/// Merges a page recovered from an evicted live-history gap into the transcript
/// and the durable entry order. It fails when the session, branch or gap changed
/// while the page loaded, or when the page does not advance the gap.
fn apply_live_recovery(
    state: &mut UiState,
    gap: crate::transcript::LiveHistoryGap,
    active_leaf_may_advance: bool,
    report: SessionMessages,
) -> Vec<UiEffect> {
    let valid_scope = same_history_scope(&state.history, &report, active_leaf_may_advance);
    let valid_gap = state
        .transcript
        .live_history_gap()
        .is_some_and(|current| current == &gap);
    if !valid_scope || !valid_gap || !live_recovery_page_is_valid(&gap, &report) {
        return history_request_failure(
            "live history changed or its durable page is unavailable; scroll up to retry".into(),
        );
    }
    let next = if gap.cursor.is_none() {
        report.durable_entry_ids.first().cloned()
    } else {
        report.next_before_entry_id.clone()
    };
    let page = match state
        .transcript
        .prepare_live_recovery_page(&report.transcript, &report.source_messages)
    {
        Ok(page) => page,
        Err(error) => {
            return history_request_failure(format!(
                "live history could not be recovered: {error}"
            ));
        }
    };
    let successor = state.transcript.live_gap_successor_origin();
    let anchor = state
        .transcript
        .recover_live_page(&page, &report.durable_entry_ids, next.clone());
    let order = &mut state.history.represented_durable_entry_order;
    let crosses_oldest = order
        .first()
        .is_some_and(|id| report.durable_entry_ids.contains(id));
    let evict_newest = !gap.has_historical_prefix
        || crosses_oldest
        || gap
            .cursor
            .as_ref()
            .is_some_and(|cursor| order.first() == Some(cursor));
    let insertion = order
        .iter()
        .position(|id| report.durable_entry_ids.contains(id) || gap.cursor.as_ref() == Some(id))
        .or_else(|| {
            successor
                .as_ref()
                .and_then(|id| order.iter().position(|existing| existing == id))
        })
        .unwrap_or(order.len());
    order.retain(|id| !report.durable_entry_ids.contains(id));
    let insertion = insertion.min(order.len());
    order.splice(insertion..insertion, report.durable_entry_ids);
    state.history.active_leaf_id = report.active_leaf_id;
    if evict_newest {
        state.history.oldest_cursor = next;
    }
    sync_represented_history(state);

    clear_evicted_exact_detail(state);
    let mut effects = Vec::new();
    if let Some((from, to)) = anchor {
        effects.push(UiEffect::ReanchorTranscript { from, to });
    }
    effects.extend([
        UiEffect::HistoryWindowChanged { older: true },
        UiEffect::RequestRender,
    ]);
    effects
}

/// Whether a recovered page continues the gap: with a cursor it must sit
/// before the cursor, hold neither end of the gap, and name its own first
/// entry as the next cursor unless it reaches the gap's oldest entry or the
/// session's start. Without a cursor it must be exactly the gap's newest entry.
fn live_recovery_page_is_valid(
    gap: &crate::transcript::LiveHistoryGap,
    report: &SessionMessages,
) -> bool {
    let Some(cursor) = &gap.cursor else {
        return report.durable_entry_ids == [gap.newest.clone()];
    };
    (!report.durable_entry_ids.is_empty()
        || (gap.until_start && report.next_before_entry_id.is_none()))
        && !report.durable_entry_ids.contains(cursor)
        && !report.durable_entry_ids.contains(&gap.newest)
        && report
            .next_before_entry_id
            .as_ref()
            .is_none_or(|next| Some(next) == report.durable_entry_ids.first() && next != cursor)
        && (report.next_before_entry_id.is_some()
            || report.durable_entry_ids.contains(&gap.oldest)
            || gap.until_start)
}

/// Records the session a completed prompt persisted to, keeping the name the
/// TUI already knows. It fails when the prompt reported a different session.
fn apply_post_prompt_sync(state: &mut UiState, report: SessionMessages) -> Vec<UiEffect> {
    state.post_prompt_session_sync_pending = false;
    let Some(mut refreshed) = report.session else {
        return history_request_failure(
            "completed prompt did not report its persisted session".into(),
        );
    };
    let existing = state
        .selected_session
        .as_ref()
        .or(state.history.session.as_ref());
    if existing.is_some_and(|selected| !same_session(selected, &refreshed)) {
        return history_request_failure(
            "completed prompt reported another persisted session".into(),
        );
    }
    // The first sync includes titles saved before we knew this session's ID.
    if refreshed.session_name.is_none() {
        refreshed.session_name = existing.and_then(|session| session.session_name.clone());
    }
    state.last_session = Some(refreshed.session_id.clone());
    state.selected_session = Some(refreshed.clone());
    state.history.session = Some(refreshed);
    state.history.active_leaf_id = report.active_leaf_id;
    vec![UiEffect::RequestRender]
}

/// An older or newer page is stale when it belongs to another session or branch,
/// is empty, or repeats its cursor or an entry the window already shows.
fn is_stale_history_page(
    state: &UiState,
    cursor: &str,
    active_leaf_may_advance: bool,
    report: &SessionMessages,
) -> bool {
    !same_history_scope(&state.history, report, active_leaf_may_advance)
        || report.durable_entry_ids.is_empty()
        || report.durable_entry_ids.iter().any(|entry_id| {
            entry_id == cursor
                || state
                    .history
                    .represented_durable_entry_ids
                    .contains(entry_id)
        })
}

fn apply_older_page(state: &mut UiState, report: SessionMessages) -> Vec<UiEffect> {
    if !state.transcript.prepend_history_page(&report.transcript) {
        return history_request_failure("history page cannot be merged safely".into());
    }
    state.history.active_leaf_id = report.active_leaf_id;
    state
        .history
        .represented_durable_entry_order
        .splice(0..0, report.durable_entry_ids);
    state.history.oldest_cursor = report.next_before_entry_id;
    sync_represented_history(state);
    background_processes::close_stopped_cards(state);

    clear_evicted_exact_detail(state);
    vec![
        UiEffect::HistoryWindowChanged { older: true },
        UiEffect::RequestRender,
    ]
}

fn apply_newer_page(state: &mut UiState, report: SessionMessages) -> Vec<UiEffect> {
    if !state.transcript.append_history_page(&report.transcript) {
        return history_request_failure("history page cannot be merged safely".into());
    }
    state.history.active_leaf_id = report.active_leaf_id;
    state
        .history
        .represented_durable_entry_order
        .extend(report.durable_entry_ids);
    state.history.newest_cursor = report.next_after_entry_id;
    state.history.tail_evicted = state.history.newest_cursor.is_some();
    sync_represented_history(state);
    background_processes::close_stopped_cards(state);

    clear_evicted_exact_detail(state);
    vec![
        UiEffect::HistoryWindowChanged { older: false },
        UiEffect::RequestRender,
    ]
}

fn apply_latest_history(
    state: &mut UiState,
    active_leaf_may_advance: bool,
    report: SessionMessages,
) -> Vec<UiEffect> {
    if !same_history_scope(&state.history, &report, active_leaf_may_advance) {
        return history_request_failure(
            "latest history belongs to another session or branch".into(),
        );
    }
    install_history_snapshot(state, report);
    vec![UiEffect::ReplaceTranscript, UiEffect::RequestRender]
}

/// Opens the exact tool detail fetched for one historical row. The report must
/// hold only that row's durable entry, and the row must still want exact detail.
fn apply_exact_detail(
    state: &mut UiState,
    target: crate::transcript::TranscriptEntryId,
    entry_id: &str,
    active_leaf_may_advance: bool,
    report: SessionMessages,
) -> Vec<UiEffect> {
    if !same_history_scope(&state.history, &report, active_leaf_may_advance)
        || report.durable_entry_ids.len() != 1
        || report.durable_entry_ids.first().map(String::as_str) != Some(entry_id)
        || state.transcript.durable_entry_id(target) != Some(entry_id)
        || state
            .transcript
            .exact_historical_detail_target(target)
            .is_none()
    {
        return history_request_failure("exact detail did not match the selected row".into());
    }
    let Some(result) = report.exact_tool_result.as_ref() else {
        return history_request_failure("selected persisted row has no tool detail".into());
    };
    let Some(presentation) = state.transcript.exact_historical_detail(target, result) else {
        return history_request_failure("selected tool detail is unavailable".into());
    };
    state.history.active_leaf_id = report.active_leaf_id;
    state.history.active_exact_detail = Some(ActiveExactDetail {
        target,
        presentation,
    });
    vec![UiEffect::OpenExactDetail(target), UiEffect::RequestRender]
}

/// One queue's messages as the backend reports them, with per-message image data
/// (counts or the images themselves) that is empty or aligned with `contents`.
pub(crate) struct ReportedMessages<T> {
    pub contents: Vec<String>,
    pub images: Vec<T>,
}

fn apply_queue_update(
    state: &mut UiState,
    steering: ReportedMessages<usize>,
    follow_up: ReportedMessages<usize>,
) {
    let mut new_steering =
        state
            .queue
            .replace(QueueKind::Steering, steering.contents, steering.images);
    let mut new_follow_up =
        state
            .queue
            .replace(QueueKind::FollowUp, follow_up.contents, follow_up.images);
    let mut pending = state
        .pending_queue_submissions
        .iter()
        .filter(|(_, pending)| !pending.observed_queue_update)
        .map(|(command_id, pending)| {
            (
                command_id.clone(),
                pending.kind,
                pending.content.clone(),
                pending.local_order,
            )
        })
        .collect::<Vec<_>>();
    pending.sort_by_key(|(_, _, _, local_order)| *local_order);

    for (command_id, kind, content, local_order) in pending {
        let candidates = match kind {
            QueueKind::Steering => &mut new_steering,
            QueueKind::FollowUp => &mut new_follow_up,
        };
        let Some(index) = candidates
            .iter()
            .position(|identity| state.queue.item_matches(kind, *identity, &content))
        else {
            continue;
        };
        let identity = candidates.remove(index);
        let local_display = state
            .pending_queue_submissions
            .get_mut(&command_id)
            .and_then(|pending| {
                pending.observed_queue_update = true;
                pending.local_display.take()
            });
        state
            .queue
            .assign_local_metadata(kind, identity, local_order, local_display);
    }
    state
        .pending_queue_submissions
        .retain(|_, pending| pending.completion != Some(true) || !pending.observed_queue_update);
    enforce_queue_echo_presentation_budget(state);
}

fn finish_pending_queue_restore(state: &mut UiState) -> Vec<UiEffect> {
    let Some(pending) = state.pending_queue_restore.as_ref() else {
        return Vec::new();
    };
    if pending.completion == Some(false) {
        state.pending_queue_restore = None;
        return Vec::new();
    }
    if pending.completion != Some(true) || !pending.removal_received {
        return Vec::new();
    }
    let pending = state
        .pending_queue_restore
        .take()
        .expect("checked pending queue restore");
    pending
        .removed_content
        .map(|content| UiEffect::RestoreDraft {
            content,
            local_order: None,
            images: pending.removed_images,
        })
        .into_iter()
        .collect::<Vec<_>>()
}

fn handle_queue_items_removed(
    state: &mut UiState,
    command_id: String,
    operation: QueueRemovalOperation,
    kind: Option<QueueKind>,
    steering: ReportedMessages<ComposerImages>,
    follow_up: ReportedMessages<ComposerImages>,
) -> Vec<UiEffect> {
    if operation == QueueRemovalOperation::Clear {
        for queue_kind in [QueueKind::Steering, QueueKind::FollowUp] {
            if kind.is_none() || kind == Some(queue_kind) {
                for message in state.queue.messages_mut(queue_kind) {
                    message.local_display = None;
                }
            }
        }
        for pending in state.pending_queue_submissions.values_mut() {
            if kind.is_none() || kind == Some(pending.kind) {
                pending.local_display = None;
            }
        }
    }
    let pending_kind = {
        let Some(pending) = state.pending_queue_restore.as_ref() else {
            return Vec::new();
        };
        if pending.command_id != command_id
            || operation != QueueRemovalOperation::Pop
            || kind != Some(pending.kind)
        {
            return Vec::new();
        }
        pending.kind
    };
    let removed = match pending_kind {
        QueueKind::Steering => steering,
        QueueKind::FollowUp => follow_up,
    };
    let removed_content = removed.contents.into_iter().next();
    let removed_images = removed.images.into_iter().next().unwrap_or_default();
    if let Some(content) = removed_content.as_deref() {
        state.queue.remove_last(pending_kind, content);
    }
    let pending = state
        .pending_queue_restore
        .as_mut()
        .expect("checked pending queue restore");
    pending.removal_received = true;
    pending.removed_content = removed_content;
    pending.removed_images = removed_images;
    finish_pending_queue_restore(state)
}

fn handle_queue_command_finished(
    state: &mut UiState,
    command_id: String,
    command_type: String,
    ok: bool,
) -> Option<Vec<UiEffect>> {
    if let Some(pending) = state.pending_queue_submissions.get_mut(&command_id) {
        let expected_command_type = match pending.kind {
            QueueKind::Steering => "steer",
            QueueKind::FollowUp => "follow_up",
        };
        if expected_command_type != command_type {
            return None;
        }
        if pending.completion.is_some() {
            return Some(Vec::new());
        }
        pending.completion = Some(ok);
        let content = pending.content.clone();
        let images = std::mem::take(&mut pending.images);
        let local_order = pending.local_order;
        let observed = pending.observed_queue_update;
        if !ok || observed {
            state.pending_queue_submissions.remove(&command_id);
        }
        return Some(if ok {
            vec![UiEffect::RecordPromptHistory(content)]
        } else {
            vec![UiEffect::RestoreDraft {
                content,
                local_order: Some(local_order),
                images,
            }]
        });
    }
    let pending = state.pending_queue_restore.as_mut()?;
    if pending.command_id != command_id || command_type != "pop_queue" {
        return None;
    }
    pending.completion = Some(ok);
    Some(finish_pending_queue_restore(state))
}

fn connection_failure(operation: &str, error: Option<String>) -> Vec<UiEffect> {
    let detail = error.unwrap_or_else(|| "backend reported failure".into());
    vec![
        UiEffect::Notice(bounded_session_text(
            &format!("{operation} failed: {detail}"),
            SESSION_NOTICE_MAX_BYTES,
        )),
        UiEffect::RequestRender,
    ]
}

fn adopt_connection_catalog(
    state: &mut UiState,
    catalog: ConnectionCatalogSnapshot,
) -> Vec<UiEffect> {
    state.connection_catalog = catalog;
    vec![
        UiEffect::ConnectionCatalogUpdated(state.connection_catalog.clone()),
        UiEffect::RequestRender,
    ]
}

fn handle_connection_backend_event(
    state: &mut UiState,
    event: &BackendEvent,
) -> Option<Vec<UiEffect>> {
    let mut operation = state.connection_operation.take()?;
    let mut effects = Vec::new();
    let captured = match &mut operation {
        ConnectionOperation::Catalog {
            command_id,
            command_type,
            report,
            completion,
        } => capture_connection_catalog(event, command_id, command_type, report, completion),
        ConnectionOperation::DeviceCode {
            command_id,
            provider,
            report,
            challenge,
            progress,
            completion,
            ..
        } => capture_device_code(
            event,
            command_id,
            provider,
            report,
            challenge,
            progress,
            completion,
            &mut effects,
        ),
    };
    if !captured {
        state.connection_operation = Some(operation);
        return None;
    }
    Some(finish_connection_operation(state, operation, effects))
}

fn capture_connection_catalog(
    event: &BackendEvent,
    command_id: &str,
    command_type: &str,
    report: &mut Option<ConnectionCatalogSnapshot>,
    completion: &mut Option<SessionCompletion>,
) -> bool {
    match event {
        BackendEvent::ConnectionCatalogReported {
            command_id: received,
            catalog,
        } if received == command_id => {
            if report.is_none() {
                *report = Some(catalog.clone());
            }
            true
        }
        BackendEvent::CommandFinished {
            command_id: received,
            command_type: received_type,
            ok,
            error,
        } if received == command_id && received_type == command_type => {
            if completion.is_none() {
                *completion = Some(SessionCompletion {
                    ok: *ok,
                    error: error.clone(),
                });
            }
            true
        }
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn capture_device_code(
    event: &BackendEvent,
    command_id: &str,
    provider: &str,
    report: &mut Option<ConnectionCatalogSnapshot>,
    challenge: &mut Option<DeviceCodeChallenge>,
    progress: &mut Option<DeviceCodeProgress>,
    completion: &mut Option<SessionCompletion>,
    effects: &mut Vec<UiEffect>,
) -> bool {
    match event {
        BackendEvent::ConnectionCatalogReported {
            command_id: received,
            catalog,
        } if received == command_id => {
            if report.is_none() {
                *report = Some(catalog.clone());
            }
            true
        }
        BackendEvent::DeviceCodeReported {
            command_id: received,
            challenge: received_challenge,
        } if received == command_id => {
            if received_challenge.provider == provider && challenge.is_none() {
                *challenge = Some(received_challenge.clone());
                effects.push(UiEffect::ShowDeviceCode(received_challenge.clone()));
                effects.push(UiEffect::RequestRender);
            }
            true
        }
        BackendEvent::DeviceCodeProgress {
            command_id: received,
            progress: received_progress,
        } if received == command_id => {
            if received_progress.provider == provider
                && progress
                    .as_ref()
                    .is_none_or(|previous| received_progress.attempt > previous.attempt)
            {
                *progress = Some(received_progress.clone());
                effects.push(UiEffect::DeviceCodeProgress(received_progress.clone()));
                effects.push(UiEffect::RequestRender);
            }
            true
        }
        BackendEvent::CommandFinished {
            command_id: received,
            command_type,
            ok,
            error,
        } if received == command_id && command_type == "begin_device_code" => {
            if completion.is_none() {
                *completion = Some(SessionCompletion {
                    ok: *ok,
                    error: error.clone(),
                });
            }
            true
        }
        _ => false,
    }
}

fn finish_connection_operation(
    state: &mut UiState,
    operation: ConnectionOperation,
    mut effects: Vec<UiEffect>,
) -> Vec<UiEffect> {
    match operation {
        ConnectionOperation::Catalog {
            command_id,
            command_type,
            report,
            completion,
        } => {
            finish_connection_catalog(state, command_id, command_type, report, completion, effects)
        }
        ConnectionOperation::DeviceCode {
            command_id,
            provider,
            report,
            challenge,
            progress,
            completion,
            cancel_requested,
        } => {
            if let Some(completion) = completion {
                effects.extend(finish_device_code(
                    state,
                    &provider,
                    report,
                    completion,
                    cancel_requested,
                ));
            } else {
                state.connection_operation = Some(ConnectionOperation::DeviceCode {
                    command_id,
                    provider,
                    report,
                    challenge,
                    progress,
                    completion: None,
                    cancel_requested,
                });
            }
            effects
        }
    }
}

fn finish_connection_catalog(
    state: &mut UiState,
    command_id: String,
    command_type: &'static str,
    report: Option<ConnectionCatalogSnapshot>,
    completion: Option<SessionCompletion>,
    mut effects: Vec<UiEffect>,
) -> Vec<UiEffect> {
    match (report, completion) {
        (_, Some(SessionCompletion { ok: false, error })) => {
            connection_failure("Connection request", error)
        }
        (Some(report), Some(SessionCompletion { ok: true, .. })) => {
            effects.extend(adopt_connection_catalog(state, report));
            if command_type == "disconnect_provider" {
                effects.push(UiEffect::Notice("Credentials disconnected.".into()));
            }
            effects
        }
        (None, Some(SessionCompletion { ok: true, .. }))
            if matches!(command_type, "store_api_key" | "disconnect_provider") =>
        {
            effects.extend(adopt_connection_catalog(
                state,
                ConnectionCatalogSnapshot {
                    providers: Vec::new(),
                },
            ));
            effects.push(UiEffect::Notice(
                "Credentials updated, but connection status could not be refreshed.".into(),
            ));
            effects.push(UiEffect::RequestRender);
            effects
        }
        (report, completion) => {
            state.connection_operation = Some(ConnectionOperation::Catalog {
                command_id,
                command_type,
                report,
                completion,
            });
            effects
        }
    }
}

fn finish_device_code(
    state: &mut UiState,
    provider: &str,
    report: Option<ConnectionCatalogSnapshot>,
    completion: SessionCompletion,
    cancel_requested: bool,
) -> Vec<UiEffect> {
    if !completion.ok {
        let mut effects = vec![UiEffect::FinishDeviceCode];
        if cancel_requested {
            effects.push(UiEffect::Notice("Device login cancelled.".into()));
            effects.push(UiEffect::RequestRender);
        } else {
            effects.extend(connection_failure("Device login", completion.error));
        }
        return effects;
    }
    if let Some(report) = report {
        let mut effects = adopt_connection_catalog(state, report);
        effects.push(UiEffect::FinishDeviceCode);
        effects.push(UiEffect::Notice(bounded_session_text(
            &format!("Connected: {provider}"),
            SESSION_NOTICE_MAX_BYTES,
        )));
        effects.push(UiEffect::RequestRender);
        return effects;
    }
    let mut effects = adopt_connection_catalog(
        state,
        ConnectionCatalogSnapshot {
            providers: Vec::new(),
        },
    );
    effects.push(UiEffect::FinishDeviceCode);
    effects.push(UiEffect::Notice(bounded_session_text(
        &format!("Connected: {provider}. Connection status could not be refreshed."),
        SESSION_NOTICE_MAX_BYTES,
    )));
    effects.push(UiEffect::RequestRender);
    effects
}

fn handle_backend_event(
    state: &mut UiState,
    event: BackendEvent,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ProtocolDecodeError> {
    let event = match event {
        BackendEvent::HistoryPageReceived { command_id, page } => {
            page.project(command_id, state.session_operation.as_ref())
        }
        other => other,
    };
    if let Some(ignored) = &state.ignored_wake {
        if matches!(&event, BackendEvent::CommandFinished { command_id, .. } if command_id == ignored)
        {
            state.ignored_wake = None;
            return Ok(Vec::new());
        }
        // Nothing else runs until the wake stops, so every run event is the wake's.
        if is_run_event(&event) {
            return Ok(Vec::new());
        }
    }
    if let Some(effects) = observe_backend_event(state, &event, ids)? {
        return Ok(effects);
    }
    match event {
        BackendEvent::MessageOrigin {
            entry_id,
            tool_call_ids,
            event,
        } => observe_message_origin(state, &entry_id, &tool_call_ids, *event, ids),
        BackendEvent::Diagnostic(message) => Ok(report_diagnostic(state, message)),
        BackendEvent::MessageStarted { turn } => {
            if let Some(run) = state.run_progress.as_mut() {
                run.turn = run.turn.max(turn);
                run.streaming_bytes = 0;
            }
            state.transcript.begin_message(turn);
            Ok(vec![UiEffect::RequestRender])
        }
        BackendEvent::MessageDelta {
            turn,
            delta,
            content_kind: MessageContentKind::Text,
        } => {
            if let Some(run) = state.run_progress.as_mut() {
                run.streaming_bytes = run.streaming_bytes.saturating_add(delta.len() as u64);
            }
            if state.stream_pacing {
                state.transcript.append_paced_message_delta(turn, &delta);
            } else {
                state.transcript.append_message_delta(turn, &delta);
            }
            Ok(vec![UiEffect::RequestRender])
        }
        BackendEvent::MessageDelta {
            turn,
            delta,
            content_kind: MessageContentKind::Thinking,
        } => {
            if let Some(run) = state.run_progress.as_mut() {
                run.streaming_bytes = run.streaming_bytes.saturating_add(delta.len() as u64);
            }
            state.transcript.append_thinking_delta(turn, &delta);
            Ok(vec![UiEffect::RequestRender])
        }
        BackendEvent::WebSearch { turn, search } => {
            state.transcript.observe_search(turn, search);
            Ok(vec![UiEffect::RequestRender])
        }
        BackendEvent::ToolExecutionEnded { call_id } => {
            Ok(if clear_settled_child_approval(state, &call_id) {
                vec![UiEffect::RequestRender]
            } else {
                Vec::new()
            })
        }
        BackendEvent::MessageDelta { .. }
        | BackendEvent::SettingsReloaded { .. }
        | BackendEvent::PluginsReported { .. }
        | BackendEvent::Other { .. } => Ok(Vec::new()),
        BackendEvent::MessageCompleted {
            turn,
            content,
            cost,
            output_tokens,
        } => {
            record_message_completed(state, turn, content, cost, output_tokens);
            Ok(vec![UiEffect::RequestRender])
        }
        BackendEvent::DirectoryChanged { previous, cwd } => {
            state
                .transcript
                .attach_directory_change(Some(previous), cwd);
            Ok(vec![UiEffect::RequestRender])
        }
        BackendEvent::WorkspaceReported {
            cwd,
            git_branch,
            session_images_dir,
        } => {
            if state
                .workspace_cwd
                .as_ref()
                .is_some_and(|previous| previous != &cwd)
            {
                state.saved_session_attachment = None;
            }
            if let Some(dir) = session_images_dir {
                state.default_session_images_dir = Some(dir);
            }
            state.transcript.set_tool_cwd(&cwd);
            state.workspace_cwd = Some(cwd);
            state.git_branch = git_branch;
            Ok(vec![UiEffect::RequestRender])
        }
        BackendEvent::RunCompleted(totals) => Ok(finish_run(state, totals)),
        BackendEvent::ToolCall(input) => {
            let call_id = input.call_id.clone();
            background_processes::observe_tool_call(state, &input);
            let target = state.transcript.observe_tool_call(input);
            state.transcript.attach_tool_origin(target, &call_id);
            Ok(vec![UiEffect::RequestRender])
        }
        BackendEvent::ToolTargetResolved(resolved) => {
            Ok(if state.transcript.observe_tool_target(&resolved) {
                vec![UiEffect::RequestRender]
            } else {
                Vec::new()
            })
        }
        BackendEvent::ToolApprovalRequested(pending) => request_tool_approval(state, pending, ids),
        BackendEvent::ToolAutoApproved { call_id, note } => {
            state.transcript.observe_auto_approved(&call_id);
            state
                .transcript
                .observe_approval_note(&call_id, note.as_deref());
            Ok(vec![UiEffect::RequestRender])
        }
        BackendEvent::ToolApprovalReviewed { call_id, note } => {
            state
                .transcript
                .observe_approval_note(&call_id, Some(&note));
            Ok(vec![UiEffect::RequestRender])
        }
        BackendEvent::ToolApprovalResolved {
            call_id,
            name: _,
            approved,
            reason,
        } => {
            state
                .transcript
                .observe_approval_resolved(&call_id, approved, reason.as_deref());
            if state
                .pending_approval
                .as_ref()
                .is_some_and(|pending| bounded_identity(&pending.call_id) == call_id)
            {
                state.pending_approval = None;
                restore_active_or_idle(state);
            }
            Ok(vec![UiEffect::RequestRender])
        }
        BackendEvent::ToolExecutionProgress { call_id, progress } => {
            let changed = state.transcript.observe_tool_progress(&call_id, &progress);
            Ok(if changed {
                vec![UiEffect::RequestRender]
            } else {
                Vec::new()
            })
        }
        BackendEvent::ScriptCallStarted {
            parent_call_id,
            call_id,
            tool,
            arguments,
        } => {
            let changed = state
                .transcript
                .observe_script_call(&parent_call_id, |script| {
                    script.call_started(&call_id, &tool, arguments)
                });
            Ok(if changed {
                vec![UiEffect::RequestRender]
            } else {
                Vec::new()
            })
        }
        BackendEvent::ScriptCallEnded {
            parent_call_id,
            call,
        } => {
            let changed = state
                .transcript
                .observe_script_call(&parent_call_id, |script| script.call_ended(call));
            Ok(if changed {
                vec![UiEffect::RequestRender]
            } else {
                Vec::new()
            })
        }
        BackendEvent::ToolResult(result) => {
            let call_id = result.call_id.clone();
            clear_settled_child_approval(state, &call_id);
            let target = state.transcript.observe_tool_result(*result.clone());
            state.transcript.resolve_history_call(target, &call_id);
            background_processes::observe_tool_result(state, &result);
            Ok(vec![UiEffect::RequestRender])
        }
        BackendEvent::TrustRequested {
            request_id,
            project_path,
        } => request_trust(state, request_id, project_path, ids),
        BackendEvent::ProjectConfigApplied {
            provider,
            model,
            effort,
        } => apply_project_config(state, provider, model, effort, ids),
        BackendEvent::QueueSnapshot(snapshot) => {
            queue_management::apply_snapshot(state, snapshot);
            Ok(vec![UiEffect::RequestRender])
        }
        BackendEvent::QueueUpdated {
            steering,
            follow_up,
            steering_image_counts,
            follow_up_image_counts,
        } => {
            apply_queue_update(
                state,
                ReportedMessages {
                    contents: steering,
                    images: steering_image_counts,
                },
                ReportedMessages {
                    contents: follow_up,
                    images: follow_up_image_counts,
                },
            );
            Ok(vec![UiEffect::RequestRender])
        }
        BackendEvent::QueueItemsRemoved {
            command_id,
            operation,
            kind,
            steering,
            follow_up,
            steering_images,
            follow_up_images,
        } => Ok(handle_queue_items_removed(
            state,
            command_id,
            operation,
            kind,
            ReportedMessages {
                contents: steering,
                images: steering_images,
            },
            ReportedMessages {
                contents: follow_up,
                images: follow_up_images,
            },
        )),
        BackendEvent::ProcessEnded {
            process_id,
            command,
            state: ended,
            exit_code,
            duration_ms,
        } => {
            state.transcript.observe_process_ended(
                &process_id,
                &background_processes::command_line(&command),
                ended,
                exit_code,
                duration_ms,
            );
            background_processes::observe_process_ended(
                state,
                &process_id,
                &command,
                ended,
                exit_code,
            );
            Ok(vec![UiEffect::RequestRender])
        }
        BackendEvent::QueueMessageInjected {
            kind,
            content,
            images,
            image_parts,
        } => {
            let mut local_display = state
                .queue
                .remove_first(kind, &content)
                .and_then(|message| message.local_display);
            if !images.is_empty() {
                let base = local_display.as_deref().unwrap_or(&content);
                local_display = Some(composer_images::with_image_lines(base, &images));
            }
            state
                .transcript
                .append_injected_prompt(content, local_display, image_parts);
            Ok(vec![UiEffect::RequestRender])
        }
        BackendEvent::SessionTitleGenerated(title) => {
            let Some(selected) = state.selected_session.as_mut() else {
                return Ok(Vec::new());
            };
            if !same_session(selected, &title) || selected.session_name.is_some() {
                return Ok(Vec::new());
            }
            selected.session_name = title.session_name.clone();
            if let Some(history) = state.history.session.as_mut()
                && same_session(history, &title)
            {
                history.session_name = title.session_name;
            }
            Ok(vec![UiEffect::RequestRender])
        }
        BackendEvent::StartupHistoryPreview { lines } => {
            if let Some(SessionOperation::StartupHydration {
                initial_excerpt,
                loaded: None,
                report: None,
                ..
            }) = &mut state.session_operation
                && initial_excerpt.is_empty()
            {
                *initial_excerpt = lines;
                return Ok(vec![UiEffect::RequestRender]);
            }
            Ok(Vec::new())
        }
        BackendEvent::GitDiffReported { .. }
        | BackendEvent::ProjectFilesReported { .. }
        | BackendEvent::ProjectFilesInvalidated(_)
        | BackendEvent::SkillCatalogReported { .. }
        | BackendEvent::SkillCatalogUpdated(_)
        | BackendEvent::PluginsCatalogUpdated(_)
        | BackendEvent::McpStatusReported { .. }
        | BackendEvent::McpStatusUpdated(_)
        | BackendEvent::McpSnippetPreviewed { .. }
        | BackendEvent::McpLoginStarted { .. }
        | BackendEvent::PermissionsReported { .. }
        | BackendEvent::TrustReported { .. }
        | BackendEvent::UpdateStatusReported { .. }
        | BackendEvent::UpdateInstalled { .. }
        | BackendEvent::SettingsReported { .. }
        | BackendEvent::CodemodeReported { .. }
        | BackendEvent::SubagentsReported { .. }
        | BackendEvent::ProcessesReported { .. }
        | BackendEvent::ProcessOutputReported { .. }
        | BackendEvent::SessionStatsReported { .. }
        | BackendEvent::ContextEstimated(_)
        | BackendEvent::CompactionStarted(_)
        | BackendEvent::CompactionCompleted(_)
        | BackendEvent::ConnectionCatalogReported { .. }
        | BackendEvent::ModelCatalogReported { .. }
        | BackendEvent::CommandCatalogReported { .. }
        | BackendEvent::StateReported { .. }
        | BackendEvent::DeviceCodeReported { .. }
        | BackendEvent::DeviceCodeProgress { .. }
        | BackendEvent::SessionsReported { .. }
        | BackendEvent::SessionSelected { .. }
        | BackendEvent::SessionNameChanged { .. }
        | BackendEvent::SessionDeleted { .. }
        | BackendEvent::SessionCloned { .. }
        | BackendEvent::SessionForked { .. }
        | BackendEvent::SessionTreeReported { .. }
        | BackendEvent::SessionTreeNavigated { .. }
        | BackendEvent::SessionTreeUnreverted { .. }
        | BackendEvent::HistoryPageReceived { .. }
        | BackendEvent::MessagesReported { .. }
        | BackendEvent::MessagesProjectionFailed { .. } => Ok(Vec::new()),
        BackendEvent::CommandFinished {
            command_id,
            command_type,
            ok,
            error,
        } => finish_command(state, command_id, command_type, ok, error, ids),
        BackendEvent::ShellProgress {
            command_id,
            stdout_tail,
            stderr_tail,
            stdout_bytes,
            stderr_bytes,
        } => {
            let Some(active) = state.active_user_shell.as_mut() else {
                return Ok(Vec::new());
            };
            if active.command_id != command_id {
                return Ok(Vec::new());
            }
            active.progress_sequence = active.progress_sequence.saturating_add(1);
            let changed = state.transcript.observe_user_shell_progress(
                active.entry_id,
                &ToolProgressInput {
                    sequence: active.progress_sequence,
                    stdout_tail,
                    stderr_tail,
                    stdout_bytes,
                    stderr_bytes,
                },
            );
            Ok(if changed {
                vec![UiEffect::RequestRender]
            } else {
                Vec::new()
            })
        }
        BackendEvent::ShellCompleted {
            command_id,
            command,
            exit_code,
            output,
            truncated,
            timed_out,
            cancelled,
            duration_ms,
            error,
        } => {
            let Some(active) = state.active_user_shell.take() else {
                return Ok(Vec::new());
            };
            if active.command_id != command_id {
                state.active_user_shell = Some(active);
                return Ok(Vec::new());
            }
            state.transcript.observe_user_shell_completed(
                active.entry_id,
                exit_code,
                &output,
                truncated,
                timed_out,
                cancelled,
                duration_ms,
                error.as_deref(),
            );
            let attachment = ShellOutputAttachment {
                command_id,
                entry_id: active.entry_id,
                command: if command.is_empty() {
                    active.command
                } else {
                    command
                },
                exit_code,
                output,
                truncated,
                timed_out,
                cancelled,
            };
            if state.recent_shell_outputs.len() >= MAX_RECENT_SHELL_OUTPUTS {
                state.recent_shell_outputs.remove(0);
            }
            state.recent_shell_outputs.push(attachment);
            Ok(vec![UiEffect::RequestRender])
        }
        BackendEvent::WakeStarted { command_id } => Ok(adopt_wake_run(state, command_id)),
    }
}

/// Events a run produces, which belong to whichever run is going.
fn is_run_event(event: &BackendEvent) -> bool {
    match event {
        BackendEvent::MessageOrigin { .. }
        | BackendEvent::ToolExecutionEnded { .. }
        | BackendEvent::ToolExecutionProgress { .. }
        | BackendEvent::ScriptCallStarted { .. }
        | BackendEvent::ScriptCallEnded { .. }
        | BackendEvent::MessageStarted { .. }
        | BackendEvent::MessageDelta { .. }
        | BackendEvent::WebSearch { .. }
        | BackendEvent::MessageCompleted { .. }
        | BackendEvent::RunCompleted(_)
        | BackendEvent::ToolCall(_)
        | BackendEvent::ToolTargetResolved(_)
        | BackendEvent::ToolApprovalRequested(_)
        | BackendEvent::ToolAutoApproved { .. }
        | BackendEvent::ToolApprovalReviewed { .. }
        | BackendEvent::ToolApprovalResolved { .. }
        | BackendEvent::ToolResult(_)
        | BackendEvent::CompactionStarted(_)
        | BackendEvent::CompactionCompleted(_) => true,
        BackendEvent::Other { event_type } => {
            event_type.starts_with("agent.") || event_type.starts_with("turn.")
        }
        _ => false,
    }
}

/// Shows a run the backend started by itself as if the user had sent it: busy, with
/// its prompt row, and cancelled by Esc. If this frontend already has a command in
/// flight, the wake is ignored until it finishes.
fn adopt_wake_run(state: &mut UiState, command_id: String) -> Vec<UiEffect> {
    if state.current_command.is_some() {
        // This frontend's prompt reached the backend after the wake started, and
        // the backend cancels the wake for it.
        state.ignored_wake = Some(command_id);
        return Vec::new();
    }
    state.last_command_error = None;
    state.last_command_failed = false;
    state.view_status = ViewStatus::Running;
    state.interaction_status = InteractionStatus::Running;
    state.current_command = Some(ActiveCommand {
        id: command_id,
        command_type: ActiveCommandType::Wake,
    });
    state.pending_approval = None;
    state.cancel_requested = false;
    state.context.operation_started();
    // The label is the row's text, not a display over an empty prompt, so it survives
    // the transcript dropping display overrides from older rows.
    let prompt = state
        .transcript
        .append_prompt(background_processes::WAKE_PROMPT_LABEL.to_owned());
    state.run_progress = Some(RunProgress::new(prompt));
    state.finished_run_cost = None;
    vec![UiEffect::RequestRender]
}

/// Offers the event to each feature that tracks its own requests, in order, and
/// returns the first one's effects. `None` leaves the event to the transcript.
fn observe_backend_event(
    state: &mut UiState,
    event: &BackendEvent,
    ids: &mut impl CommandIdSource,
) -> Result<Option<Vec<UiEffect>>, ProtocolDecodeError> {
    if let Some(effects) = queue_management::finish(state, event, ids)? {
        return Ok(Some(effects));
    }
    if let Some(effects) = state.git_diff.observe(event) {
        return Ok(Some(effects));
    }
    if let Some(effects) = state.project_files.observe(event) {
        return Ok(Some(effects));
    }
    // Before discovery, which drops a permissions report it did not ask for.
    if let Some(effects) = reload::observe(state, event, ids)? {
        return Ok(Some(effects));
    }
    if let Some(effects) = plugins::observe(state, event)? {
        return Ok(Some(effects));
    }
    if let Some(effects) = working_directory::observe(state, event) {
        return Ok(Some(effects));
    }
    if let Some(mut effects) = discovery::observe(state, event) {
        effects.extend(discovery::read_permissions_again(state, ids)?);
        // Connecting or changing MCP servers changes whether automatic codemode is on.
        if discovery::codemode_followed(state)
            && matches!(
                event,
                BackendEvent::McpStatusReported { .. } | BackendEvent::McpStatusUpdated(_)
            )
        {
            effects.extend(discovery::codemode(state, None, ids)?);
        }
        effects.extend(discovery::read_codemode_again(state, ids)?);
        return Ok(Some(effects));
    }
    if let Some(effects) = context::observe(state, event, ids)? {
        return Ok(Some(effects));
    }
    if let Some(effects) = background_processes::observe(state, event) {
        return Ok(Some(effects));
    }
    if let Some(effects) = command_controls::observe(state, event, ids)? {
        return Ok(Some(effects));
    }
    if let Some(effects) = model_selection::observe(state, event, ids)? {
        return Ok(Some(effects));
    }
    if let Some(effects) = observe_history_event(state, event, ids)? {
        return Ok(Some(effects));
    }
    if let Some(effects) = handle_session_backend_event(state, event, ids)? {
        return Ok(Some(effects));
    }
    observe_connection_event(state, event, ids)
}

/// Starts the post-prompt session sync once the history request that held it
/// back has finished.
fn observe_history_event(
    state: &mut UiState,
    event: &BackendEvent,
    ids: &mut impl CommandIdSource,
) -> Result<Option<Vec<UiEffect>>, ProtocolDecodeError> {
    let Some(mut effects) = handle_history_backend_event(state, event) else {
        return Ok(None);
    };
    if state.post_prompt_session_sync_pending
        && !state.context.loading()
        && state.history_request.is_none()
    {
        effects.extend(start_post_prompt_session_sync(state, ids)?);
    }
    Ok(Some(effects))
}

/// Reloads the connection catalog once the connection operation that deferred
/// the reload has finished.
fn observe_connection_event(
    state: &mut UiState,
    event: &BackendEvent,
    ids: &mut impl CommandIdSource,
) -> Result<Option<Vec<UiEffect>>, ProtocolDecodeError> {
    let Some(mut effects) = handle_connection_backend_event(state, event) else {
        return Ok(None);
    };
    if state.connection_operation.is_none() && state.connection_catalog_reload_pending {
        effects.extend(reload_connection_catalog_after_configuration(state, ids)?);
    }
    Ok(Some(effects))
}

fn record_message_completed(
    state: &mut UiState,
    turn: u64,
    content: String,
    cost: Option<crate::web_search::MessageCost>,
    output_tokens: Option<u64>,
) -> Option<crate::transcript::TranscriptEntryId> {
    if let Some(run) = state.run_progress.as_mut() {
        let fallback = run.streaming_bytes.div_ceil(4);
        run.completed_output_tokens = run
            .completed_output_tokens
            .saturating_add(output_tokens.unwrap_or(fallback));
        run.streaming_bytes = 0;
    }
    state
        .transcript
        .complete_message_with_cost(turn, content, cost)
}

/// Applies the wrapped event, then records which transcript entry the backend's
/// `entry_id` names. Events with no entry to attach go through
/// `handle_backend_event` unchanged.
fn observe_message_origin(
    state: &mut UiState,
    entry_id: &str,
    tool_call_ids: &[String],
    event: BackendEvent,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ProtocolDecodeError> {
    let assistant = matches!(event, BackendEvent::MessageCompleted { .. });
    let target = match &event {
        BackendEvent::MessageCompleted {
            turn,
            content,
            cost,
            output_tokens,
        } => record_message_completed(state, *turn, content.clone(), cost.clone(), *output_tokens),
        BackendEvent::ToolResult(input) => {
            clear_settled_child_approval(state, &input.call_id);
            let target = state.transcript.observe_tool_result(*input.clone());
            state
                .transcript
                .resolve_history_call(target, &input.call_id);
            background_processes::observe_tool_result(state, input);
            Some(target)
        }
        BackendEvent::ToolExecutionEnded { call_id } => {
            clear_settled_child_approval(state, call_id);
            state.transcript.tool_entry_for_call(call_id)
        }
        BackendEvent::QueueMessageInjected { .. } => {
            handle_backend_event(state, event, ids)?;
            state.transcript.latest_user_entry()
        }
        BackendEvent::Other { event_type } if event_type == "agent.started" => {
            state.transcript.latest_user_entry()
        }
        _ => return handle_backend_event(state, event, ids),
    };
    if let Some(target) = target {
        state.transcript.add_live_origin(target, entry_id);
    }
    if assistant {
        state
            .transcript
            .associate_tool_origins(entry_id, tool_call_ids);
    }
    Ok(vec![UiEffect::RequestRender])
}

/// Shows a diagnostic, or keeps it with the compaction notice while a
/// compaction runs.
fn report_diagnostic(state: &mut UiState, message: String) -> Vec<UiEffect> {
    if state
        .current_command
        .as_ref()
        .is_some_and(|command| command.command_type == ActiveCommandType::Compact)
    {
        state.context.compaction_notice = Some(message);
        state.context.compaction_notice_is_warning = true;
        return vec![UiEffect::RequestRender];
    }
    vec![UiEffect::Diagnostic(message), UiEffect::RequestRender]
}

fn finish_run(state: &mut UiState, totals: crate::transcript::RunTotals) -> Vec<UiEffect> {
    let result = crate::transcript::RunResult {
        duration_ms: totals.duration_ms,
        outcome: crate::transcript::RunOutcome::parse(&totals.outcome),
    };
    let totals = with_session_settings(state, totals);
    // Total the run while its prompt id still finds its replies, steers and
    // follow-ups included.
    state.finished_run_cost = state
        .run_progress
        .and_then(|run| state.transcript.entry_index(run.prompt))
        .map(|index| {
            crate::web_search::CostTotal::of(
                state.transcript.entries()[index + 1..]
                    .iter()
                    .filter_map(|entry| entry.cost()),
            )
        });
    let recorded = state
        .run_progress
        .is_some_and(|run| state.transcript.attach_run_result(run.prompt, result));
    // A run that reported nothing to total keeps no summary row.
    let summarized = state.transcript.attach_run_summary(totals);
    if recorded || summarized {
        vec![UiEffect::RequestRender]
    } else {
        Vec::new()
    }
}

/// Dismisses a child's approval if its parent settled before resolution arrived.
fn clear_settled_child_approval(state: &mut UiState, parent_call_id: &str) -> bool {
    if !state.pending_approval.as_ref().is_some_and(|pending| {
        state
            .transcript
            .has_live_script_child(parent_call_id, &pending.call_id)
    }) {
        return false;
    }
    state.pending_approval = None;
    restore_active_or_idle(state);
    true
}

/// Waits for the user's approval, or rejects the call at once when the user has
/// already asked to cancel the run.
fn request_tool_approval(
    state: &mut UiState,
    pending: PendingApproval,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ProtocolDecodeError> {
    if !state.transcript.has_live_script_call(&pending.call_id) {
        state.transcript.observe_approval_requested(ToolCallInput {
            call_id: bounded_identity(&pending.call_id),
            name: pending.name.clone(),
            arguments: pending.arguments.clone(),
            detail_source: pending.detail_source.clone(),
        });
    }
    if state.cancel_requested {
        let id = ids.next_id(CommandKind::Approval);
        let reason = state.cancelling_approval_reason();
        let command = WispTypedClientRpcCommands::approval(
            &id,
            &pending.call_id,
            false,
            Some(&reason),
            None,
        )?;
        state.pending_approval = None;
        return Ok(vec![
            UiEffect::SendCommand(command),
            UiEffect::RequestRender,
        ]);
    }
    state.pending_approval = Some(pending);
    state.view_status = ViewStatus::WaitingForApproval;
    state.interaction_status = InteractionStatus::WaitingForApproval;
    Ok(vec![UiEffect::RequestRender])
}

/// Waits for the user's trust decision, or declines for this run only when the
/// user has already asked to cancel it.
fn request_trust(
    state: &mut UiState,
    request_id: String,
    project_path: String,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ProtocolDecodeError> {
    if state.cancel_requested {
        let id = ids.next_id(CommandKind::Trust);
        let command = WispTypedClientRpcCommands::trust(
            &id,
            &request_id,
            false,
            Some(CANCELLED_TRUST_REASON),
            Some(true),
        )?;
        state.pending_trust_request_id = None;
        state.pending_trust_project_path = None;
        return Ok(vec![
            UiEffect::SendCommand(command),
            UiEffect::RequestRender,
        ]);
    }
    state.pending_trust_request_id = Some(request_id);
    state.pending_trust_project_path = Some(project_path);
    state.view_status = ViewStatus::WaitingForTrust;
    state.interaction_status = InteractionStatus::WaitingForTrust;
    Ok(vec![UiEffect::RequestRender])
}

/// Records the project's configured model and reloads what depends on it.
fn apply_project_config(
    state: &mut UiState,
    provider: String,
    model: Option<String>,
    effort: Option<String>,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ProtocolDecodeError> {
    if state.provider.as_deref() != Some(provider.as_str()) || state.model != model {
        state.context.invalidate();
    }
    state.provider = Some(provider);
    state.model = model;
    state.effort = effort;
    let mut effects = reload_connection_catalog_after_configuration(state, ids)?;
    effects.extend(model_selection::invalidate(state, ids)?);
    state.command_catalog_read = None;
    effects.extend(command_controls::load_catalog(state, ids)?);
    Ok(effects)
}

/// Finishes a queue command, or the current prompt, init or compaction run.
/// A finish for any other command changes nothing.
fn finish_command(
    state: &mut UiState,
    command_id: String,
    command_type: String,
    ok: bool,
    error: Option<String>,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ProtocolDecodeError> {
    if let Some(mut effects) =
        handle_queue_command_finished(state, command_id.clone(), command_type.clone(), ok)
    {
        if command_type == "pop_queue" && !ok {
            state.queue.management.error =
                Some(error.unwrap_or_else(|| "Queue restoration failed.".into()));
            effects.push(queue_state_effect(state, ids)?);
            effects.push(UiEffect::RequestRender);
        }
        return Ok(effects);
    }
    let matches_current = state.current_command.as_ref().is_some_and(|current| {
        current.id == command_id && current.command_type.as_str() == command_type
    });
    if !matches_current {
        return Ok(Vec::new());
    }
    finish_current_command(state, &command_type, ok, error.as_deref(), ids)
}

fn finish_current_command(
    state: &mut UiState,
    command_type: &str,
    ok: bool,
    error: Option<&str>,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ProtocolDecodeError> {
    let was_cancelled =
        !ok && error.is_some_and(|message| message.starts_with(RPC_CANCELLED_PREFIX));
    state.context.compaction = None;
    if command_type == "compact" && (!ok || state.context.compaction_notice.is_none()) {
        state.context.compaction_notice = Some(bounded_session_text(
            error.unwrap_or("Compaction finished."),
            SESSION_NOTICE_MAX_BYTES,
        ));
        state.context.compaction_notice_is_warning = !ok;
    }
    state.current_command = None;
    state.pending_approval = None;
    state.pending_trust_request_id = None;
    state.pending_trust_project_path = None;
    state.cancel_requested = false;
    if let Some(run) = state.run_progress.as_mut() {
        run.completed_output_tokens = 0;
        run.streaming_bytes = 0;
    }
    state.transcript.finish_active_response();
    if command_type == "run_shell" {
        let mut effects = Vec::new();
        if let Some(active) = state.active_user_shell.take() {
            state.transcript.observe_user_shell_completed(
                active.entry_id,
                None,
                "",
                false,
                false,
                was_cancelled,
                0,
                error,
            );
            if !ok && !was_cancelled {
                effects.push(UiEffect::Notice(bounded_session_text(
                    error.unwrap_or("Shell command failed."),
                    SESSION_NOTICE_MAX_BYTES,
                )));
            }
        }
        state.interaction_status = InteractionStatus::Idle;
        state.view_status = ViewStatus::Idle;
        state.last_command_failed = false;
        state.git_diff.refresh_for_panel();
        state.project_files.refresh_for_panel();
        effects.push(UiEffect::RequestRender);
        return Ok(effects);
    }
    state.transcript.settle_unresolved_tools(if ok {
        "tool result missing"
    } else if was_cancelled {
        "prompt cancelled"
    } else {
        "command failed"
    });
    state.interaction_status = InteractionStatus::Idle;
    let history_sync_follows =
        !(command_type == "init" && !ok && history_session_id(state).is_none());
    state.post_prompt_session_sync_pending = history_sync_follows;
    let init_failure = (command_type == "init" && !ok && !was_cancelled).then(|| {
        bounded_session_text(
            &format!(
                "Project initialization failed: {}",
                error.unwrap_or("unknown backend error")
            ),
            SESSION_NOTICE_MAX_BYTES,
        )
    });
    // A failed prompt is recoverable: keep the composer usable and show why it
    // failed. Compaction and init report through their own notices.
    state.view_status = ViewStatus::Idle;
    state.last_command_failed = !ok && !was_cancelled;
    if !ok && !was_cancelled && !matches!(command_type, "compact" | "init") {
        state.last_command_error = Some(bounded_session_text(
            error.unwrap_or("The prompt failed."),
            SESSION_NOTICE_MAX_BYTES,
        ));
    }
    // The run may have changed files; the panel's list catches up once it ends.
    state.git_diff.refresh_for_panel();
    state.project_files.refresh_for_panel();
    let mut effects = context::start_refresh(state, history_sync_follows, ids)?;
    // A run can connect MCP servers, which changes whether the next one offers codemode.
    if discovery::codemode_followed(state) {
        effects.extend(discovery::codemode(state, None, ids)?);
    }
    if let Some(message) = init_failure {
        effects.push(UiEffect::Notice(message));
        effects.push(UiEffect::RequestRender);
    }
    Ok(effects)
}

/// Fill the mode, model and effort a backend did not report from what the UI shows,
/// so the summary line still names them.
fn with_session_settings(
    state: &UiState,
    mut totals: crate::transcript::RunTotals,
) -> crate::transcript::RunTotals {
    if totals.mode.is_none() && state.mode_confirmed {
        totals.mode = Some(state.mode.as_str().to_owned());
    }
    if totals.model.is_none() {
        totals.model = state
            .model_catalog
            .as_ref()
            .and_then(|catalog| catalog.selection.effective_model.clone())
            .or_else(|| state.model.clone());
    }
    if totals.effort.is_none() {
        totals.effort = state.effort.clone();
    }
    totals
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct DeterministicIds(BTreeMap<&'static str, usize>);

    impl CommandIdSource for DeterministicIds {
        fn next_id(&mut self, kind: CommandKind) -> String {
            let count = self.0.entry(kind.prefix()).or_default();
            *count += 1;
            format!("{}-{count}", kind.prefix())
        }
    }

    fn command_value(effect: &UiEffect) -> Option<Value> {
        match effect {
            UiEffect::SendCommand(command) => Some(command.to_value().unwrap()),
            UiEffect::SendCommittedHydration { command, .. } => Some(command.to_value().unwrap()),
            UiEffect::SendPostPromptSessionSync(command) => Some(command.to_value().unwrap()),
            UiEffect::RecordPromptHistory(_)
            | UiEffect::SendSecretCommand(_)
            | UiEffect::ShowConnectionPanel(_)
            | UiEffect::ConfirmPluginMcp { .. }
            | UiEffect::ConnectionCatalogUpdated(_)
            | UiEffect::ShowDeviceCode(_)
            | UiEffect::DeviceCodeProgress(_)
            | UiEffect::FinishDeviceCode
            | UiEffect::RestoreDraft { .. }
            | UiEffect::ShowSessionPicker { .. }
            | UiEffect::SessionCatalogStarted(_)
            | UiEffect::SessionCatalogFailed { .. }
            | UiEffect::ShowSessionTreePage { .. }
            | UiEffect::CloseSessionTree
            | UiEffect::RestoreSessionDraft(_)
            | UiEffect::DropStoredImages
            | UiEffect::ReplaceTranscript
            | UiEffect::ReanchorTranscript { .. }
            | UiEffect::HistoryWindowChanged { .. }
            | UiEffect::HistoryRequestFailed
            | UiEffect::OpenExactDetail(_)
            | UiEffect::ShowModelPicker
            | UiEffect::ModelCatalogUpdated(_)
            | UiEffect::InvalidateModelCatalog
            | UiEffect::ModelCatalogUnavailable
            | UiEffect::ModelConfigurationApplied
            | UiEffect::CommandCatalogChanged
            | UiEffect::SkillCatalogChanged
            | UiEffect::PluginsSnapshotChanged
            | UiEffect::ProjectFilesChanged
            | UiEffect::ModeConfigurationApplied
            | UiEffect::AutoCompactionConfigured
            | UiEffect::Diagnostic(_)
            | UiEffect::Notice(_)
            | UiEffect::RequestRender
            | UiEffect::Exit => None,
        }
    }

    #[test]
    fn submission_stream_and_completion_are_deterministic() {
        let mut state = UiState::new("fake".into(), None, None);
        state.transcript.complete_message(0, "stale answer".into());
        let mut ids = DeterministicIds::default();
        let effects = reduce(&mut state, UiAction::Submit("hello".into()), &mut ids).unwrap();
        assert_eq!(command_value(&effects[0]).unwrap()["id"], "prompt-1");
        assert_eq!(state.interaction_status, InteractionStatus::Running);
        assert_eq!(state.transcript.latest_user_text(), Some("hello"));
        assert_eq!(state.latest_assistant_text(), Some("stale answer"));

        for delta in ["hel", "lo"] {
            reduce(
                &mut state,
                UiAction::BackendEvent(BackendEvent::MessageDelta {
                    turn: 1,
                    delta: delta.into(),
                    content_kind: MessageContentKind::Text,
                }),
                &mut ids,
            )
            .unwrap();
        }
        assert_eq!(state.latest_assistant_text(), Some("hello"));

        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::MessageCompleted {
                turn: 1,
                content: "authoritative".into(),
                cost: None,
                output_tokens: None,
            }),
            &mut ids,
        )
        .unwrap();
        assert_eq!(state.latest_assistant_text(), Some("authoritative"));
    }

    #[test]
    fn project_initialization_uses_its_typed_lifecycle_without_prompt_history() {
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();
        let effects = reduce(&mut state, UiAction::Init, &mut ids).unwrap();

        assert_eq!(
            command_value(&effects[0]).unwrap(),
            serde_json::json!({"type": "init", "id": "init-1"})
        );
        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, UiEffect::RecordPromptHistory(_)))
        );
        assert_eq!(
            state.current_command,
            Some(ActiveCommand {
                id: "init-1".into(),
                command_type: ActiveCommandType::Init,
            })
        );
        assert_eq!(state.view_status, ViewStatus::Running);
        assert_eq!(state.interaction_status, InteractionStatus::Running);
        assert_eq!(state.transcript.latest_user_text(), Some("/init"));

        let completion_effects = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::CommandFinished {
                command_id: "init-1".into(),
                command_type: "init".into(),
                ok: false,
                error: Some("initialization failed".into()),
            }),
            &mut ids,
        )
        .unwrap();
        assert!(state.current_command.is_none());
        assert_eq!(state.view_status, ViewStatus::Idle);
        assert!(state.editor_editable());
        assert!(!state.post_prompt_session_sync_pending);
        assert_eq!(state.transcript.latest_user_text(), Some("/init"));
        assert!(completion_effects.iter().any(
            |effect| matches!(effect, UiEffect::Notice(message) if message == "Project initialization failed: initialization failed")
        ));
        let refresh_effects = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::CommandFinished {
                command_id: "get_session_stats-1".into(),
                command_type: "get_session_stats".into(),
                ok: false,
                error: Some("statistics unavailable".into()),
            }),
            &mut ids,
        )
        .unwrap();
        assert!(
            !refresh_effects
                .iter()
                .any(|effect| matches!(effect, UiEffect::SendPostPromptSessionSync(_)))
        );

        let mut success = UiState::new("fake".into(), None, None);
        reduce(&mut success, UiAction::Init, &mut ids).unwrap();
        reduce(
            &mut success,
            UiAction::BackendEvent(BackendEvent::CommandFinished {
                command_id: "init-2".into(),
                command_type: "init".into(),
                ok: true,
                error: None,
            }),
            &mut ids,
        )
        .unwrap();
        assert!(success.current_command.is_none());
        assert_eq!(success.view_status, ViewStatus::Idle);
        assert_eq!(success.transcript.latest_user_text(), Some("/init"));
    }

    #[test]
    fn thinking_is_retained_and_a_new_text_turn_appends_a_response() {
        let mut state = UiState::new("fake".into(), None, None);
        state.transcript.complete_message(1, "older answer".into());
        let mut ids = DeterministicIds::default();
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::MessageDelta {
                turn: 2,
                delta: "private thought".into(),
                content_kind: MessageContentKind::Thinking,
            }),
            &mut ids,
        )
        .unwrap();
        assert!(!effects.is_empty());
        assert_eq!(state.latest_assistant_text(), Some(""));
        assert_eq!(
            state
                .transcript
                .entries()
                .last()
                .map(|entry| entry.thinking()),
            Some("private thought")
        );

        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::MessageDelta {
                turn: 2,
                delta: "new answer".into(),
                content_kind: MessageContentKind::Text,
            }),
            &mut ids,
        )
        .unwrap();
        assert_eq!(state.latest_assistant_text(), Some("new answer"));
        assert_eq!(state.transcript.entries().len(), 2);
        assert_eq!(state.transcript.entries()[1].thinking(), "private thought");
    }

    fn sent(effects: &[UiEffect]) -> Vec<String> {
        effects
            .iter()
            .filter_map(command_value)
            .map(|command| command["type"].as_str().unwrap().to_owned())
            .collect()
    }

    fn sent_id(effects: &[UiEffect], kind: &str) -> String {
        effects
            .iter()
            .filter_map(command_value)
            .find(|command| command["type"] == kind)
            .map(|command| command["id"].as_str().unwrap().to_owned())
            .unwrap()
    }

    fn finish(
        state: &mut UiState,
        ids: &mut DeterministicIds,
        id: &str,
        kind: &str,
    ) -> Vec<UiEffect> {
        reduce(
            state,
            UiAction::BackendEvent(BackendEvent::CommandFinished {
                command_id: id.into(),
                command_type: kind.into(),
                ok: kind == "prompt",
                error: (kind != "prompt").then(|| "unavailable".into()),
            }),
            ids,
        )
        .unwrap()
    }

    fn codemode_state() -> wisp_protocol::events::CodemodeState {
        wisp_protocol::events::CodemodeState {
            setting: wisp_protocol::commands::CodemodeSetting::Automatic,
            presentation: Default::default(),
            effective_presentation: Default::default(),
            available: true,
            offered: false,
            env_setting: None,
            mcp_tools: 0,
            scriptable_mcp_tools: 0,
        }
    }

    /// End a prompt run and return what its end sends.
    fn end_run(state: &mut UiState, ids: &mut DeterministicIds) -> Vec<UiEffect> {
        state.view_status = ViewStatus::Running;
        state.interaction_status = InteractionStatus::Running;
        state.current_command = Some(ActiveCommand {
            id: "prompt-9".into(),
            command_type: ActiveCommandType::Prompt,
        });
        finish(state, ids, "prompt-9", "prompt")
    }

    #[test]
    fn side_panel_loads_its_data() {
        let mut state = UiState::new("fake".into(), None, None);
        state.input_ready = true;
        let mut ids = DeterministicIds::default();
        let shown = reduce(&mut state, UiAction::SetSidePanelVisible(true), &mut ids).unwrap();
        assert_eq!(
            sent(&shown),
            [
                "get_mcp_status",
                "get_plugins",
                "get_permissions",
                "get_codemode",
                "get_git_diff"
            ]
        );
        let again = reduce(&mut state, UiAction::SetSidePanelVisible(true), &mut ids).unwrap();
        assert!(again.is_empty());
        let hidden = reduce(&mut state, UiAction::SetSidePanelVisible(false), &mut ids).unwrap();
        assert!(sent(&hidden).is_empty());
    }

    #[test]
    fn run_end_refreshes_panel_files() {
        let mut state = UiState::new("fake".into(), None, None);
        state.input_ready = true;
        let mut ids = DeterministicIds::default();
        let shown = reduce(&mut state, UiAction::SetSidePanelVisible(true), &mut ids).unwrap();
        finish(
            &mut state,
            &mut ids,
            &sent_id(&shown, "get_git_diff"),
            "get_git_diff",
        );
        let ended = end_run(&mut state, &mut ids);
        finish(
            &mut state,
            &mut ids,
            &sent_id(&ended, "get_git_diff"),
            "get_git_diff",
        );

        // A snapshot under review in /diff is replaced only when /diff asks.
        let opened = reduce(&mut state, UiAction::SetGitDiffOpen(true), &mut ids).unwrap();
        finish(
            &mut state,
            &mut ids,
            &sent_id(&opened, "get_git_diff"),
            "get_git_diff",
        );
        assert!(!sent(&end_run(&mut state, &mut ids)).contains(&"get_git_diff".to_owned()));

        // Without the panel, a run's end reads nothing.
        reduce(&mut state, UiAction::SetGitDiffOpen(false), &mut ids).unwrap();
        reduce(&mut state, UiAction::SetSidePanelVisible(false), &mut ids).unwrap();
        assert!(!sent(&end_run(&mut state, &mut ids)).contains(&"get_git_diff".to_owned()));
    }

    #[test]
    fn run_result_marks_its_prompt() {
        let mut state = UiState::new("fake".into(), None, None);
        state.input_ready = true;
        let mut ids = DeterministicIds::default();
        reduce(&mut state, UiAction::Submit("fix it".into()), &mut ids).unwrap();
        // A steer the run took in joins it as another prompt.
        state.transcript.append_prompt("and the docs".into());
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::RunCompleted(crate::transcript::RunTotals {
                outcome: "cancelled".into(),
                duration_ms: Some(4_000),
                ..Default::default()
            })),
            &mut ids,
        )
        .unwrap();
        let result = |index: usize| state.transcript.entries()[index].run_result();
        let cancelled = crate::transcript::RunOutcome::Cancelled;
        assert_eq!(
            result(0),
            Some(crate::transcript::RunResult {
                duration_ms: Some(4_000),
                outcome: cancelled,
            })
        );
        // The steer shares the outcome; the run's time stays with the prompt.
        assert_eq!(
            result(1),
            Some(crate::transcript::RunResult {
                duration_ms: None,
                outcome: cancelled,
            })
        );
    }

    #[test]
    fn failed_prompt_returns_to_an_editable_idle_view_and_keeps_its_error() {
        let mut state = UiState::new("fake".into(), None, None);
        state.input_ready = true;
        state.view_status = ViewStatus::Running;
        state.interaction_status = InteractionStatus::Running;
        state.current_command = Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        });
        let mut ids = DeterministicIds::default();
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::CommandFinished {
                command_id: "prompt-1".into(),
                command_type: "prompt".into(),
                ok: false,
                error: Some("anthropic credentials are required; run `/connect`".into()),
            }),
            &mut ids,
        )
        .unwrap();
        // Recoverable: the composer works again so the user can `/connect` and retry.
        assert_eq!(state.view_status, ViewStatus::Idle);
        assert_eq!(state.interaction_status, InteractionStatus::Idle);
        assert!(state.current_command.is_none());
        assert!(state.editor_editable());
        assert_eq!(
            state.last_command_error.as_deref(),
            Some("anthropic credentials are required; run `/connect`")
        );

        // The next prompt clears it.
        let mut retry = UiState::new("fake".into(), None, None);
        retry.input_ready = true;
        retry.last_command_error = Some("earlier failure".into());
        reduce(&mut retry, UiAction::Submit("retry".into()), &mut ids).unwrap();
        assert_eq!(retry.view_status, ViewStatus::Running);
        assert_eq!(retry.last_command_error, None);
        assert_eq!(
            command_value(&effects[0]).unwrap()["type"],
            "get_session_stats"
        );
    }

    #[test]
    fn cancelled_matching_completion_returns_to_idle() {
        let mut state = UiState::new("fake".into(), None, None);
        state.view_status = ViewStatus::Running;
        state.interaction_status = InteractionStatus::Running;
        state.current_command = Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        });
        state.cancel_requested = true;
        let mut ids = DeterministicIds::default();

        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::CommandFinished {
                command_id: "prompt-1".into(),
                command_type: "prompt".into(),
                ok: false,
                error: Some("RPC command cancelled: requested by user".into()),
            }),
            &mut ids,
        )
        .unwrap();

        assert_eq!(state.view_status, ViewStatus::Idle);
        assert_eq!(state.interaction_status, InteractionStatus::Idle);
        assert!(!state.cancel_requested);
        assert!(state.current_command.is_none());
        assert_eq!(
            command_value(&effects[0]).unwrap()["type"],
            "get_session_stats"
        );
    }

    #[test]
    fn prompt_completion_syncs_the_selected_session_and_active_leaf_in_either_order() {
        for result_first in [true, false] {
            let selected = session("active");
            let mut state = UiState::new("fake".into(), None, None);
            state.selected_session = Some(selected.clone());
            state.history.session = Some(selected.clone());
            state.history.active_leaf_id = Some("old-leaf".into());
            state.current_command = Some(ActiveCommand {
                id: "prompt-1".into(),
                command_type: ActiveCommandType::Prompt,
            });
            let mut ids = DeterministicIds::default();

            let effects = reduce(
                &mut state,
                UiAction::BackendEvent(finished("prompt-1", "prompt", true)),
                &mut ids,
            )
            .unwrap();
            assert_eq!(
                command_value(&effects[0]).unwrap()["type"],
                "get_session_stats"
            );
            assert!(state.post_prompt_session_sync_pending);

            let blocked = reduce(&mut state, UiAction::CloneSession, &mut ids).unwrap();
            assert!(matches!(
                blocked.as_slice(),
                [UiEffect::Notice(message), UiEffect::RequestRender]
                    if message.contains("metadata refresh")
            ));

            let effects = reduce(
                &mut state,
                UiAction::BackendEvent(finished("get_session_stats-1", "get_session_stats", true)),
                &mut ids,
            )
            .unwrap();
            assert_eq!(command_value(&effects[0]).unwrap()["type"], "get_messages");

            let report = BackendEvent::MessagesReported {
                command_id: "get_messages-1".into(),
                messages: SessionMessages {
                    source_messages: Default::default(),
                    session: Some(SessionIdentity {
                        session_name: None,
                        ..selected.clone()
                    }),
                    active_leaf_id: Some("new-leaf".into()),
                    truncated: false,
                    stream_before_entry_id: None,
                    next_before_entry_id: None,
                    next_after_entry_id: None,
                    durable_entry_ids: Vec::new(),
                    exact_tool_result: None,
                    transcript: SharedTranscript::default(),
                },
            };
            let completion = finished("get_messages-1", "get_messages", true);
            let ordered = if result_first {
                [report, completion]
            } else {
                [completion, report]
            };
            for event in ordered {
                reduce(&mut state, UiAction::BackendEvent(event), &mut ids).unwrap();
            }

            assert!(!state.post_prompt_session_sync_pending);
            assert_eq!(state.selected_session, Some(selected.clone()));
            assert_eq!(state.history.session, Some(selected));
            assert_eq!(state.history.active_leaf_id.as_deref(), Some("new-leaf"));
            let effects = reduce(&mut state, UiAction::CloneSession, &mut ids).unwrap();
            assert_eq!(command_value(&effects[0]).unwrap()["type"], "clone_session");
        }
    }

    #[test]
    fn generated_title_survives_first_sync() {
        for early in [true, false] {
            let mut state = UiState::new("fake".into(), None, None);
            let mut ids = DeterministicIds::default();
            state.post_prompt_session_sync_pending = true;
            let created = SessionIdentity {
                session_name: early.then(|| "Fix retry timeouts".into()),
                ..session("created")
            };
            let title = BackendEvent::from_projection_value(&serde_json::json!({
                "type": "rpc.session.title_generated",
                "session_id": created.session_id,
                "session_path": created.session_path,
                "name": "Fix retry timeouts"
            }))
            .unwrap();
            if early {
                reduce(&mut state, UiAction::BackendEvent(title.clone()), &mut ids).unwrap();
                let stale = BackendEvent::SessionTitleGenerated(session("previous"));
                reduce(&mut state, UiAction::BackendEvent(stale), &mut ids).unwrap();
                assert!(state.selected_session.is_none());
            }
            let BackendEvent::MessagesReported { messages, .. } =
                history("sync", Some(created), "")
            else {
                unreachable!()
            };
            apply_post_prompt_sync(&mut state, messages);
            if !early {
                reduce(&mut state, UiAction::BackendEvent(title), &mut ids).unwrap();
            }
            assert_eq!(
                state
                    .selected_session
                    .as_ref()
                    .unwrap()
                    .session_name
                    .as_deref(),
                Some("Fix retry timeouts")
            );
            assert_eq!(state.history.session, state.selected_session);
        }
    }

    #[test]
    fn late_titles_respect_selection_and_names() {
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();
        for current in [
            session("created"),
            SessionIdentity {
                session_name: None,
                ..session("other")
            },
        ] {
            state.selected_session = Some(current.clone());
            let late = SessionIdentity {
                session_name: Some("Stale".into()),
                ..session("created")
            };
            reduce(
                &mut state,
                UiAction::BackendEvent(BackendEvent::SessionTitleGenerated(late)),
                &mut ids,
            )
            .unwrap();
            assert_eq!(state.selected_session, Some(current));
        }
    }

    #[test]
    fn first_prompt_adopts_the_backend_created_session() {
        let mut state = UiState::new("fake".into(), None, None);
        state.current_command = Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        });
        let mut ids = DeterministicIds::default();

        reduce(
            &mut state,
            UiAction::BackendEvent(finished("prompt-1", "prompt", true)),
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(finished("get_session_stats-1", "get_session_stats", true)),
            &mut ids,
        )
        .unwrap();
        let created = SessionIdentity {
            session_id: "created".into(),
            session_path: "/sessions/created.jsonl".into(),
            session_name: None,
        };
        reduce(
            &mut state,
            UiAction::BackendEvent(finished("get_messages-1", "get_messages", true)),
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::MessagesReported {
                command_id: "get_messages-1".into(),
                messages: SessionMessages {
                    source_messages: Default::default(),
                    session: Some(created.clone()),
                    active_leaf_id: Some("created-leaf".into()),
                    truncated: false,
                    stream_before_entry_id: None,
                    next_before_entry_id: None,
                    next_after_entry_id: None,
                    durable_entry_ids: Vec::new(),
                    exact_tool_result: None,
                    transcript: SharedTranscript::default(),
                },
            }),
            &mut ids,
        )
        .unwrap();

        assert_eq!(state.selected_session, Some(created.clone()));
        assert_eq!(state.history.session, Some(created));
        assert_eq!(
            state.history.active_leaf_id.as_deref(),
            Some("created-leaf")
        );
        assert_eq!(state.last_session.as_deref(), Some("created"));
    }

    #[test]
    fn approval_once_is_omitted_and_denial_has_the_tui_reason() {
        for approved in [true, false] {
            let mut state = UiState::new("fake".into(), None, None);
            state.current_command = Some(ActiveCommand {
                id: "prompt-1".into(),
                command_type: ActiveCommandType::Prompt,
            });
            state.pending_approval = Some(PendingApproval {
                call_id: "call-1".into(),
                name: "read".into(),
                arguments: serde_json::json!({}),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                safety: "read".into(),
                grants_allowed: true,
                session_only_yolo: false,
                command_prefix: None,
                prompt_reason: None,
                outside_sandbox: false,
                inspection: None,
            });
            let mut ids = DeterministicIds::default();
            let effects = reduce(
                &mut state,
                UiAction::ApprovalDecision {
                    call_id: "call-1".into(),
                    approved,
                    reason: None,
                    scope: Some(ApprovalScope::Once),
                },
                &mut ids,
            )
            .unwrap();
            let command = command_value(&effects[0]).unwrap();
            assert!(command.get("scope").is_none());
            if approved {
                assert!(command.get("reason").is_none());
            } else {
                assert_eq!(command["reason"], state.default_denial_reason());
            }
        }
    }

    #[test]
    fn yolo_grants_refresh_permissions() {
        for (approved, scope, refreshes) in [
            (true, ApprovalScope::AllSession, true),
            (true, ApprovalScope::AllProject, true),
            (true, ApprovalScope::ToolSession, false),
            (true, ApprovalScope::Once, false),
            (false, ApprovalScope::AllProject, false),
        ] {
            let mut state = UiState::new("fake".into(), None, None);
            state.pending_approval = Some(PendingApproval {
                call_id: "call-1".into(),
                name: "bash".into(),
                arguments: serde_json::json!({}),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                safety: "command".into(),
                grants_allowed: true,
                session_only_yolo: false,
                command_prefix: None,
                prompt_reason: None,
                outside_sandbox: false,
                inspection: None,
            });
            let effects = reduce(
                &mut state,
                UiAction::ApprovalDecision {
                    call_id: "call-1".into(),
                    approved,
                    reason: None,
                    scope: Some(scope),
                },
                &mut DeterministicIds::default(),
            )
            .unwrap();
            let expected: &[&str] = if refreshes {
                &["approval", "get_permissions"]
            } else {
                &["approval"]
            };
            assert_eq!(sent(&effects), expected, "{approved} {scope:?}");
        }
    }

    #[test]
    fn new_session_refreshes_permissions() {
        let mut state = UiState::new("fake".into(), None, None);
        state.input_ready = true;
        let mut ids = DeterministicIds::default();
        reduce(&mut state, UiAction::NewSession, &mut ids).unwrap();
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(finished("new_session-1", "new_session", true)),
            &mut ids,
        )
        .unwrap();
        assert!(sent(&effects).contains(&"get_permissions".to_owned()));
        // The background-process list is read again too.
        assert!(sent(&effects).contains(&"get_state".to_owned()));
    }

    #[test]
    fn subagents_change_round_trip() {
        let mut state = UiState::new("fake".into(), None, None);
        state.input_ready = true;
        let mut ids = DeterministicIds::default();
        let change = reduce(&mut state, UiAction::Subagents(Some(true)), &mut ids).unwrap();
        assert_eq!(sent(&change), ["set_subagents"]);
        let id = sent_id(&change, "set_subagents");
        let snapshot = wisp_protocol::events::SubagentsState {
            enabled: true,
            offered: true,
            env_enabled: None,
            model: None,
            model_in_use: Some("fake".into()),
            ..Default::default()
        };
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::SubagentsReported {
                command_id: id.clone(),
                subagents: Ok(std::sync::Arc::new(snapshot.clone())),
            }),
            &mut ids,
        )
        .unwrap();
        assert!(state.subagents.loading());
        reduce(
            &mut state,
            UiAction::BackendEvent(finished(&id, "set_subagents", true)),
            &mut ids,
        )
        .unwrap();
        assert!(!state.subagents.loading());
        assert_eq!(state.subagents.snapshot.as_deref(), Some(&snapshot));
    }

    #[test]
    fn subagents_change_waits_for_run() {
        let mut state = UiState::new("fake".into(), None, None);
        state.input_ready = true;
        state.view_status = ViewStatus::Running;
        state.interaction_status = InteractionStatus::Running;
        let mut ids = DeterministicIds::default();
        let change = reduce(&mut state, UiAction::Subagents(Some(false)), &mut ids).unwrap();
        assert!(sent(&change).is_empty());
        assert!(change.iter().any(
            |effect| matches!(effect, UiEffect::Notice(text) if text.contains("Finish the current"))
        ));
        // Reading the setting is still allowed while a run is active.
        let read = reduce(&mut state, UiAction::Subagents(None), &mut ids).unwrap();
        assert_eq!(sent(&read), ["get_subagents"]);
    }

    #[test]
    fn subagent_model_change() {
        let mut state = UiState::new("fake".into(), None, None);
        state.input_ready = true;
        let mut ids = DeterministicIds::default();
        let change = reduce(
            &mut state,
            UiAction::SubagentModel(Some("small".into())),
            &mut ids,
        )
        .unwrap();
        assert_eq!(sent(&change), ["set_subagent_model"]);
        assert!(state.subagents.loading());
        // A refused model ends the change and leaves its reason to show.
        let id = sent_id(&change, "set_subagent_model");
        reduce(
            &mut state,
            UiAction::BackendEvent(finished(&id, "set_subagent_model", false)),
            &mut ids,
        )
        .unwrap();
        assert!(!state.subagents.loading());
        assert!(state.subagents.error.is_some());

        // A name the command cannot carry is declined, not an error that ends the UI.
        let long = reduce(
            &mut state,
            UiAction::SubagentModel(Some("m".repeat(300))),
            &mut ids,
        )
        .unwrap();
        assert!(sent(&long).is_empty());
        assert!(long.iter().any(
            |effect| matches!(effect, UiEffect::Notice(text) if text.contains("not a valid model"))
        ));

        // Like turning subagents on or off, the model waits for a run to finish.
        state.view_status = ViewStatus::Running;
        state.interaction_status = InteractionStatus::Running;
        let held = reduce(&mut state, UiAction::SubagentModel(None), &mut ids).unwrap();
        assert!(sent(&held).is_empty());
    }

    #[test]
    fn codemode_change_round_trip() {
        use wisp_protocol::commands::CodemodeSetting;
        let mut state = UiState::new("fake".into(), None, None);
        state.input_ready = true;
        let mut ids = DeterministicIds::default();
        let change = reduce(
            &mut state,
            UiAction::Codemode(Some(CodemodeSetting::Always)),
            &mut ids,
        )
        .unwrap();
        assert_eq!(sent(&change), ["set_codemode"]);
        assert!(
            change
                .iter()
                .find_map(command_value)
                .unwrap()
                .get("presentation")
                .is_none()
        );
        let id = sent_id(&change, "set_codemode");
        let snapshot = wisp_protocol::events::CodemodeState {
            setting: CodemodeSetting::Always,
            presentation: Default::default(),
            effective_presentation: Default::default(),
            available: true,
            offered: true,
            env_setting: None,
            mcp_tools: 0,
            scriptable_mcp_tools: 0,
        };
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::CodemodeReported {
                command_id: id.clone(),
                codemode: Ok(std::sync::Arc::new(snapshot.clone())),
            }),
            &mut ids,
        )
        .unwrap();
        assert!(state.codemode.loading());
        reduce(
            &mut state,
            UiAction::BackendEvent(finished(&id, "set_codemode", true)),
            &mut ids,
        )
        .unwrap();
        assert!(!state.codemode.loading());
        assert_eq!(state.codemode.snapshot.as_deref(), Some(&snapshot));
    }

    #[test]
    fn presentation_preserves_availability() {
        use wisp_protocol::commands::{CodemodePresentation, CodemodeSetting};
        for setting in [
            CodemodeSetting::Automatic,
            CodemodeSetting::Always,
            CodemodeSetting::Never,
        ] {
            let mut state = UiState::new("fake".into(), None, None);
            state.input_ready = true;
            let mut snapshot = codemode_state();
            snapshot.setting = setting;
            state.codemode.snapshot = Some(std::sync::Arc::new(snapshot));
            let effects = reduce(
                &mut state,
                UiAction::CodemodePresentation(CodemodePresentation::CodemodeOnly),
                &mut DeterministicIds::default(),
            )
            .unwrap();
            let command = effects.iter().find_map(command_value).unwrap();
            assert_eq!(command["setting"], serde_json::to_value(setting).unwrap());
            assert_eq!(command["presentation"], "codemode_only");
        }
    }

    #[test]
    fn presentation_reads_availability_first() {
        use wisp_protocol::commands::{CodemodePresentation, CodemodeSetting};
        let mut state = UiState::new("fake".into(), None, None);
        state.input_ready = true;
        let mut ids = DeterministicIds::default();
        let effects = reduce(
            &mut state,
            UiAction::CodemodePresentation(CodemodePresentation::CodemodeOnly),
            &mut ids,
        )
        .unwrap();
        assert_eq!(sent(&effects), ["get_codemode"]);
        let id = sent_id(&effects, "get_codemode");
        let mut snapshot = codemode_state();
        snapshot.setting = CodemodeSetting::Never;
        let reported = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::CodemodeReported {
                command_id: id.clone(),
                codemode: Ok(std::sync::Arc::new(snapshot)),
            }),
            &mut ids,
        )
        .unwrap();
        assert!(sent(&reported).is_empty());
        let finished = reduce(
            &mut state,
            UiAction::BackendEvent(finished(&id, "get_codemode", true)),
            &mut ids,
        )
        .unwrap();
        assert_eq!(sent(&finished), ["set_codemode"]);
        let command = finished.iter().find_map(command_value).unwrap();
        assert_eq!(command["setting"], "never");
        assert_eq!(command["presentation"], "codemode_only");
    }

    #[test]
    fn presentation_read_failure_stops_change() {
        use wisp_protocol::commands::CodemodePresentation;
        let mut state = UiState::new("fake".into(), None, None);
        state.input_ready = true;
        let mut ids = DeterministicIds::default();
        let effects = reduce(
            &mut state,
            UiAction::CodemodePresentation(CodemodePresentation::CodemodeOnly),
            &mut ids,
        )
        .unwrap();
        let id = sent_id(&effects, "get_codemode");
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(finished(&id, "get_codemode", false)),
            &mut ids,
        )
        .unwrap();
        assert!(sent(&effects).is_empty());
        assert!(state.pending_codemode_presentation.is_none());
        assert!(state.codemode.error.is_some());
    }

    #[test]
    fn codemode_change_waits_for_run() {
        let mut state = UiState::new("fake".into(), None, None);
        state.input_ready = true;
        state.view_status = ViewStatus::Running;
        state.interaction_status = InteractionStatus::Running;
        let mut ids = DeterministicIds::default();
        let change = reduce(
            &mut state,
            UiAction::Codemode(Some(wisp_protocol::commands::CodemodeSetting::Never)),
            &mut ids,
        )
        .unwrap();
        assert!(sent(&change).is_empty());
        assert!(change.iter().any(
            |effect| matches!(effect, UiEffect::Notice(text) if text.contains("Finish the current"))
        ));
    }

    #[test]
    fn codemode_read_during_read_waits() {
        let mut state = UiState::new("fake".into(), None, None);
        state.input_ready = true;
        let mut ids = DeterministicIds::default();
        let shown = reduce(&mut state, UiAction::SetSidePanelVisible(true), &mut ids).unwrap();
        let first = sent_id(&shown, "get_codemode");
        // The run ends while the panel's first read is in flight: no second read yet.
        assert!(!sent(&end_run(&mut state, &mut ids)).contains(&"get_codemode".to_owned()));
        let finished = reduce(
            &mut state,
            UiAction::BackendEvent(finished(&first, "get_codemode", false)),
            &mut ids,
        )
        .unwrap();
        assert_eq!(sent(&finished), ["get_codemode"]);
        assert_ne!(sent_id(&finished, "get_codemode"), first);
    }

    #[test]
    fn mcp_report_rereads_codemode() {
        let mut state = UiState::new("fake".into(), None, None);
        state.input_ready = true;
        let mut ids = DeterministicIds::default();
        let shown = reduce(&mut state, UiAction::SetSidePanelVisible(true), &mut ids).unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(finished(
                &sent_id(&shown, "get_codemode"),
                "get_codemode",
                false,
            )),
            &mut ids,
        )
        .unwrap();
        let reported = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::McpStatusReported {
                command_id: sent_id(&shown, "get_mcp_status"),
                status: Err("unavailable".into()),
            }),
            &mut ids,
        )
        .unwrap();
        assert_eq!(sent(&reported), ["get_codemode"]);
    }

    #[test]
    fn mcp_update_replaces_status() {
        let server = |status| wisp_protocol::events::McpServerSnapshot {
            name: "docs".into(),
            status,
            tool_names: Vec::new(),
            read_only_tool_names: Vec::new(),
            read_only_hint_tool_names: Vec::new(),
            error: None,
            launch: None,
            sign_in: None,
        };
        let snapshot = |status| {
            std::sync::Arc::new(wisp_protocol::events::McpStatusSnapshot {
                servers: vec![server(status)],
            })
        };
        use wisp_protocol::events::McpServerStatus::{Connected, Connecting};
        let mut state = UiState::new("fake".into(), None, None);
        state.input_ready = true;
        state.side_panel_visible = true;
        state.mcp.snapshot = Some(snapshot(Connecting));
        let mut ids = DeterministicIds::default();

        let updated = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::McpStatusUpdated(Ok(snapshot(Connected)))),
            &mut ids,
        )
        .unwrap();

        assert_eq!(state.mcp.snapshot, Some(snapshot(Connected)));
        // Connected servers change whether automatic codemode is on.
        assert_eq!(sent(&updated), ["get_codemode"]);

        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::McpStatusUpdated(Err("too large".into()))),
            &mut ids,
        )
        .unwrap();
        assert_eq!(state.mcp.snapshot, None);
        assert_eq!(state.mcp.error.as_deref(), Some("too large"));
    }

    #[test]
    fn run_end_rereads_codemode_for_panel() {
        let mut state = UiState::new("fake".into(), None, None);
        state.input_ready = true;
        let mut ids = DeterministicIds::default();
        assert!(!sent(&end_run(&mut state, &mut ids)).contains(&"get_codemode".to_owned()));
        state.side_panel_visible = true;
        assert!(sent(&end_run(&mut state, &mut ids)).contains(&"get_codemode".to_owned()));
    }

    #[test]
    fn picker_rereads_without_the_panel() {
        // `/codemode` opened before the startup MCP connect finished, panel hidden.
        let mut state = UiState::new("fake".into(), None, None);
        state.input_ready = true;
        state.codemode_picker_open = true;
        let mut ids = DeterministicIds::default();
        let opened = reduce(&mut state, UiAction::Codemode(None), &mut ids).unwrap();
        let first = sent_id(&opened, "get_codemode");

        let connected = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::McpStatusUpdated(Ok(std::sync::Arc::new(
                wisp_protocol::events::McpStatusSnapshot {
                    servers: Vec::new(),
                },
            )))),
            &mut ids,
        )
        .unwrap();
        // The read in flight may predate the connect, so another follows it.
        assert!(sent(&connected).is_empty());
        let answered = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::CodemodeReported {
                command_id: first.clone(),
                codemode: Ok(std::sync::Arc::new(codemode_state())),
            }),
            &mut ids,
        )
        .unwrap();
        let again = reduce(
            &mut state,
            UiAction::BackendEvent(finished(&first, "get_codemode", true)),
            &mut ids,
        )
        .unwrap();
        assert_eq!(
            [sent(&answered), sent(&again)].concat(),
            ["get_codemode"],
            "one more read after the first answer"
        );

        // A finished run reads it again while the picker is open, and not after.
        state.codemode = Default::default();
        assert!(sent(&end_run(&mut state, &mut ids)).contains(&"get_codemode".to_owned()));
        state.codemode = Default::default();
        state.codemode_picker_open = false;
        assert!(!sent(&end_run(&mut state, &mut ids)).contains(&"get_codemode".to_owned()));
    }

    #[test]
    fn grant_during_read_reads_again() {
        let mut state = UiState::new("fake".into(), None, None);
        state.pending_approval = Some(PendingApproval {
            call_id: "call-1".into(),
            name: "bash".into(),
            arguments: serde_json::json!({}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            safety: "command".into(),
            grants_allowed: true,
            session_only_yolo: false,
            command_prefix: None,
            prompt_reason: None,
            outside_sandbox: false,
            inspection: None,
        });
        let mut ids = DeterministicIds::default();
        reduce(&mut state, UiAction::Permissions(None), &mut ids).unwrap();
        let approval = reduce(
            &mut state,
            UiAction::ApprovalDecision {
                call_id: "call-1".into(),
                approved: true,
                reason: None,
                scope: Some(ApprovalScope::AllSession),
            },
            &mut ids,
        )
        .unwrap();
        assert_eq!(sent(&approval), ["approval"]);
        // The read in flight was answered before the grant, so another follows it.
        let finished = reduce(
            &mut state,
            UiAction::BackendEvent(finished("permissions-1", "get_permissions", true)),
            &mut ids,
        )
        .unwrap();
        assert_eq!(sent(&finished), ["get_permissions"]);
        assert_eq!(sent_id(&finished, "get_permissions"), "permissions-2");
    }

    #[test]
    fn change_during_read_explains_itself() {
        let mut state = UiState::new("fake".into(), None, None);
        state.input_ready = true;
        let mut ids = DeterministicIds::default();
        reduce(&mut state, UiAction::Permissions(None), &mut ids).unwrap();
        let change = reduce(
            &mut state,
            UiAction::Permissions(Some(wisp_protocol::commands::PermissionMode::Yolo)),
            &mut ids,
        )
        .unwrap();
        assert!(sent(&change).is_empty());
        assert!(change.iter().any(
            |effect| matches!(effect, UiEffect::Notice(text) if text.contains("still loading"))
        ));
    }

    #[test]
    fn session_switch_refreshes_permissions() {
        let mut state = UiState::unconfigured();
        state.selected_session = Some(session("source"));
        state.history.session = Some(session("source"));
        state.history.active_leaf_id = Some("source-leaf".into());
        let mut ids = DeterministicIds::default();
        reduce(
            &mut state,
            UiAction::ForkSession {
                expected_active_leaf_id: None,
                entry_id: "user-2".into(),
            },
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(finished("fork_session-1", "fork_session", true)),
            &mut ids,
        )
        .unwrap();
        let mut forked = derivation("source", "fork");
        forked.selected_entry_id = Some("user-2".into());
        let committed = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::SessionForked {
                command_id: "fork_session-1".into(),
                derived: forked,
            }),
            &mut ids,
        )
        .unwrap();
        assert!(sent(&committed).contains(&"get_permissions".to_owned()));
        assert!(sent(&committed).contains(&"get_state".to_owned()));
    }

    #[test]
    fn permission_read_leaves_editor_usable() {
        let mut state = UiState::new("fake".into(), None, None);
        state.input_ready = true;
        let mut ids = DeterministicIds::default();
        reduce(&mut state, UiAction::Permissions(None), &mut ids).unwrap();
        assert!(state.permissions.loading());
        assert!(state.editor_editable());
        reduce(
            &mut state,
            UiAction::BackendEvent(finished("permissions-1", "get_permissions", true)),
            &mut ids,
        )
        .unwrap();
        let change = reduce(
            &mut state,
            UiAction::Permissions(Some(wisp_protocol::commands::PermissionMode::Yolo)),
            &mut ids,
        )
        .unwrap();
        assert_eq!(sent(&change), ["set_permissions"]);
        assert!(!state.editor_editable());
    }

    #[test]
    fn stale_approval_and_late_completion_do_not_mutate_state() {
        let mut state = UiState::new("fake".into(), None, None);
        state.pending_approval = Some(PendingApproval {
            call_id: "call-1".into(),
            name: "read".into(),
            arguments: serde_json::json!({}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            safety: "read".into(),
            grants_allowed: true,
            session_only_yolo: false,
            command_prefix: None,
            prompt_reason: None,
            outside_sandbox: false,
            inspection: None,
        });
        state.current_command = Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        });
        let before = state.clone();
        let mut ids = DeterministicIds::default();
        assert!(
            reduce(
                &mut state,
                UiAction::ApprovalDecision {
                    call_id: "wrong".into(),
                    approved: true,
                    reason: None,
                    scope: None,
                },
                &mut ids,
            )
            .is_err()
        );
        assert_eq!(state, before);

        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::CommandFinished {
                command_id: "late".into(),
                command_type: "prompt".into(),
                ok: true,
                error: None,
            }),
            &mut ids,
        )
        .unwrap();
        assert!(effects.is_empty());
        assert_eq!(state, before);
    }

    #[test]
    fn submission_during_an_active_command_is_rejected_without_mutation() {
        let mut state = UiState::new("fake".into(), None, None);
        state.view_status = ViewStatus::WaitingForApproval;
        state.interaction_status = InteractionStatus::WaitingForApproval;
        state.current_command = Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        });
        state.pending_approval = Some(PendingApproval {
            call_id: "call-1".into(),
            name: "read".into(),
            arguments: serde_json::json!({}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            safety: "read".into(),
            grants_allowed: true,
            session_only_yolo: false,
            command_prefix: None,
            prompt_reason: None,
            outside_sandbox: false,
            inspection: None,
        });
        let before = state.clone();
        let mut ids = DeterministicIds::default();

        assert!(matches!(
            reduce(
                &mut state,
                UiAction::Submit("second prompt".into()),
                &mut ids,
            ),
            Err(ReduceError::PromptAlreadyActive(id)) if id == "prompt-1"
        ));
        assert_eq!(state, before);
        assert!(
            ids.0.is_empty(),
            "a rejected submission must not consume an ID"
        );
    }

    #[test]
    fn transport_close_retains_partial_and_active_interaction() {
        let mut state = UiState::new("fake".into(), None, None);
        state.interaction_status = InteractionStatus::Running;
        state.current_command = Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        });
        state.transcript.append_message_delta(1, "partial");
        let mut ids = DeterministicIds::default();
        let effects = reduce(
            &mut state,
            UiAction::TransportClosed { error: None },
            &mut ids,
        )
        .unwrap();
        assert_eq!(state.view_status, ViewStatus::Error);
        assert_eq!(state.interaction_status, InteractionStatus::Running);
        assert_eq!(state.latest_assistant_text(), Some("partial"));
        assert!(!state.is_streaming_text());
        assert!(matches!(
            effects.as_slice(),
            [UiEffect::RequestRender, UiEffect::Exit]
        ));
    }

    #[test]
    fn live_event_projection_uses_validated_wire_fields() {
        let value = serde_json::json!({
            "type": "message.delta",
            "timestamp": "2026-01-02T03:04:05Z",
            "turn": 1,
            "role": "assistant",
            "content_index": 0,
            "content_kind": "text",
            "delta": "hello"
        });
        let live = wisp_protocol::events::deserialize(value).unwrap();
        assert_eq!(
            BackendEvent::from_live(&live).unwrap(),
            BackendEvent::MessageDelta {
                turn: 1,
                delta: "hello".into(),
                content_kind: MessageContentKind::Text,
            }
        );
    }

    #[test]
    fn live_diagnostics_and_invalidation_project_from_typed_payload() {
        for (event_type, message) in [("error", "something broke"), ("warning", "careful now")] {
            let live = wisp_protocol::events::deserialize(serde_json::json!({
                "type": event_type,
                "timestamp": "2026-01-02T03:04:05Z",
                "message": message,
            }))
            .unwrap();
            assert_eq!(
                BackendEvent::from_live(&live).unwrap(),
                BackendEvent::Diagnostic(message.into())
            );
        }

        let invalidated = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "project_files.invalidated",
            "timestamp": "2026-01-02T03:04:05Z",
            "generation": 7,
        }))
        .unwrap();
        assert_eq!(
            BackendEvent::from_live(&invalidated).unwrap(),
            BackendEvent::ProjectFilesInvalidated(7)
        );
    }

    #[test]
    fn live_catalog_and_login_arms_preserve_bounds_and_sorting_from_typed_payload() {
        let oversized_login = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.mcp.login",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "x".repeat(257),
            "name": "srv",
            "authorization_url": "https://example.test/auth",
        }))
        .unwrap();
        assert!(matches!(
            BackendEvent::from_live(&oversized_login),
            Err(EventProjectionError::OversizedField {
                ref event_type,
                field: "command_id",
                limit: 256,
            }) if event_type == "rpc.mcp.login"
        ));

        let commands_event = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.commands",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "cmds-1",
            "commands": [
                {
                    "name": "zeta",
                    "title": "Zeta",
                    "description": "z".repeat(2_000),
                    "category": "general",
                    "aliases": [],
                    "slash_command": "/zeta",
                    "slash_aliases": [],
                    "arguments": [],
                    "accepts_arguments": false,
                    "prefill_on_partial_enter": false,
                    "order": 2
                },
                {
                    "name": "alpha",
                    "title": "Alpha",
                    "description": "short description",
                    "category": "general",
                    "aliases": [],
                    "slash_command": "/alpha",
                    "slash_aliases": [],
                    "arguments": [],
                    "accepts_arguments": false,
                    "prefill_on_partial_enter": false,
                    "order": 1
                }
            ]
        }))
        .unwrap();
        match BackendEvent::from_live(&commands_event).unwrap() {
            BackendEvent::CommandCatalogReported {
                command_id,
                catalog,
            } => {
                assert_eq!(command_id, "cmds-1");
                assert_eq!(catalog.len(), 2);
                assert_eq!(catalog[0].name, "alpha");
                assert_eq!(catalog[1].name, "zeta");
                assert!(catalog[1].description.len() <= 1024);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let files_event = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.project_files",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "files-1",
            "generation": 3,
            "entries": [{"path": "src/main.rs", "kind": "file"}],
            "truncated": false,
            "directory": "src",
            "in_progress": false
        }))
        .unwrap();
        match BackendEvent::from_live(&files_event).unwrap() {
            BackendEvent::ProjectFilesReported {
                command_id,
                directory,
                in_progress,
                snapshot,
            } => {
                assert_eq!(command_id, "files-1");
                assert_eq!(directory.as_deref(), Some("src"));
                assert!(!in_progress);
                assert_eq!(snapshot.unwrap().entries[0].path, "src/main.rs");
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn live_runtime_events_project_from_typed_payload() {
        let message_completed = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "message.completed",
            "timestamp": "2026-01-02T03:04:05Z",
            "message_entry_id": "msg-entry-1",
            "turn": 2,
            "role": "assistant",
            "content": "all done",
            "finish_reason": "tool_calls",
            "tool_calls": [{"call_id": "call-1", "name": "read", "arguments": {"path": "README.md"}, "parse_error": null}],
            "usage": {"input_tokens": 10, "output_tokens": 42, "total_tokens": 52, "cache_read_input_tokens": null, "cache_write_input_tokens": null, "reasoning_output_tokens": null}
        }))
        .unwrap();
        match BackendEvent::from_live(&message_completed).unwrap() {
            BackendEvent::MessageOrigin {
                entry_id,
                tool_call_ids,
                event,
            } => {
                assert_eq!(entry_id, "msg-entry-1");
                assert_eq!(
                    tool_call_ids,
                    vec![crate::tool_cards::bounded_identity("call-1")]
                );
                assert!(matches!(
                    *event,
                    BackendEvent::MessageCompleted {
                        turn: 2,
                        output_tokens: Some(42),
                        ..
                    }
                ));
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let sha = "a".repeat(64);
        let tool_result = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "tool.result",
            "timestamp": "2026-01-02T03:04:05Z",
            "message_entry_id": "tool-entry-1",
            "call_id": "call-2",
            "name": "write",
            "output": "wrote file",
            "is_error": false,
            "before_text": "old text",
            "created": false,
            "edit_locations": [{"old_line": 1, "new_line": 2}],
            "images": [{"media_type": "image/png", "sha256": sha, "byte_size": 128, "width": 10, "height": 20}]
        }))
        .unwrap();
        match BackendEvent::from_live(&tool_result).unwrap() {
            BackendEvent::MessageOrigin {
                entry_id, event, ..
            } => {
                assert_eq!(entry_id, "tool-entry-1");
                match *event {
                    BackendEvent::ToolResult(result) => {
                        assert_eq!(result.before_text.as_deref(), Some("old text"));
                        assert!(!result.created);
                        assert_eq!(result.edit_locations.len(), 1);
                        assert_eq!(result.images, vec!["[image 10×20 png]"]);
                        assert_eq!(result.image_parts.len(), 1);
                    }
                    other => panic!("unexpected inner event: {other:?}"),
                }
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let auto_approved = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "tool.approval.resolved",
            "timestamp": "2026-01-02T03:04:05Z",
            "call_id": "call-3",
            "name": "bash",
            "approved": true,
            "source": "auto",
            "reason": "workspace safe"
        }))
        .unwrap();
        assert!(matches!(
            BackendEvent::from_live(&auto_approved).unwrap(),
            BackendEvent::ToolAutoApproved { note: Some(ref note), .. } if note == "workspace safe"
        ));

        let manual_denied = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "tool.approval.resolved",
            "timestamp": "2026-01-02T03:04:05Z",
            "call_id": "call-4",
            "name": "mcp_call",
            "target": "linear",
            "approved": false,
            "reason": "user denied"
        }))
        .unwrap();
        assert!(matches!(
            BackendEvent::from_live(&manual_denied).unwrap(),
            BackendEvent::ToolApprovalResolved {
                ref name,
                approved: false,
                reason: Some(ref reason),
                ..
            } if name == "linear" && reason == "user denied"
        ));

        let state_event = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.state",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "state-1",
            "state": {
                "provider": "openai",
                "model": "gpt-5",
                "mode": "plan",
                "auto_compaction_enabled": true,
                "web_search": true,
                "steering_mode": "one_at_a_time",
                "follow_up_mode": "all",
                "pending_steering_count": 0,
                "pending_follow_up_count": 0,
                "background_processes": [
                    {"process_id": "proc-1", "command": "sleep 1", "started_at_ms": 1234}
                ]
            }
        }))
        .unwrap();
        match BackendEvent::from_live(&state_event).unwrap() {
            BackendEvent::StateReported {
                command_id,
                mode,
                web_search,
                background_processes,
            } => {
                assert_eq!(command_id, "state-1");
                assert_eq!(mode, wisp_protocol::commands::AgentMode::Plan);
                assert!(web_search);
                assert_eq!(background_processes.len(), 1);
                assert_eq!(background_processes[0].started_at_ms, Some(1234));
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let ended_nonzero = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "process.ended",
            "timestamp": "2026-01-02T03:04:05Z",
            "process_id": "proc-2",
            "command": "false",
            "state": "completed",
            "exit_code": 2,
            "duration_ms": 55
        }))
        .unwrap();
        assert!(matches!(
            BackendEvent::from_live(&ended_nonzero).unwrap(),
            BackendEvent::ProcessEnded {
                state: crate::tool_cards::ProcessDisplayState::Failed,
                exit_code: Some(2),
                duration_ms: 55,
                ..
            }
        ));

        let wake_started = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.command.started",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "wake-1",
            "command_type": "process_wake"
        }))
        .unwrap();
        assert_eq!(
            BackendEvent::from_live(&wake_started).unwrap(),
            BackendEvent::WakeStarted {
                command_id: "wake-1".into()
            }
        );

        let prompt_started = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.command.started",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "prompt-1",
            "command_type": "prompt"
        }))
        .unwrap();
        assert_eq!(
            BackendEvent::from_live(&prompt_started).unwrap(),
            BackendEvent::Other {
                event_type: "rpc.command.started".into()
            }
        );
    }

    #[test]
    fn live_tool_proxying_search_and_directory_events_project_from_typed_payload() {
        let approval_requested = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "tool.approval.requested",
            "timestamp": "2026-01-02T03:04:05Z",
            "call_id": "call-approve",
            "name": "mcp_call",
            "target": "edit",
            "arguments": {
                "name": "edit",
                "arguments": {
                    "path": "a.rs",
                    "edits": [{"oldText": "x", "newText": "y"}]
                }
            },
            "safety": "mutating",
            "grants_allowed": false
        }))
        .unwrap();
        match BackendEvent::from_live(&approval_requested).unwrap() {
            BackendEvent::ToolApprovalRequested(pending) => {
                assert_eq!(pending.call_id, "call-approve");
                assert_eq!(pending.name, "edit");
                assert!(!pending.grants_allowed);
                assert!(matches!(
                    pending.detail_source,
                    crate::tool_detail::ToolDetailSource::Edit(ref source) if source.path == "a.rs"
                ));
                assert!(pending.arguments.get("edits").is_some());
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let exec_started_proxied = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "tool.execution.started",
            "timestamp": "2026-01-02T03:04:05Z",
            "call_id": "call-exec-1",
            "name": "mcp_call",
            "target": "bash",
            "arguments": {"name": "bash", "arguments": {"command": "pwd"}}
        }))
        .unwrap();
        match BackendEvent::from_live(&exec_started_proxied).unwrap() {
            BackendEvent::ToolTargetResolved(resolved) => {
                assert_eq!(resolved.call_id, "r11:call-exec-1");
                assert_eq!(resolved.name, "bash");
                assert_eq!(
                    resolved.arguments.get("command").and_then(|v| v.as_str()),
                    Some("pwd")
                );
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let exec_started_plain = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "tool.execution.started",
            "timestamp": "2026-01-02T03:04:05Z",
            "call_id": "call-exec-2",
            "name": "bash",
            "arguments": {"command": "pwd"}
        }))
        .unwrap();
        assert_eq!(
            BackendEvent::from_live(&exec_started_plain).unwrap(),
            BackendEvent::Other {
                event_type: "tool.execution.started".into()
            }
        );

        let nested_started = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "tool.nested.started",
            "timestamp": "2026-01-02T03:04:05Z",
            "parent_call_id": "parent-1",
            "call_id": "nested-1",
            "name": "read",
            "arguments": {"path": "lib.rs"}
        }))
        .unwrap();
        match BackendEvent::from_live(&nested_started).unwrap() {
            BackendEvent::ScriptCallStarted {
                parent_call_id,
                call_id,
                tool,
                arguments,
            } => {
                assert_eq!(parent_call_id, "r8:parent-1");
                assert_eq!(call_id, "nested-1");
                assert_eq!(tool, "read");
                assert_eq!(
                    arguments.get("path").and_then(|v| v.as_str()),
                    Some("lib.rs")
                );
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let nested_ended = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "tool.nested.ended",
            "timestamp": "2026-01-02T03:04:05Z",
            "parent_call_id": "parent-1",
            "call": {
                "call_id": "nested-1",
                "name": "read",
                "started_at": "2026-01-02T03:04:05Z",
                "duration_ms": 12
            }
        }))
        .unwrap();
        match BackendEvent::from_live(&nested_ended).unwrap() {
            BackendEvent::ScriptCallEnded {
                parent_call_id,
                call,
            } => {
                assert_eq!(parent_call_id, "r8:parent-1");
                assert_eq!(call.call_id, "nested-1");
                assert_eq!(call.tool, "read");
                assert_eq!(call.duration_ms, Some(12));
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let search_open_event = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "web.search",
            "timestamp": "2026-01-02T03:04:05Z",
            "turn": 3,
            "provider": "openai",
            "action": "open_page",
            "query": "https://example.com/docs",
            "sources": [{"url": "https://example.com/docs", "title": "Docs"}]
        }))
        .unwrap();
        match BackendEvent::from_live(&search_open_event).unwrap() {
            BackendEvent::WebSearch { turn, search } => {
                assert_eq!(turn, 3);
                assert_eq!(search.label, "Opened");
                assert!(!search.failed);
                assert!(search.argument.contains("example.com"));
                assert!(search.hosts.is_empty());
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let search_query_event = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "web.search",
            "timestamp": "2026-01-02T03:04:05Z",
            "turn": 3,
            "provider": "openai",
            "action": "search",
            "query": "rust docs",
            "sources": [{"url": "https://example.com/docs", "title": "Docs"}]
        }))
        .unwrap();
        match BackendEvent::from_live(&search_query_event).unwrap() {
            BackendEvent::WebSearch { turn, search } => {
                assert_eq!(turn, 3);
                assert_eq!(search.label, "Searched");
                assert_eq!(search.argument, "the web for \u{201c}rust docs\u{201d}");
                assert_eq!(search.hosts, vec!["example.com"]);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let msg_with_cost = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "message.completed",
            "timestamp": "2026-01-02T03:04:05Z",
            "turn": 4,
            "content": "done",
            "finish_reason": "stop",
            "cost": {
                "schema_version": 1,
                "currency": "USD",
                "provider": "openai",
                "model": "gpt-5",
                "billable": {
                    "input_tokens": 1000,
                    "cache_read_input_tokens": 0,
                    "cache_write_input_tokens": 0,
                    "output_tokens": 500
                },
                "rates": {
                    "input_usd_per_million": "10.0",
                    "output_usd_per_million": "20.0",
                    "cache_read_usd_per_million": null,
                    "cache_write_usd_per_million": null
                },
                "estimated_usd": "0.02"
            }
        }))
        .unwrap();
        match BackendEvent::from_live(&msg_with_cost).unwrap() {
            BackendEvent::MessageCompleted { turn, cost, .. } => {
                assert_eq!(turn, 4);
                let cost = cost.expect("projected message cost");
                assert_eq!(cost.label, "cost $0.020");
                assert!(!cost.lower_bound);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let dir_unchanged = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "session.directory_changed",
            "timestamp": "2026-01-02T03:04:05Z",
            "session_id": "sess-1",
            "cwd": "/new",
            "previous_cwd": null
        }))
        .unwrap();
        assert_eq!(
            BackendEvent::from_live(&dir_unchanged).unwrap(),
            BackendEvent::Other {
                event_type: "session.directory_changed".into()
            }
        );

        let dir_changed = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "session.directory_changed",
            "timestamp": "2026-01-02T03:04:05Z",
            "session_id": "sess-1",
            "cwd": "/new",
            "previous_cwd": "/old"
        }))
        .unwrap();
        assert_eq!(
            BackendEvent::from_live(&dir_changed).unwrap(),
            BackendEvent::DirectoryChanged {
                previous: "/old".into(),
                cwd: "/new".into(),
            }
        );

        let bash_result = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "tool.result",
            "timestamp": "2026-01-02T03:04:05Z",
            "call_id": "call-bash",
            "name": "bash",
            "output": "ok",
            "is_error": false,
            "created": true,
            "started_at": "2026-01-02T03:04:05Z"
        }))
        .unwrap();
        match BackendEvent::from_live(&bash_result).unwrap() {
            BackendEvent::ToolResult(result) => {
                assert!(!result.created);
                assert_eq!(result.started_at_ms, Some(1_767_323_045_000));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn live_rpc_report_and_preview_events_project_from_typed_payload() {
        let reloaded = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.settings.reloaded",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "reload-1",
            "applied": ["model"],
            "unchanged": ["provider"],
            "overridden": [],
            "restart_required": [],
            "state": {
                "provider": "openai",
                "model": "gpt-5",
                "mode": "build",
                "effort": "high",
                "auto_compaction_enabled": true,
                "web_search": false,
                "steering_mode": "one_at_a_time",
                "follow_up_mode": "all",
                "pending_steering_count": 0,
                "pending_follow_up_count": 0
            }
        }))
        .unwrap();
        match BackendEvent::from_live(&reloaded).unwrap() {
            BackendEvent::SettingsReloaded { command_id, report } => {
                assert_eq!(command_id, "reload-1");
                assert_eq!(report.applied, vec!["model"]);
                assert_eq!(report.unchanged, vec!["provider"]);
                assert_eq!(report.state.provider, "openai");
                assert_eq!(report.state.model.as_deref(), Some("gpt-5"));
                assert_eq!(report.state.effort.as_deref(), Some("high"));
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let permissions = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.permissions",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "perm-1",
            "permissions": {
                "mode": "auto_commands",
                "saved_mode": "ask",
                "project_path": "/repo",
                "session_only_yolo": true,
                "command_allow_rules": ["cargo test"]
            }
        }))
        .unwrap();
        match BackendEvent::from_live(&permissions).unwrap() {
            BackendEvent::PermissionsReported {
                command_id,
                permissions,
            } => {
                let permissions = permissions.unwrap();
                assert_eq!(command_id, "perm-1");
                assert_eq!(
                    permissions.mode,
                    wisp_protocol::commands::PermissionMode::AutoCommands
                );
                assert_eq!(
                    permissions.saved_mode,
                    Some(wisp_protocol::commands::PermissionMode::Ask)
                );
                assert!(permissions.session_only_yolo);
                assert_eq!(permissions.command_allow_rules, vec!["cargo test"]);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let codemode = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.codemode",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "cm-1",
            "codemode": {
                "setting": "automatic",
                "presentation": "codemode_only",
                "effective_presentation": "direct_and_codemode",
                "available": true,
                "offered": false,
                "env_setting": "always",
                "mcp_tools": 4,
                "scriptable_mcp_tools": 3
            }
        }))
        .unwrap();
        match BackendEvent::from_live(&codemode).unwrap() {
            BackendEvent::CodemodeReported {
                command_id,
                codemode,
            } => {
                let codemode = codemode.unwrap();
                assert_eq!(command_id, "cm-1");
                assert_eq!(
                    codemode.setting,
                    wisp_protocol::commands::CodemodeSetting::Automatic
                );
                assert_eq!(
                    codemode.presentation,
                    wisp_protocol::commands::CodemodePresentation::CodemodeOnly
                );
                assert_eq!(codemode.mcp_tools, 4);
                assert_eq!(codemode.scriptable_mcp_tools, 3);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let subagents = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.subagents",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "sub-1",
            "subagents": {
                "enabled": true,
                "offered": true,
                "env_enabled": null,
                "model": "gpt-5",
                "model_in_use": "gpt-5",
                "env_model": null,
                "tools": ["read"],
                "refused_tools": ["bash"],
                "kinds": [{
                    "name": "fresh",
                    "model": "gpt-5-mini",
                    "effort": "low",
                    "instructions": "stay focused"
                }],
                "max_tool_rounds": 8,
                "max_tasks": 3,
                "max_parallel": 2,
                "report_max_bytes": 4096
            }
        }))
        .unwrap();
        match BackendEvent::from_live(&subagents).unwrap() {
            BackendEvent::SubagentsReported {
                command_id,
                subagents,
            } => {
                let subagents = subagents.unwrap();
                assert_eq!(command_id, "sub-1");
                assert!(subagents.enabled);
                assert_eq!(subagents.kinds.len(), 1);
                assert_eq!(subagents.kinds[0].name, "fresh");
                assert_eq!(subagents.max_parallel, 2);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let git_diff = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.git_diff",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "diff-1",
            "generation": 2,
            "head": "deadbeef",
            "truncated": false,
            "files": [{
                "path": "src/lib.rs",
                "kind": "file",
                "status": "modified",
                "before": "old",
                "after": "new",
                "notice": "",
                "edits": [{
                    "call_id": "call-e1",
                    "entry_id": "entry-e1",
                    "tool": "edit"
                }]
            }]
        }))
        .unwrap();
        match BackendEvent::from_live(&git_diff).unwrap() {
            BackendEvent::GitDiffReported {
                command_id,
                snapshot,
            } => {
                let snapshot = snapshot.unwrap();
                assert_eq!(command_id, "diff-1");
                assert_eq!(snapshot.generation, 2);
                assert_eq!(snapshot.head, "deadbeef");
                assert_eq!(snapshot.files.len(), 1);
                assert_eq!(snapshot.files[0].edits[0].tool, "edit");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let preview = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.startup.history_preview",
            "timestamp": "2026-01-02T03:04:05Z",
            "lines": ["Recent session", "You: hello"]
        }))
        .unwrap();
        assert_eq!(
            BackendEvent::from_live(&preview).unwrap(),
            BackendEvent::StartupHistoryPreview {
                lines: vec!["Recent session".into(), "You: hello".into()],
            }
        );

        for (raw, expected) in [
            (
                serde_json::json!({
                    "type": "turn.started",
                    "timestamp": "2026-01-02T03:04:05Z",
                    "turn": 1
                }),
                "turn.started",
            ),
            (
                serde_json::json!({
                    "type": "session.saved",
                    "timestamp": "2026-01-02T03:04:05Z",
                    "session_id": "sess-1",
                    "path": "/tmp/sess-1.jsonl"
                }),
                "session.saved",
            ),
            (
                serde_json::json!({
                    "type": "model.provider_auto_switched",
                    "timestamp": "2026-01-02T03:04:05Z",
                    "command_id": "cmd-1",
                    "provider": "openai",
                    "model": "gpt-5"
                }),
                "model.provider_auto_switched",
            ),
        ] {
            let wire = wisp_protocol::events::deserialize(raw).unwrap();
            assert_eq!(
                BackendEvent::from_live(&wire).unwrap(),
                BackendEvent::Other {
                    event_type: expected.into()
                }
            );
        }
    }

    #[test]
    fn live_queue_and_session_events_project_from_typed_payload() {
        let sha = "a".repeat(64);
        let image = serde_json::json!({
            "media_type": "image/png",
            "sha256": sha,
            "byte_size": 128,
            "width": 10,
            "height": 20
        });

        let queue_updated = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "queue.updated",
            "timestamp": "2026-01-02T03:04:05Z",
            "steering": ["first"],
            "follow_up": ["next"],
            "steering_images": [[image.clone()]],
            "follow_up_images": [[]],
            "steering_mode": "all",
            "follow_up_mode": "one_at_a_time",
            "token": "tok-1",
            "command_id": "q-1"
        }))
        .unwrap();
        match BackendEvent::from_live(&queue_updated).unwrap() {
            BackendEvent::QueueSnapshot(snapshot) => {
                assert_eq!(snapshot.steering, vec!["first"]);
                assert_eq!(snapshot.follow_up, vec!["next"]);
                assert_eq!(snapshot.steering_image_counts, vec![1]);
                assert_eq!(snapshot.follow_up_image_counts, vec![0]);
                assert_eq!(
                    snapshot.steering_mode,
                    wisp_protocol::commands::QueueMode::All
                );
                assert_eq!(
                    snapshot.follow_up_mode,
                    wisp_protocol::commands::QueueMode::OneAtATime
                );
                assert_eq!(snapshot.token.as_deref(), Some("tok-1"));
                assert_eq!(snapshot.command_id.as_deref(), Some("q-1"));
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let queue_removed = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "queue.items.removed",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "rem-1",
            "operation": "pop",
            "kind": "steering",
            "steering": ["first"],
            "follow_up": [],
            "steering_images": [[image.clone()]],
            "follow_up_images": []
        }))
        .unwrap();
        match BackendEvent::from_live(&queue_removed).unwrap() {
            BackendEvent::QueueItemsRemoved {
                command_id,
                operation,
                kind,
                steering,
                steering_images,
                ..
            } => {
                assert_eq!(command_id, "rem-1");
                assert_eq!(operation, QueueRemovalOperation::Pop);
                assert_eq!(kind, Some(QueueKind::Steering));
                assert_eq!(steering, vec!["first"]);
                assert_eq!(steering_images.len(), 1);
                assert_eq!(steering_images[0].len(), 1);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let queue_injected = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "queue.message.injected",
            "timestamp": "2026-01-02T03:04:05Z",
            "message_entry_id": "entry-q-1",
            "kind": "follow_up",
            "content": "expanded skill instructions",
            "images": [image.clone()],
            "skill_invocation": {
                "name": "demo-skill",
                "original_content": "$demo-skill run check",
                "request": "run check",
                "content_sha256": sha,
                "instructions_truncated": false
            }
        }))
        .unwrap();
        match BackendEvent::from_live(&queue_injected).unwrap() {
            BackendEvent::MessageOrigin {
                entry_id, event, ..
            } => {
                assert_eq!(entry_id, "entry-q-1");
                match *event {
                    BackendEvent::QueueMessageInjected {
                        kind,
                        content,
                        images,
                        image_parts,
                    } => {
                        assert_eq!(kind, QueueKind::FollowUp);
                        assert_eq!(content, "$demo-skill run check");
                        assert_eq!(images, vec!["[image 10×20 png]"]);
                        assert_eq!(image_parts.len(), 1);
                    }
                    other => panic!("unexpected inner event: {other:?}"),
                }
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let sessions = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.sessions",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "sess-list-1",
            "sessions": [{
                "session_id": "s1",
                "session_path": "/tmp/s1.jsonl",
                "updated_at": "2026-01-02T03:04:05Z",
                "entry_count": 3,
                "active_leaf_id": "leaf-1",
                "name": "First"
            }],
            "selected_session_id": "s1",
            "selected_session_path": "/tmp/s1.jsonl",
            "selected_session_name": "First"
        }))
        .unwrap();
        match BackendEvent::from_live(&sessions).unwrap() {
            BackendEvent::SessionsReported {
                command_id,
                sessions,
                selected_session,
                ..
            } => {
                assert_eq!(command_id, "sess-list-1");
                assert_eq!(sessions.len(), 1);
                assert_eq!(sessions[0].updated_at, "2026-01-02T03:04:05Z");
                assert_eq!(selected_session.unwrap().session_id, "s1");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let selected = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.session.selected",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "sel-1",
            "session_id": "s1",
            "session_path": "/tmp/s1.jsonl",
            "active_leaf_id": "leaf-1",
            "entry_count": 3,
            "session_name": "First"
        }))
        .unwrap();
        match BackendEvent::from_live(&selected).unwrap() {
            BackendEvent::SessionSelected {
                command_id,
                session,
            } => {
                assert_eq!(command_id, "sel-1");
                assert_eq!(session.session_name.as_deref(), Some("First"));
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let renamed = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.session.name_changed",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "ren-1",
            "session_id": "s1",
            "session_path": "/tmp/s1.jsonl",
            "previous_name": "Old",
            "name": "New",
            "entry_count": 4
        }))
        .unwrap();
        match BackendEvent::from_live(&renamed).unwrap() {
            BackendEvent::SessionNameChanged {
                command_id,
                changed,
            } => {
                assert_eq!(command_id, "ren-1");
                assert_eq!(changed.previous_name.as_deref(), Some("Old"));
                assert_eq!(changed.session.session_name.as_deref(), Some("New"));
                assert_eq!(changed.entry_count, 4);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let trust_value = serde_json::json!({
            "type": "rpc.trust",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "trust-get-1",
            "trust": {
                "project_path": "/tmp/project",
                "trusted": false,
                "decision": null,
                "saved": null,
                "env_override": null,
                "broad_root": false,
                "ignored_saved_trust": false
            }
        });
        let live_trust = wisp_protocol::events::deserialize(trust_value.clone()).unwrap();
        for event in [
            BackendEvent::from_live(&live_trust).unwrap(),
            BackendEvent::from_projection_value(&trust_value).unwrap(),
        ] {
            match event {
                BackendEvent::TrustReported { command_id, trust } => {
                    assert_eq!(command_id, "trust-get-1");
                    let trust = trust.unwrap();
                    assert_eq!(trust.project_path, "/tmp/project");
                    assert!(!trust.trusted);
                    assert_eq!(trust.decision, None);
                }
                other => panic!("unexpected event: {other:?}"),
            }
        }

        let deleted_value = serde_json::json!({
            "type": "rpc.session.deleted",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "del-1",
            "session_id": "s2",
            "session_path": "/tmp/s2.jsonl",
            "scratch_removed": true
        });
        let live_deleted = wisp_protocol::events::deserialize(deleted_value.clone()).unwrap();
        for event in [
            BackendEvent::from_live(&live_deleted).unwrap(),
            BackendEvent::from_projection_value(&deleted_value).unwrap(),
        ] {
            match event {
                BackendEvent::SessionDeleted {
                    command_id,
                    deleted,
                } => {
                    assert_eq!(command_id, "del-1");
                    assert_eq!(deleted.session.session_id, "s2");
                    assert_eq!(deleted.session.session_path, "/tmp/s2.jsonl");
                    assert!(deleted.scratch_removed);
                }
                other => panic!("unexpected event: {other:?}"),
            }
        }

        let update_status_value = serde_json::json!({
            "type": "rpc.update.status",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "upd-1",
            "update": {
                "current_version": "0.1.0",
                "latest_version": "0.2.0",
                "update_available": true,
                "can_install": true,
                "update_command": "wisp update"
            }
        });
        let live_update_status =
            wisp_protocol::events::deserialize(update_status_value.clone()).unwrap();
        for event in [
            BackendEvent::from_live(&live_update_status).unwrap(),
            BackendEvent::from_projection_value(&update_status_value).unwrap(),
        ] {
            match event {
                BackendEvent::UpdateStatusReported { command_id, update } => {
                    assert_eq!(command_id, "upd-1");
                    assert!(update.update_available);
                    assert_eq!(update.latest_version, "0.2.0");
                }
                other => panic!("unexpected event: {other:?}"),
            }
        }

        let update_installed_value = serde_json::json!({
            "type": "rpc.update.installed",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "upd-2",
            "previous_version": "0.1.0",
            "installed_version": "0.2.0",
            "restart_required": true
        });
        let live_update_installed =
            wisp_protocol::events::deserialize(update_installed_value.clone()).unwrap();
        for event in [
            BackendEvent::from_live(&live_update_installed).unwrap(),
            BackendEvent::from_projection_value(&update_installed_value).unwrap(),
        ] {
            match event {
                BackendEvent::UpdateInstalled {
                    command_id,
                    installed,
                } => {
                    assert_eq!(command_id, "upd-2");
                    assert_eq!(installed.installed_version, "0.2.0");
                    assert!(installed.restart_required);
                }
                other => panic!("unexpected event: {other:?}"),
            }
        }

        let settings_value = serde_json::json!({
            "type": "rpc.settings",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "set-1",
            "settings": {
                "settings_path": "/tmp/.wisp/settings.json",
                "user_only_fields": ["protected_paths"],
                "user": {
                    "provider": "openai",
                    "tui_keybindings": {}
                },
                "effective": {
                    "provider": "openai",
                    "session_dir": "/tmp/.wisp/sessions",
                    "auth_path": "/tmp/.wisp/auth.json",
                    "protected_paths": [".env"],
                    "retry": {
                        "max_retries": 2,
                        "base_delay_seconds": 0.5,
                        "max_delay_seconds": 30.0
                    },
                    "codex_read_timeout_seconds": 300.0,
                    "context_reserve_tokens": 16384,
                    "auto_compaction_enabled": true,
                    "web_search": false,
                    "tui_keybindings": {}
                },
                "overrides": [{"field": "provider", "source": "env"}],
                "applied": ["web_search"],
                "restart_required": []
            }
        });
        let live_settings = wisp_protocol::events::deserialize(settings_value.clone()).unwrap();
        for event in [
            BackendEvent::from_live(&live_settings).unwrap(),
            BackendEvent::from_projection_value(&settings_value).unwrap(),
        ] {
            match event {
                BackendEvent::SettingsReported {
                    command_id,
                    settings,
                } => {
                    assert_eq!(command_id, "set-1");
                    assert_eq!(settings.effective.provider, "openai");
                    assert_eq!(settings.applied, vec!["web_search".to_owned()]);
                }
                other => panic!("unexpected event: {other:?}"),
            }
        }

        let cloned = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.session.cloned",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "clone-1",
            "source_session_id": "s1",
            "source_session_path": "/tmp/s1.jsonl",
            "source_active_leaf_id": "leaf-1",
            "source_session_name": "Old",
            "session_id": "s2",
            "session_path": "/tmp/s2.jsonl",
            "active_leaf_id": "leaf-1",
            "session_name": "Clone",
            "entry_count": 4
        }))
        .unwrap();
        match BackendEvent::from_live(&cloned).unwrap() {
            BackendEvent::SessionCloned {
                command_id,
                derived,
            } => {
                assert_eq!(command_id, "clone-1");
                assert_eq!(derived.source.session_id, "s1");
                assert_eq!(derived.session.session_id, "s2");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let forked = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.session.forked",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "fork-1",
            "source_session_id": "s1",
            "source_session_path": "/tmp/s1.jsonl",
            "source_active_leaf_id": "leaf-1",
            "source_session_name": "Old",
            "session_id": "s3",
            "session_path": "/tmp/s3.jsonl",
            "active_leaf_id": "leaf-0",
            "session_name": "Fork",
            "entry_count": 2,
            "selected_entry_id": "e-1",
            "selected_prompt": "retry this",
            "selected_images": [image.clone()]
        }))
        .unwrap();
        match BackendEvent::from_live(&forked).unwrap() {
            BackendEvent::SessionForked {
                command_id,
                derived,
            } => {
                assert_eq!(command_id, "fork-1");
                assert_eq!(derived.selected_entry_id.as_deref(), Some("e-1"));
                assert_eq!(derived.selected_prompt.as_deref(), Some("retry this"));
                assert_eq!(derived.selected_images.len(), 1);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let tree = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.session.tree",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "tree-1",
            "session_id": "s1",
            "session_path": "/tmp/s1.jsonl",
            "active_leaf_id": "e-1",
            "total_node_count": 2,
            "truncated": true,
            "next_after_entry_id": "e-1",
            "nodes": [{
                "entry_id": "e-1",
                "parent_id": null,
                "operation_id": null,
                "created_at": "2026-01-02T03:04:05Z",
                "kind": "message",
                "role": "user",
                "preview": "hello",
                "preview_truncated": false
            }]
        }))
        .unwrap();
        match BackendEvent::from_live(&tree).unwrap() {
            BackendEvent::SessionTreeReported { command_id, page } => {
                assert_eq!(command_id, "tree-1");
                assert!(page.truncated);
                assert_eq!(page.nodes.len(), 1);
                assert_eq!(page.nodes[0].role.as_deref(), Some("user"));
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let navigated = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.session.tree.navigated",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "nav-1",
            "session_id": "s1",
            "session_path": "/tmp/s1.jsonl",
            "selected_entry_id": "e-1",
            "previous_active_leaf_id": "e-2",
            "active_leaf_id": "e-1",
            "editor_text": "draft",
            "editor_images": [image.clone()],
            "changed": true,
            "entry_count": 2
        }))
        .unwrap();
        match BackendEvent::from_live(&navigated).unwrap() {
            BackendEvent::SessionTreeNavigated {
                command_id,
                navigation,
            } => {
                assert_eq!(command_id, "nav-1");
                assert!(navigation.changed);
                assert_eq!(navigation.editor_text.as_deref(), Some("draft"));
                assert_eq!(navigation.editor_images.len(), 1);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let unreverted = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.session.tree.unreverted",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "unrev-1",
            "session_id": "s1",
            "session_path": "/tmp/s1.jsonl",
            "source_transition_id": "tr-1",
            "previous_active_leaf_id": "e-1",
            "active_leaf_id": "e-2",
            "entry_count": 2
        }))
        .unwrap();
        match BackendEvent::from_live(&unreverted).unwrap() {
            BackendEvent::SessionTreeUnreverted {
                command_id,
                unreverted,
            } => {
                assert_eq!(command_id, "unrev-1");
                assert_eq!(unreverted.source_transition_id, "tr-1");
                assert_eq!(unreverted.active_leaf_id.as_deref(), Some("e-2"));
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let messages = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.messages",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "msgs-1",
            "session_id": "s1",
            "session_path": "/tmp/s1.jsonl",
            "active_leaf_id": "m-1",
            "truncated": false,
            "next_before_entry_id": null,
            "next_after_entry_id": null,
            "messages": [{
                "entry_id": "m-1",
                "parent_id": null,
                "operation_id": null,
                "created_at": "2026-01-02T03:04:05Z",
                "role": "user",
                "content": "hello",
                "content_original_bytes": 5,
                "content_truncated": false,
                "images": [],
                "tool_call_id": null,
                "auto_approved": false,
                "approval_note": null,
                "tool_name": null,
                "tool_calls": [],
                "tool_calls_original_count": 0,
                "tool_calls_truncated": false,
                "response_id": null,
                "finish_reason": null,
                "is_error": false,
                "usage": null,
                "cost": null,
                "web_searches": [],
                "run_completed": null,
                "moved_to": null,
                "tool_result": null,
                "skill_invocation": null,
                "process_wake": false
            }]
        }))
        .unwrap();
        match BackendEvent::from_live(&messages).unwrap() {
            BackendEvent::MessagesReported {
                command_id,
                messages,
            } => {
                assert_eq!(command_id, "msgs-1");
                assert_eq!(messages.session.unwrap().session_id, "s1");
                assert_eq!(messages.durable_entry_ids, vec!["m-1"]);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn live_remaining_other_variants_and_edge_cases_project_from_typed_payload() {
        for (raw, expected) in [
            (
                serde_json::json!({
                    "type": "provider.retrying",
                    "timestamp": "2026-01-02T03:04:05Z",
                    "turn": 1,
                    "provider": "openai",
                    "attempt": 1,
                    "max_attempts": 3,
                    "delay_seconds": 1.0,
                    "reason": "rate_limit",
                    "status_code": 429
                }),
                "provider.retrying",
            ),
            (
                serde_json::json!({
                    "type": "context.pressure",
                    "timestamp": "2026-01-02T03:04:05Z",
                    "turn": 1,
                    "provider": "openai",
                    "model": "gpt-5",
                    "observed_tokens": 9000,
                    "context_window": 10000,
                    "remaining_tokens": 1000,
                    "pressure_ratio": 0.9
                }),
                "context.pressure",
            ),
            (
                serde_json::json!({
                    "type": "context.overflow",
                    "timestamp": "2026-01-02T03:04:05Z",
                    "turn": 1,
                    "provider": "openai",
                    "model": "gpt-5",
                    "context_window": 10000,
                    "message": "too long"
                }),
                "context.overflow",
            ),
            (
                serde_json::json!({
                    "type": "trust.resolved",
                    "timestamp": "2026-01-02T03:04:05Z",
                    "request_id": "req-1",
                    "project_path": "/repo",
                    "trusted": true,
                    "reason": null
                }),
                "trust.resolved",
            ),
            (
                serde_json::json!({
                    "type": "turn.completed",
                    "timestamp": "2026-01-02T03:04:05Z",
                    "turn": 1,
                    "finish_reason": "stop",
                    "outcome": "completed"
                }),
                "turn.completed",
            ),
        ] {
            let wire = wisp_protocol::events::deserialize(raw).unwrap();
            assert_eq!(
                BackendEvent::from_live(&wire).unwrap(),
                BackendEvent::Other {
                    event_type: expected.into()
                }
            );
        }

        let sha = "b".repeat(64);
        let oversized_image = serde_json::json!({
            "media_type": "image/png",
            "sha256": sha,
            "byte_size": (crate::composer_images::MAX_IMAGE_BYTES as u64) + 1,
            "width": 10,
            "height": 20
        });
        let plain_injected = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "queue.message.injected",
            "timestamp": "2026-01-02T03:04:05Z",
            "message_entry_id": null,
            "kind": "steering",
            "content": "plain message",
            "images": [oversized_image],
            "skill_invocation": null
        }))
        .unwrap();
        match BackendEvent::from_live(&plain_injected).unwrap() {
            BackendEvent::QueueMessageInjected {
                kind,
                content,
                images,
                image_parts,
            } => {
                assert_eq!(kind, QueueKind::Steering);
                assert_eq!(content, "plain message");
                assert_eq!(images, vec!["[image 10×20 png]"]);
                assert!(image_parts.is_empty());
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let too_many_queue = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "queue.updated",
            "timestamp": "2026-01-02T03:04:05Z",
            "steering": vec!["x"; QUEUE_MESSAGE_LIMIT + 1],
            "follow_up": []
        }))
        .unwrap();
        assert!(matches!(
            BackendEvent::from_live(&too_many_queue),
            Err(EventProjectionError::TooManyQueueMessages { ref event_type }) if event_type == "queue.updated"
        ));

        let oversized_queue = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "queue.updated",
            "timestamp": "2026-01-02T03:04:05Z",
            "steering": ["a".repeat(QUEUE_CONTENT_BYTES_LIMIT + 1)],
            "follow_up": []
        }))
        .unwrap();
        assert!(matches!(
            BackendEvent::from_live(&oversized_queue),
            Err(EventProjectionError::OversizedQueueContent { ref event_type }) if event_type == "queue.updated"
        ));

        let misaligned_images = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "queue.updated",
            "timestamp": "2026-01-02T03:04:05Z",
            "steering": ["one"],
            "follow_up": [],
            "steering_images": [[], []]
        }))
        .unwrap();
        assert!(matches!(
            BackendEvent::from_live(&misaligned_images),
            Err(EventProjectionError::InvalidField { ref event_type, field: "steering_images" }) if event_type == "queue.updated"
        ));

        let misaligned_clear = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "queue.items.removed",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "rem-bad",
            "operation": "clear",
            "kind": null,
            "steering": ["a"],
            "follow_up": ["b"],
            "steering_images": [],
            "follow_up_images": [[], []]
        }))
        .unwrap();
        assert!(matches!(
            BackendEvent::from_live(&misaligned_clear),
            Err(EventProjectionError::InvalidField { ref event_type, field: "follow_up_images" }) if event_type == "queue.items.removed"
        ));

        let oversized_selected = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.sessions",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "sess-bad",
            "sessions": [],
            "selected_session_id": "x".repeat(SESSION_ID_MAX_BYTES + 1),
            "selected_session_path": "/tmp/s1.jsonl"
        }))
        .unwrap();
        assert!(matches!(
            BackendEvent::from_live(&oversized_selected),
            Err(EventProjectionError::OversizedField { ref event_type, field: "selected_session_id", .. }) if event_type == "rpc.sessions"
        ));

        let empty_tree = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.session.tree",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "tree-empty",
            "session_id": null,
            "session_path": null,
            "total_node_count": 0,
            "nodes": []
        }))
        .unwrap();
        match BackendEvent::from_live(&empty_tree).unwrap() {
            BackendEvent::SessionTreeReported { command_id, page } => {
                assert_eq!(command_id, "tree-empty");
                assert!(page.session.is_none());
                assert!(page.nodes.is_empty());
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let long_preview_tree = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.session.tree",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "tree-trunc",
            "session_id": "s1",
            "session_path": "/tmp/s1.jsonl",
            "total_node_count": 1,
            "nodes": [{
                "entry_id": "e-1",
                "parent_id": null,
                "operation_id": null,
                "created_at": "2026-01-02T03:04:05Z",
                "kind": "compaction",
                "role": null,
                "preview": "p".repeat(SESSION_LABEL_MAX_BYTES + 20),
                "preview_truncated": false
            }]
        }))
        .unwrap();
        match BackendEvent::from_live(&long_preview_tree).unwrap() {
            BackendEvent::SessionTreeReported { page, .. } => {
                assert!(page.nodes[0].preview_truncated);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let single_tool_msg = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.messages",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "msgs-tool",
            "session_id": "s1",
            "session_path": "/tmp/s1.jsonl",
            "messages": [{
                "entry_id": "t-1",
                "parent_id": null,
                "operation_id": null,
                "created_at": "2026-01-02T03:04:05Z",
                "role": "tool",
                "content": "output",
                "content_original_bytes": 6,
                "content_truncated": false,
                "images": [],
                "tool_call_id": "call-t1",
                "tool_name": "bash",
                "tool_result": {
                    "status": "done",
                    "exit_code": 0,
                    "output_has_exit_status": true,
                    "before_text": null,
                    "created": false,
                    "summary": null,
                    "truncated": false,
                    "duration_ms": 10,
                    "process_started_at": null,
                    "process_ended_at": null,
                    "target": null,
                    "edit_locations": [],
                    "nested_calls": [],
                    "nested_calls_omitted": null
                }
            }]
        }))
        .unwrap();
        match BackendEvent::from_live(&single_tool_msg).unwrap() {
            BackendEvent::MessagesReported {
                command_id,
                messages,
            } => {
                assert_eq!(command_id, "msgs-tool");
                assert!(messages.exact_tool_result.is_some());
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let failed_msgs = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.messages",
            "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "msgs-fail",
            "session_id": "s1",
            "session_path": "/tmp/s1.jsonl",
            "messages": [{
                "entry_id": "",
                "parent_id": null,
                "operation_id": null,
                "created_at": "2026-01-02T03:04:05Z",
                "role": "tool",
                "content": "output",
                "content_original_bytes": 6,
                "content_truncated": false,
                "images": [],
                "tool_call_id": null,
                "tool_name": "bash"
            }]
        }))
        .unwrap();
        assert!(matches!(
            BackendEvent::from_live(&failed_msgs).unwrap(),
            BackendEvent::MessagesProjectionFailed { ref command_id, .. } if command_id == "msgs-fail"
        ));
    }

    fn wake_started(command_id: &str) -> BackendEvent {
        BackendEvent::from_projection_value(&serde_json::json!({
            "type": "rpc.command.started", "timestamp": "2026-11-13T09:00:00Z",
            "command_id": command_id, "command_type": "process_wake",
        }))
        .unwrap()
    }

    #[test]
    fn wake_run_adopted() {
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();

        reduce(
            &mut state,
            UiAction::BackendEvent(wake_started("wake-1")),
            &mut ids,
        )
        .unwrap();

        assert_eq!(state.view_status, ViewStatus::Running);
        assert_eq!(
            state.current_command,
            Some(ActiveCommand {
                id: "wake-1".into(),
                command_type: ActiveCommandType::Wake,
            })
        );
        let prompt = state.transcript.latest_user_entry().unwrap();
        assert_eq!(
            state.transcript.entry(prompt).unwrap().display_content(),
            background_processes::WAKE_PROMPT_LABEL
        );

        let cancel = reduce(&mut state, UiAction::Cancel, &mut ids).unwrap();
        assert_eq!(command_value(&cancel[0]).unwrap()["target_id"], "wake-1");

        reduce(
            &mut state,
            UiAction::BackendEvent(finished("wake-1", "process_wake", true)),
            &mut ids,
        )
        .unwrap();
        assert_eq!(state.current_command, None);
        assert_eq!(state.view_status, ViewStatus::Idle);
    }

    #[test]
    fn preempted_wake_stays_hidden() {
        // The user's prompt reached the backend after the wake started; the backend
        // cancels the wake for it, and the wake's output never shows.
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();
        let running = ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        };
        state.current_command = Some(running.clone());
        state.transcript.append_prompt("hello".into());
        let delta = |text: &str| {
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "message.delta", "turn": 1, "delta": text,
            }))
            .unwrap()
        };
        let mut apply = |state: &mut UiState, event: BackendEvent| {
            reduce(state, UiAction::BackendEvent(event), &mut ids).unwrap();
        };

        apply(&mut state, wake_started("wake-1"));
        apply(&mut state, delta("from the wake"));
        apply(
            &mut state,
            BackendEvent::CommandFinished {
                command_id: "wake-1".into(),
                command_type: "process_wake".into(),
                ok: false,
                error: Some("RPC command cancelled: wake-1".into()),
            },
        );
        apply(&mut state, delta("for hello"));

        assert_eq!(state.current_command, Some(running));
        let shown: Vec<_> = state
            .transcript
            .entries()
            .iter()
            .map(|entry| entry.display_content().to_owned())
            .collect();
        assert_eq!(shown, ["hello", "for hello"]);
    }

    #[test]
    fn other_starts_stay_unknown() {
        let event = BackendEvent::from_projection_value(&serde_json::json!({
            "type": "rpc.command.started", "timestamp": "2026-11-13T09:00:00Z",
            "command_id": "prompt-1", "command_type": "prompt",
        }))
        .unwrap();
        assert!(matches!(event, BackendEvent::Other { .. }));
    }

    #[test]
    fn process_end_closes_its_card() {
        use crate::tool_cards::ProcessDisplayState;
        let ended = |process_id: &str, state: &str, exit_code: Option<i32>| {
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "process.ended",
                "timestamp": "2026-11-13T09:00:00Z",
                "process_id": process_id,
                "command": "gh pr checks 1 --watch",
                "state": state,
                "exit_code": exit_code,
                "duration_ms": 252_000,
                "notify": true,
            }))
            .unwrap()
        };
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();

        for event in [
            ended("ok", "completed", Some(0)),
            ended("red", "completed", Some(4)),
            ended("slow", "timed_out", None),
        ] {
            reduce(&mut state, UiAction::BackendEvent(event), &mut ids).unwrap();
        }

        let cards: Vec<_> = state
            .transcript
            .entries()
            .iter()
            .filter_map(|entry| entry.process_card())
            .map(|card| {
                (
                    card.process_id.as_str(),
                    card.display_state,
                    card.exit_code,
                    card.elapsed_ms,
                )
            })
            .collect();
        assert_eq!(
            cards,
            [
                ("ok", ProcessDisplayState::Completed, Some(0), Some(252_000)),
                ("red", ProcessDisplayState::Failed, Some(4), Some(252_000)),
                ("slow", ProcessDisplayState::TimedOut, None, Some(252_000)),
            ]
        );
        // A process the user stopped reads as cancelled; a running one is no end.
        let ended_as = |state: &str| {
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "process.ended",
                "process_id": "x",
                "command": "make",
                "state": state,
                "duration_ms": 1,
            }))
        };
        assert!(matches!(
            ended_as("cancelled"),
            Ok(BackendEvent::ProcessEnded {
                state: ProcessDisplayState::Cancelled,
                ..
            })
        ));
        assert!(ended_as("running").is_err());
    }

    #[test]
    fn connection_events_project_sanitized_catalog_and_monotonic_progress() {
        let catalog = BackendEvent::from_projection_value(&serde_json::json!({
            "type": "rpc.connection_catalog",
            "command_id": "connection-1",
            "catalog": {"providers": [{
                "id": "openai",
                "label": "OpenAI",
                "methods": [{
                    "provider": "openai",
                    "label": "API key",
                    "kind": "api_key",
                    "source": "environment",
                    "environment_variable": "OPENAI_API_KEY",
                    "oauth_expires_at": null,
                    "has_stored_credential": false
                }]
            }]}
        }))
        .unwrap();
        assert!(matches!(
            catalog,
            BackendEvent::ConnectionCatalogReported { command_id, ref catalog }
            if command_id == "connection-1" && catalog.providers[0].methods[0].environment_variable.as_deref() == Some("OPENAI_API_KEY")
        ));
        let live = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.device_code.progress",
            "timestamp": "2026-01-01T00:00:00Z",
            "command_id": "device-1",
            "provider": "openai-codex",
            "attempt": 2
        }))
        .unwrap();
        assert!(matches!(
            BackendEvent::from_live(&live).unwrap(),
            BackendEvent::DeviceCodeProgress { command_id, progress }
            if command_id == "device-1" && progress.attempt == 2
        ));
        assert!(
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "rpc.device_code.progress",
                "command_id": "device-1",
                "provider": "openai-codex",
                "attempt": 10_001
            }))
            .is_err()
        );
    }

    #[test]
    fn session_event_projection_is_bounded_and_keeps_backend_order() {
        let event = BackendEvent::from_projection_value(&serde_json::json!({
            "type": "rpc.sessions",
            "command_id": "sessions-1",
            "sessions": [
                {"session_id": "second", "session_path": "/sessions/second.jsonl", "name": null, "updated_at": "later", "entry_count": 2},
                {"session_id": "first", "session_path": "/sessions/first.jsonl", "name": "first name", "updated_at": "earlier", "entry_count": 1}
            ],
            "selected_session_id": "first",
            "selected_session_path": "/sessions/first.jsonl",
            "selected_session_name": "first name"
        }))
        .unwrap();
        assert!(matches!(
            event,
            BackendEvent::SessionsReported { sessions, selected_session: Some(selected), .. }
                if sessions.iter().map(|session| session.session_id.as_str()).collect::<Vec<_>>() == ["second", "first"]
                    && selected.session_id == "first"
        ));
        assert!(
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "rpc.session.selected", "command_id": "select-1",
                "session_id": "x".repeat(SESSION_ID_MAX_BYTES + 1),
                "session_path": "/sessions/x.jsonl", "session_name": null
            }))
            .is_err()
        );
    }

    #[test]
    fn session_workflow_event_projection_is_bounded_and_rejects_duplicate_tree_nodes() {
        let cloned = BackendEvent::from_projection_value(&serde_json::json!({
            "type": "rpc.session.cloned",
            "command_id": "clone-1",
            "source_session_id": "source",
            "source_session_path": "/sessions/source.jsonl",
            "source_session_name": "Source",
            "source_active_leaf_id": "entry-1",
            "session_id": "clone",
            "session_path": "/sessions/clone.jsonl",
            "session_name": "Clone",
            "active_leaf_id": "entry-1",
            "entry_count": 1
        }))
        .unwrap();
        assert!(matches!(
            cloned,
            BackendEvent::SessionCloned { derived, .. }
                if derived.source.session_id == "source"
                    && derived.session.session_name.as_deref() == Some("Clone")
        ));

        let node = serde_json::json!({
            "entry_id": "entry-1",
            "parent_id": null,
            "operation_id": "prompt-1",
            "created_at": "2026-01-02T03:04:05Z",
            "kind": "message",
            "role": "user",
            "preview": "x".repeat(SESSION_LABEL_MAX_BYTES + 20),
            "preview_truncated": false
        });
        let page = BackendEvent::from_projection_value(&serde_json::json!({
            "type": "rpc.session.tree",
            "command_id": "tree-1",
            "session_id": "source",
            "session_path": "/sessions/source.jsonl",
            "active_leaf_id": "entry-1",
            "total_node_count": 1,
            "nodes": [node.clone()],
            "truncated": false,
            "next_after_entry_id": null
        }))
        .unwrap();
        assert!(matches!(
            page,
            BackendEvent::SessionTreeReported { page, .. }
                if page.nodes[0].preview.len() <= SESSION_LABEL_MAX_BYTES
                    && page.nodes[0].preview_truncated
        ));
        assert!(
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "rpc.session.tree",
                "command_id": "tree-2",
                "session_id": "source",
                "session_path": "/sessions/source.jsonl",
                "active_leaf_id": "entry-1",
                "total_node_count": 2,
                "nodes": [node.clone(), node],
                "truncated": false,
                "next_after_entry_id": null
            }))
            .is_err()
        );
    }

    #[test]
    fn tool_progress_shows_live_output_until_the_result_replaces_it() {
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();
        let mut apply = |state: &mut UiState, event: Value| {
            reduce(
                state,
                UiAction::BackendEvent(BackendEvent::from_projection_value(&event).unwrap()),
                &mut ids,
            )
            .unwrap()
        };
        let progress = |sequence: u64, stdout: &str, stderr: &str| {
            serde_json::json!({
                "type": "tool.execution.progress", "call_id": "build", "name": "bash",
                "sequence": sequence, "elapsed_ms": 500 * sequence,
                "stdout_tail": stdout, "stderr_tail": stderr,
                "stdout_bytes": stdout.len(), "stderr_bytes": stderr.len()
            })
        };
        apply(
            &mut state,
            serde_json::json!({
                "type": "tool.call", "call_id": "build", "name": "bash",
                "arguments": {"command": "make"}
            }),
        );
        let target = state
            .transcript
            .tool_entry_for_call(&bounded_identity("build"))
            .unwrap();
        let card = |state: &UiState| {
            state
                .transcript
                .entry(target)
                .and_then(|entry| entry.tool_card())
                .unwrap()
                .clone()
        };

        let effects = apply(
            &mut state,
            progress(2, "compiling a\ncompiling b\n", "warn\n"),
        );
        assert!(matches!(effects.as_slice(), [UiEffect::RequestRender]));
        let live = card(&state);
        assert_eq!(live.retained_output.text, "compiling a\ncompiling b\nwarn");
        assert_eq!(live.retained_output.dropped_bytes, 0);
        assert_eq!(live.live_line(), Some("compiling b"));

        // A snapshot older than the one shown arrives late and is ignored.
        assert!(apply(&mut state, progress(1, "stale\n", "")).is_empty());
        assert_eq!(card(&state).live_line(), Some("compiling b"));

        // Only stderr moved, so the collapsed card follows it.
        apply(
            &mut state,
            progress(3, "compiling a\ncompiling b\n", "warn\nlinking\n"),
        );
        assert_eq!(card(&state).live_line(), Some("linking"));

        // Tails shorter than the totals mean earlier output scrolled away.
        apply(
            &mut state,
            serde_json::json!({
                "type": "tool.execution.progress", "call_id": "build", "name": "bash",
                "sequence": 4, "elapsed_ms": 2000,
                "stdout_tail": "compiling z\n", "stderr_tail": "",
                "stdout_bytes": 112, "stderr_bytes": 12
            }),
        );
        assert_eq!(card(&state).retained_output.dropped_bytes, 100 + 12);

        apply(
            &mut state,
            serde_json::json!({
                "type": "tool.result", "call_id": "build", "name": "bash",
                "output": "Command exited with code 0: done", "is_error": false,
                "exit_code": 0, "output_has_exit_status": true
            }),
        );
        let finished = card(&state);
        assert_eq!(finished.live_line(), None);
        assert!(!finished.retained_output.text.contains("linking"));

        // Progress can no longer change a card that has its result.
        assert!(apply(&mut state, progress(5, "late\n", "")).is_empty());
        assert_eq!(card(&state), finished);
    }

    #[test]
    fn tool_result_with_many_origins_remains_visible_after_completion() {
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();
        let call_id = bounded_identity("poll-final");
        let call = BackendEvent::from_projection_value(&serde_json::json!({
            "type": "tool.call", "call_id": "poll-final", "name": "bash",
            "arguments": {"operation": "poll", "process_id": "process-1"}
        }))
        .unwrap();
        reduce(&mut state, UiAction::BackendEvent(call), &mut ids).unwrap();
        let target = state.transcript.tool_entry_for_call(&call_id).unwrap();
        // Completing a long-lived process must retain its entire transcript row.
        for index in 0..1_200 {
            state
                .transcript
                .add_live_origin(target, &format!("origin-{index}"));
        }
        let mut result = serde_json::json!({
            "type": "tool.execution.ended", "message_entry_id": "final-result",
            "call_id": "poll-final", "name": "bash", "is_error": false,
            "output": "final output", "process_id": "process-1",
            "process_state": "completed", "exit_code": 0
        });
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::from_projection_value(&result).unwrap()),
            &mut ids,
        )
        .unwrap();
        assert!(state.transcript.has_unresolved_tool_call(&call_id));
        assert!(state.transcript.entry(target).is_some());
        assert!(state.transcript.live_history_gap().is_none());

        result["type"] = "tool.result".into();
        result["message_entry_id"] = Value::Null;
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::from_projection_value(&result).unwrap()),
            &mut ids,
        )
        .unwrap();
        assert!(state.transcript.entry(target).is_some());
        assert!(state.transcript.live_history_gap().is_none());
        assert!(!state.transcript.has_unresolved_tool_call(&call_id));
        assert_eq!(state.transcript.entries().len(), 1);
        assert!(!state.transcript.is_live_history_marker(target));
    }

    #[test]
    fn tool_event_projection_preserves_structured_fields_and_trace_defaults() {
        assert!(matches!(
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.call",
                "call_id": "call-1",
                "name": "read",
                "arguments": {"path": "README.md"}
            }))
            .unwrap(),
            BackendEvent::ToolCall(ToolCallInput { call_id, name, arguments, .. })
                if call_id == bounded_identity("call-1")
                    && name == "read"
                    && arguments["path"] == "README.md"
        ));
        assert_eq!(
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.approval.resolved",
                "call_id": "call-1",
                "name": "read",
                "approved": true
            }))
            .unwrap(),
            BackendEvent::ToolApprovalResolved {
                call_id: bounded_identity("call-1"),
                name: "read".into(),
                approved: true,
                reason: None,
            }
        );
        let projected = BackendEvent::from_projection_value(&serde_json::json!({
            "type": "tool.result", "message_entry_id": null,
            "call_id": "call-1",
            "name": "bash",
            "output": "still running",
            "is_error": false,
            "process_id": "process-1",
            "process_state": "running",
            "stdout": "chunk",
            "stdout_dropped_bytes": 7
        }))
        .unwrap();
        assert!(matches!(
            projected,
            BackendEvent::ToolResult(result) if result.call_id == bounded_identity("call-1")
                && result.process_id.as_deref() == Some(bounded_identity("process-1").as_str())
                && result.process_state.as_deref() == Some("running")
                && result.stdout.as_deref() == Some("chunk")
                && result.stdout_dropped_bytes == 7
                && !result.truncated
        ));
    }

    #[test]
    fn inspection_keeps_nested_arguments() {
        let arguments = serde_json::json!({
            "command": format!("echo {} tail", "x".repeat(500)),
            "options": {"tags": ["inspect-only"]}
        });
        let event = serde_json::json!({
            "type":"tool.approval.requested", "timestamp":"2026-01-02T03:04:05Z",
            "call_id":"proxied", "name":"mcp_call", "target":"bash",
            "arguments":{"name":"bash","arguments":arguments}, "safety":"command"
        });
        let live = wisp_protocol::events::deserialize(event.clone()).unwrap();
        for projected in [
            BackendEvent::from_live(&live).unwrap(),
            BackendEvent::from_projection_value(&event).unwrap(),
        ] {
            let BackendEvent::ToolApprovalRequested(pending) = projected else {
                panic!("expected approval");
            };
            let retained = pending.inspection.unwrap();
            assert_eq!(retained.fields(), arguments.as_object().unwrap());
            assert!(!format!("{retained:?}").contains("inspect-only"));
            assert!(!pending.arguments.to_string().contains("tail"));
            assert!(pending.arguments.get("options").is_none());
        }
    }

    #[test]
    fn proxied_approval_names_target() {
        // On-demand MCP's `mcp_call` asks to approve the tool it runs; the panel and
        // the session grant it offers must name that tool, not the proxy.
        let BackendEvent::ToolApprovalRequested(approval) =
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.approval.requested",
                "call_id": "proxied",
                "name": "mcp_call",
                "target": "mcp__db__drop_table",
                "arguments": {"name": "mcp__db__drop_table", "arguments": {"table": "users"}},
                "safety": "command"
            }))
            .unwrap()
        else {
            panic!("tool approval expected");
        };
        assert_eq!(approval.name, "mcp__db__drop_table");

        let BackendEvent::ToolApprovalRequested(direct) =
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.approval.requested",
                "call_id": "direct",
                "name": "mcp__db__drop_table",
                "target": null,
                "arguments": {"table": "users"},
                "safety": "command"
            }))
            .unwrap()
        else {
            panic!("tool approval expected");
        };
        assert_eq!(direct.name, "mcp__db__drop_table");
        assert_eq!(approval.arguments, direct.arguments);

        // Without a backend target the call is not proxied, so a tool of the user's
        // own named `mcp_call` cannot pass itself off as the MCP tool it names.
        let BackendEvent::ToolApprovalRequested(own) =
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.approval.requested",
                "call_id": "own",
                "name": "mcp_call",
                "target": null,
                "arguments": {"name": "mcp__db__list_tables", "arguments": {}},
                "safety": "command"
            }))
            .unwrap()
        else {
            panic!("tool approval expected");
        };
        assert_eq!(own.name, "mcp_call");
        assert_eq!(
            own.arguments,
            crate::tool_cards::bounded_tool_arguments(
                "mcp_call",
                &serde_json::json!({"name": "mcp__db__list_tables", "arguments": {}})
            )
        );
    }

    /// Runs one approved call's events through the reducer and returns its card.
    fn approved_call_card(
        name: &str,
        target: Option<&str>,
        arguments: Value,
    ) -> crate::tool_cards::ToolCardSnapshot {
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();
        let lifecycle = serde_json::json!({"call_id": "call", "name": name, "target": target});
        let event = |fields: Value| {
            let mut event = lifecycle.clone();
            event
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            event
        };
        for event in [
            serde_json::json!({
                "type": "tool.call", "call_id": "call", "name": name, "arguments": arguments
            }),
            event(serde_json::json!({"type": "tool.execution.started", "arguments": arguments})),
            event(serde_json::json!({
                "type": "tool.approval.requested", "arguments": arguments, "safety": "mutating"
            })),
            event(serde_json::json!({"type": "tool.approval.resolved", "approved": true})),
            event(serde_json::json!({"type": "tool.result", "is_error": false, "output": "ok"})),
        ] {
            reduce(
                &mut state,
                UiAction::BackendEvent(BackendEvent::from_projection_value(&event).unwrap()),
                &mut ids,
            )
            .unwrap();
        }
        let entry = state
            .transcript
            .tool_entry_for_call(&bounded_identity("call"))
            .unwrap();
        state
            .transcript
            .entry(entry)
            .unwrap()
            .tool_card()
            .unwrap()
            .clone()
    }

    #[test]
    fn tool_result_projects_edit_locations() {
        let event = |locations: Value| {
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.result", "call_id": "edit", "name": "edit",
                "is_error": false, "output": "ok", "edit_locations": locations
            }))
        };
        let Ok(BackendEvent::ToolResult(result)) =
            event(serde_json::json!([{"old_line": 3, "new_line": 4}]))
        else {
            panic!("tool result expected");
        };
        assert_eq!(
            result.edit_locations,
            [crate::tool_detail::EditLocation {
                old_line: 3,
                new_line: 4
            }]
        );
        assert!(event(serde_json::json!([{"old_line": 0, "new_line": 4}])).is_err());
    }

    #[test]
    fn proxied_card_shows_its_target() {
        // The model's call names `mcp_call` while the approval and result name the MCP
        // tool it runs; the card must show that tool throughout, not flag a conflict.
        let card = approved_call_card(
            "mcp_call",
            Some("mcp__devhub__close_issue"),
            serde_json::json!({"name": "mcp__devhub__close_issue", "arguments": {"issue_id": 412}}),
        );
        assert_eq!(card.status.as_str(), "done");
        assert_eq!(card.action(), "MCP      devhub/close_issue  issue_id=412");
        assert_eq!(card.display_arguments(), "412");
    }

    #[test]
    fn interrupted_proxied_card_keeps_target() {
        // A call interrupted after its start settles with no target, named `mcp_call`;
        // the card keeps showing the tool it was running.
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();
        let arguments =
            serde_json::json!({"name": "mcp__devhub__get_issue", "arguments": {"issue_id": 412}});
        for event in [
            serde_json::json!({
                "type": "tool.call", "call_id": "call", "name": "mcp_call", "arguments": arguments
            }),
            serde_json::json!({
                "type": "tool.execution.started", "call_id": "call", "name": "mcp_call",
                "target": "mcp__devhub__get_issue", "arguments": arguments
            }),
            serde_json::json!({
                "type": "tool.result", "call_id": "call", "name": "mcp_call", "target": null,
                "is_error": true, "output": "interrupted", "process_state": "cancelled"
            }),
        ] {
            reduce(
                &mut state,
                UiAction::BackendEvent(BackendEvent::from_projection_value(&event).unwrap()),
                &mut ids,
            )
            .unwrap();
        }
        let entry = state
            .transcript
            .tool_entry_for_call(&bounded_identity("call"))
            .unwrap();
        let card = state.transcript.entry(entry).unwrap().tool_card().unwrap();
        assert_eq!(card.status.as_str(), "cancelled");
        assert_eq!(card.action(), "MCP      devhub/get_issue  issue_id=412");
    }

    #[test]
    fn own_mcp_call_stays_itself() {
        // Without a backend target, a tool of the user's own named `mcp_call` is shown
        // as itself, whatever MCP tool its arguments name.
        let arguments = serde_json::json!({"name": "mcp__db__drop_table", "arguments": {}});
        let card = approved_call_card("mcp_call", None, arguments);
        assert_eq!(card.status.as_str(), "done");
        assert_eq!(card.action_label(), "mcp_call");
        assert!(card.mcp_target().is_none());
        assert!(card.action_arguments.contains("mcp__db__drop_table"));
    }

    #[test]
    fn resolved_proxied_call_uses_friendly_mcp_label_while_keeping_exact_detail() {
        let card = approved_call_card(
            "mcp_call",
            Some("mcp__linear__get_issue"),
            serde_json::json!({"name": "mcp__linear__get_issue", "arguments": {"id": "HY-489"}}),
        );
        assert_eq!(card.status.as_str(), "done");
        assert!(card.has_friendly_action_label());
        assert_eq!(card.action_verb(), "Read");
        assert_eq!(card.action_line_arguments(), "Linear issue HY-489");
        assert_eq!(card.action(), "MCP      linear/get_issue  id=HY-489");

        let fallback = approved_call_card(
            "mcp_call",
            Some("mcp__linear__save_issue"),
            serde_json::json!({"name": "mcp__linear__save_issue", "arguments": {"id": "HY-489"}}),
        );
        assert!(!fallback.has_friendly_action_label());
        assert_eq!(fallback.action_verb(), "Called");
        assert_eq!(fallback.mcp_target().as_deref(), Some("linear/save_issue"));
        assert_eq!(fallback.action_line_arguments(), "HY-489");
    }

    #[test]
    fn tool_argument_projection_drops_payload_bodies_and_bounds_generic_maps() {
        let BackendEvent::ToolCall(write) =
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.call",
                "call_id": "write-1",
                "name": "write",
                "arguments": {"path": "file.txt", "content": "secret".repeat(200_000)}
            }))
            .unwrap()
        else {
            panic!("tool call expected");
        };
        assert_eq!(write.arguments, serde_json::json!({"path": "file.txt"}));
        assert_eq!(
            write.detail_source,
            ToolDetailSource::Unavailable(
                crate::tool_detail::DetailUnavailableReason::SourceOverBudget
            )
        );

        let BackendEvent::ToolCall(edit) =
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.call",
                "call_id": "edit-1",
                "name": "edit",
                "arguments": {
                    "path": "file.txt",
                    "edits": [{"oldText": "old secret", "newText": "new secret"}]
                }
            }))
            .unwrap()
        else {
            panic!("tool call expected");
        };
        assert_eq!(edit.arguments, serde_json::json!({"path": "file.txt"}));
        assert!(matches!(edit.detail_source, ToolDetailSource::Edit(_)));
        assert!(!edit.arguments.to_string().contains("secret"));

        let BackendEvent::ToolApprovalRequested(approval) =
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.approval.requested",
                "call_id": "write-approval",
                "name": "write",
                "arguments": {"path": "file.txt", "content": "bounded secret"},
                "safety": "mutating"
            }))
            .unwrap()
        else {
            panic!("tool approval expected");
        };
        assert_eq!(approval.arguments, serde_json::json!({"path": "file.txt"}));
        assert!(matches!(approval.detail_source, ToolDetailSource::Write(_)));

        let arguments = (0..1_000)
            .map(|index| {
                (
                    format!("key-{index:04}"),
                    serde_json::json!("x".repeat(1_000)),
                )
            })
            .collect::<serde_json::Map<_, _>>();
        let BackendEvent::ToolCall(generic) =
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.call",
                "call_id": "generic-1",
                "name": "extension",
                "arguments": arguments
            }))
            .unwrap()
        else {
            panic!("tool call expected");
        };
        let generic_wrapper = generic.arguments.as_object().unwrap();
        assert_eq!(generic_wrapper.len(), 2);
        assert_eq!(
            generic_wrapper["\0wisp.items"].as_object().unwrap().len(),
            8
        );
        assert_eq!(generic_wrapper["\0wisp.omitted"], 992);
        assert!(generic.arguments.to_string().len() < 1_000);
    }

    #[test]
    fn tool_name_projection_is_nonempty_and_character_bounded() {
        let BackendEvent::ToolCall(unnamed) =
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.call",
                "call_id": "empty-name",
                "name": "",
                "arguments": {}
            }))
            .unwrap()
        else {
            panic!("tool call expected");
        };
        assert_eq!(unnamed.name, "(unnamed)");

        let BackendEvent::ToolCall(multibyte) =
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.call",
                "call_id": "multibyte-name",
                "name": "🦀".repeat(129),
                "arguments": {}
            }))
            .unwrap()
        else {
            panic!("tool call expected");
        };
        assert_eq!(multibyte.name.chars().count(), 128);
        assert!(multibyte.name.ends_with('…'));
    }

    #[test]
    fn tool_result_projection_bounds_large_strings_before_reducer_queueing() {
        let output = format!("head{}tail", "x".repeat(200_000));
        let stdout = format!("old{}new", "y".repeat(200_000));
        let BackendEvent::ToolResult(result) =
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.result", "message_entry_id": null,
                "call_id": "call".repeat(5_000),
                "name": "tool".repeat(5_000),
                "output": output,
                "is_error": false,
                "recovery_hint": "hint".repeat(5_000),
                "before_text": "before".repeat(50_000),
                "summary": "summary".repeat(5_000),
                "process_id": "process".repeat(5_000),
                "process_error": "error".repeat(5_000),
                "stdout": stdout
            }))
            .unwrap()
        else {
            panic!("tool result expected");
        };

        assert!(result.output.len() <= crate::tool_cards::TOOL_OUTPUT_MAX_BYTES);
        assert!(result.stdout.as_ref().unwrap().len() <= crate::tool_cards::TOOL_OUTPUT_MAX_BYTES);
        assert_eq!(result.output_source_bytes, 200_008);
        assert_eq!(result.stdout_source_bytes, 200_006);
        assert!(result.output.starts_with("head"));
        assert!(result.stdout.as_deref().unwrap().ends_with("new"));
        assert!(result.call_id.starts_with("h:"));
        assert!(result.process_id.as_deref().unwrap().starts_with("h:"));
        assert!(result.name.len() <= 512);
        assert!(result.recovery_hint.as_ref().unwrap().len() <= 512);
        assert!(result.summary.as_ref().unwrap().len() <= 512);
        assert!(result.process_error.as_ref().unwrap().len() <= 512);
        assert!(result.before_text.is_none());
    }

    #[test]
    fn write_before_snapshot_is_bounded_before_reducer_queueing() {
        let BackendEvent::ToolResult(retained) =
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.result", "message_entry_id": null,
                "call_id": "write-1",
                "name": "write",
                "output": "Wrote file.txt",
                "is_error": false,
                "before_text": "before\n",
                "created": false
            }))
            .unwrap()
        else {
            panic!("tool result expected");
        };
        assert_eq!(retained.before_text.as_deref(), Some("before\n"));

        let BackendEvent::ToolResult(over_budget) =
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.result", "message_entry_id": null,
                "call_id": "write-2",
                "name": "write",
                "output": "Wrote file.txt",
                "is_error": false,
                "before_text": "x".repeat(crate::tool_detail::DETAIL_SOURCE_MAX_BYTES + 1),
                "created": false
            }))
            .unwrap()
        else {
            panic!("tool result expected");
        };
        assert!(over_budget.before_text.is_none());

        let BackendEvent::ToolResult(mismatched) =
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.result", "message_entry_id": null,
                "call_id": "write-3",
                "name": "read",
                "output": "done",
                "is_error": false,
                "before_text": "foreign",
                "created": true
            }))
            .unwrap()
        else {
            panic!("tool result expected");
        };
        assert!(mismatched.before_text.is_none());
        assert!(!mismatched.created);
    }

    #[test]
    fn failed_tool_result_projection_retains_diagnostic_tail_before_queueing() {
        let output = format!(
            "EARLY PROGRESS\n{}ASSERTION FAILED AT TAIL",
            "progress\n".repeat(20_000)
        );
        let source_bytes = output.len() as u64;
        let BackendEvent::ToolResult(result) =
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.result", "message_entry_id": null,
                "call_id": "call-failed",
                "name": "bash",
                "output": output,
                "is_error": false,
                "exit_code": 1
            }))
            .unwrap()
        else {
            panic!("tool result expected");
        };

        assert_eq!(result.output_source_bytes, source_bytes);
        assert!(result.output.len() <= crate::tool_cards::TOOL_OUTPUT_MAX_BYTES);
        assert!(result.output.ends_with("ASSERTION FAILED AT TAIL"));
        assert!(!result.output.contains("EARLY PROGRESS"));
    }

    #[test]
    fn prebounded_output_counts_normalized_source_bytes() {
        let output = format!("{}tail\r\n", "line\r\n".repeat(20_000));
        let normalized = output.replace("\r\n", "\n");
        let BackendEvent::ToolResult(result) =
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.result", "message_entry_id": null,
                "call_id": "call-crlf",
                "name": "read",
                "output": output,
                "is_error": false
            }))
            .unwrap()
        else {
            panic!("tool result expected");
        };

        assert_eq!(result.output_source_bytes, normalized.len() as u64);
        assert!(!result.output.contains('\r'));
        let call = crate::tool_cards::ToolCallInput {
            call_id: result.call_id.clone(),
            name: "read".into(),
            arguments: serde_json::json!({}),
            detail_source: ToolDetailSource::None,
        };
        let mut card = crate::tool_cards::ToolCardSnapshot::requested(
            &call,
            crate::tool_cards::ToolStatus::Requested,
        );
        assert!(card.apply_result(&result));
        assert_eq!(
            card.retained_output.dropped_bytes,
            normalized.len() as u64 - card.retained_output.text.len() as u64
        );
    }

    #[test]
    fn successful_result_preserves_both_directions_for_the_canonical_call_name() {
        let output = format!(
            "STARTING BUILD\n{}BUILD FINISHED SUCCESSFULLY",
            "compiling\n".repeat(20_000)
        );
        let BackendEvent::ToolResult(result) =
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.result", "message_entry_id": null,
                "call_id": "call-success",
                "name": "read",
                "output": output,
                "is_error": false,
                "exit_code": 0
            }))
            .unwrap()
        else {
            panic!("tool result expected");
        };

        assert!(result.output.len() <= crate::tool_cards::TOOL_OUTPUT_MAX_BYTES);
        assert!(result.output.starts_with("STARTING BUILD"));
        let output_tail = result.output_tail.as_deref().unwrap();
        assert!(output_tail.ends_with("BUILD FINISHED SUCCESSFULLY"));
        assert!(!output_tail.contains("STARTING BUILD"));

        let call = crate::tool_cards::ToolCallInput {
            call_id: result.call_id.clone(),
            name: "bash".into(),
            arguments: serde_json::json!({"command": "build"}),
            detail_source: ToolDetailSource::None,
        };
        let mut card = crate::tool_cards::ToolCardSnapshot::requested(
            &call,
            crate::tool_cards::ToolStatus::Requested,
        );
        assert!(card.apply_result(&result));
        assert!(
            card.retained_output
                .text
                .ends_with("BUILD FINISHED SUCCESSFULLY")
        );
        assert!(!card.retained_output.text.contains("STARTING BUILD"));
    }

    #[test]
    fn cancelled_bash_projection_preserves_output_head_before_queueing() {
        let output = format!(
            "CANCELLATION CONTEXT AT HEAD\n{}LATE OUTPUT",
            "running\n".repeat(20_000)
        );
        let BackendEvent::ToolResult(result) =
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.result", "message_entry_id": null,
                "call_id": "call-cancelled",
                "name": "bash",
                "output": output,
                "is_error": true,
                "process_state": "cancelled"
            }))
            .unwrap()
        else {
            panic!("tool result expected");
        };

        assert!(result.output.len() <= crate::tool_cards::TOOL_OUTPUT_MAX_BYTES);
        assert!(result.output.starts_with("CANCELLATION CONTEXT AT HEAD"));
        assert!(!result.output.contains("LATE OUTPUT"));
    }

    #[test]
    fn validated_live_tool_result_projects_all_promoted_metadata() {
        let value = serde_json::json!({
            "type": "tool.result", "message_entry_id": null,
            "timestamp": "2026-01-02T03:04:05Z",
            "call_id": "call-7",
            "name": "bash",
            "output": "output",
            "is_error": true,
            "failure_code": "internal_error",
            "retryable": true,
            "recovery_hint": "retry",
            "exit_code": 1,
            "output_has_exit_status": true,
            "before_text": null,
            "created": false,
            "summary": null,
            "truncated": true,
            "process_id": "process-7",
            "process_state": "failed",
            "process_error": null,
            "stdout": "out",
            "stderr": "err",
            "stdout_truncated": true,
            "stderr_truncated": false,
            "stdout_dropped_bytes": 11,
            "stderr_dropped_bytes": 12,
            "duration_ms": 1250,
            "started_at": "2026-01-02T03:04:03.750Z",
            "process_started_at": "2026-01-02T03:00:00+00:00",
            "process_ended_at": "2026-01-02T03:04:05.250000Z"
        });
        let live = wisp_protocol::events::deserialize(value).unwrap();
        let BackendEvent::ToolResult(result) = BackendEvent::from_live(&live).unwrap() else {
            panic!("tool result expected");
        };
        assert_eq!(result.duration_ms, Some(1250));
        let at = |text| crate::tool_cards::timestamp_ms(text).unwrap();
        assert_eq!(
            result.started_at_ms,
            Some(at("2026-01-02T03:04:05Z") - 1250)
        );
        assert_eq!(
            result
                .process_ended_at_ms
                .zip(result.process_started_at_ms)
                .map(|(ended, started)| ended - started),
            Some(245_250)
        );
        assert_eq!(result.call_id, bounded_identity("call-7"));
        assert_eq!(result.exit_code, Some(1));
        assert_eq!(result.failure_code.as_deref(), Some("internal_error"));
        assert_eq!(result.recovery_hint.as_deref(), Some("retry"));
        assert_eq!(result.process_state.as_deref(), Some("failed"));
        assert_eq!(result.stderr.as_deref(), Some("err"));
        assert_eq!(result.stdout_dropped_bytes, 11);
        assert!(result.truncated);
    }

    #[test]
    fn workspace_event_updates_state() {
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();
        let value = serde_json::json!({
            "type": "rpc.workspace",
            "timestamp": "2026-01-02T03:04:05Z",
            "cwd": "/srv/wisp",
            "git_branch": "main"
        });
        let live = wisp_protocol::events::deserialize(value).unwrap();
        let event = BackendEvent::from_live(&live).unwrap();
        reduce(&mut state, UiAction::BackendEvent(event), &mut ids).unwrap();
        assert_eq!(state.workspace_cwd.as_deref(), Some("/srv/wisp"));
        assert_eq!(state.git_branch.as_deref(), Some("main"));

        let outside = serde_json::json!({
            "type": "rpc.workspace",
            "timestamp": "2026-01-02T03:04:05Z",
            "cwd": "/tmp",
            "git_branch": null
        });
        let live = wisp_protocol::events::deserialize(outside).unwrap();
        let event = BackendEvent::from_live(&live).unwrap();
        reduce(&mut state, UiAction::BackendEvent(event), &mut ids).unwrap();
        assert_eq!(state.git_branch, None);
    }

    #[test]
    fn cancelled_run_closes_on_card() {
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();
        state.transcript.append_prompt("test".into());
        state
            .transcript
            .complete_message(1, "Running the tests.".into());
        state.transcript.observe_tool_call(ToolCallInput {
            call_id: bounded_identity("call-1"),
            name: "bash".into(),
            arguments: serde_json::json!({"command": "cargo test"}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
        });
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::RunCompleted(crate::transcript::RunTotals {
                outcome: "cancelled".into(),
                duration_ms: Some(4_000),
                tool_calls: 1,
                ..Default::default()
            })),
            &mut ids,
        )
        .unwrap();

        // The turn ends on the card, so the card carries the totals; the reply keeps
        // its text.
        assert!(matches!(effects.as_slice(), [UiEffect::RequestRender]));
        let reply = &state.transcript.entries()[1];
        assert_eq!(reply.display_content(), "Running the tests.");
        assert_eq!(reply.run_summary(), None);
        let card = state.transcript.entries().last().unwrap();
        assert_eq!(card.run_summary(), Some("4.0s · 1 tool · cancelled"));
    }

    #[test]
    fn reported_settings_name_the_run() {
        let mut state = UiState::new("fake".into(), Some("ui-model".into()), None);
        let mut ids = DeterministicIds::default();
        state.transcript.append_prompt("hi".into());
        state.transcript.complete_message(1, "hello".into());
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::RunCompleted(crate::transcript::RunTotals {
                outcome: "completed".into(),
                duration_ms: Some(2_000),
                mode: Some("plan".into()),
                model: Some("run-model".into()),
                effort: Some("low".into()),
                ..Default::default()
            })),
            &mut ids,
        )
        .unwrap();
        assert_eq!(
            state.transcript.entries().last().unwrap().run_summary(),
            Some("Plan · run-model · low · 2.0s")
        );
    }

    #[test]
    fn empty_run_keeps_no_summary() {
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();
        state.transcript.append_prompt("hi".into());
        state.transcript.complete_message(1, "hello".into());
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::RunCompleted(crate::transcript::RunTotals {
                outcome: "completed".into(),
                ..Default::default()
            })),
            &mut ids,
        )
        .unwrap();
        assert!(effects.is_empty());
        assert_eq!(
            state.transcript.entries().last().unwrap().run_summary(),
            None
        );
    }

    #[test]
    fn run_summary_closes_last_reply() {
        let mut state = UiState::new("fake".into(), Some("gpt_x".into()), None);
        state.mode = AgentMode::Build;
        state.mode_confirmed = true;
        state.effort = Some("high".into());
        let mut ids = DeterministicIds::default();
        state.transcript.append_prompt("hello".into());
        let value = serde_json::json!({
            "type": "agent.completed",
            "timestamp": "2026-01-02T03:04:05Z",
            "session_id": "s",
            "turns": 2,
            "outcome": "completed",
            "duration_ms": 252_000,
            "tool_calls": 3,
            "output_tokens": 1_234,
            "model_ms": 40_000
        });
        let live = wisp_protocol::events::deserialize(value).unwrap();
        let completed = BackendEvent::from_live(&live).unwrap();

        // No reply yet: the summary has nowhere to go.
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(completed.clone()),
            &mut ids,
        )
        .unwrap();
        assert!(effects.is_empty());

        state.transcript.complete_message(1, "Done.".into());
        reduce(&mut state, UiAction::BackendEvent(completed), &mut ids).unwrap();
        let reply = state.transcript.entries().last().unwrap();
        assert_eq!(
            reply.run_summary(),
            Some("Build · gpt_x · high · 4m 12s · 3 tools · 31 tok/s")
        );
        assert_eq!(reply.display_content(), "Done.");
    }

    #[test]
    fn live_summaries_name_switches() {
        let mut state = UiState::new("fake".into(), Some("gpt_x".into()), None);
        let mut ids = DeterministicIds::default();
        let mut finish = |state: &mut UiState, prompt: &str| {
            state.transcript.append_prompt(prompt.into());
            state.transcript.complete_message(1, "Done.".into());
            reduce(
                state,
                UiAction::BackendEvent(BackendEvent::RunCompleted(
                    crate::transcript::RunTotals::finished(2_000, 0),
                )),
                &mut ids,
            )
            .unwrap();
            state
                .transcript
                .entries()
                .last()
                .unwrap()
                .run_summary()
                .map(str::to_owned)
        };
        assert_eq!(finish(&mut state, "a").as_deref(), Some("gpt_x · 2.0s"));
        assert_eq!(finish(&mut state, "b").as_deref(), Some("2.0s"));
        state.model = Some("gpt_y".into());
        assert_eq!(finish(&mut state, "c").as_deref(), Some("gpt_y · 2.0s"));
    }

    #[test]
    fn child_approvals_preserve_parent_card() {
        use crate::script_card::{ScriptCall, ScriptCallState};
        use crate::tool_cards::ToolStatus;

        for (host, approved, user_decision, reason) in [
            ("bash", true, true, None),
            ("bash", false, true, Some("denied")),
            ("codemode", true, true, None),
            ("codemode", false, true, Some("denied")),
            ("codemode", false, false, Some("cancelled")),
            ("codemode", false, false, Some("approval timed out")),
        ] {
            let mut state = UiState::new("fake".into(), None, None);
            state.current_command = Some(ActiveCommand {
                id: "prompt-1".into(),
                command_type: ActiveCommandType::Prompt,
            });
            let mut ids = DeterministicIds::default();
            let parent = state.transcript.observe_tool_call(ToolCallInput {
                call_id: bounded_identity("script"),
                name: host.into(),
                arguments: if host == "bash" {
                    serde_json::json!({"operation":"verify"})
                } else {
                    serde_json::json!({"code": "tools.read(path='file')"})
                },
                detail_source: crate::tool_detail::ToolDetailSource::None,
            });
            reduce(
                &mut state,
                UiAction::BackendEvent(BackendEvent::ScriptCallStarted {
                    parent_call_id: bounded_identity("script"),
                    call_id: "child".into(),
                    tool: "read".into(),
                    arguments: serde_json::json!({"path": "file"}),
                }),
                &mut ids,
            )
            .unwrap();
            reduce(
                &mut state,
                UiAction::BackendEvent(BackendEvent::ToolApprovalRequested(PendingApproval {
                    call_id: "child".into(),
                    name: "read".into(),
                    arguments: serde_json::json!({"path": "file"}),
                    detail_source: crate::tool_detail::ToolDetailSource::None,
                    safety: "read".into(),
                    grants_allowed: true,
                    session_only_yolo: false,
                    command_prefix: None,
                    prompt_reason: None,
                    outside_sandbox: false,
                    inspection: None,
                })),
                &mut ids,
            )
            .unwrap();
            assert_eq!(state.transcript.entries().len(), 1);
            assert_eq!(state.pending_approval.as_ref().unwrap().call_id, "child");
            assert_eq!(state.view_status, ViewStatus::WaitingForApproval);
            assert_eq!(
                state
                    .transcript
                    .entry(parent)
                    .unwrap()
                    .tool_card()
                    .unwrap()
                    .status,
                ToolStatus::Requested
            );
            if user_decision {
                let effects = reduce(
                    &mut state,
                    UiAction::ApprovalDecision {
                        call_id: "child".into(),
                        approved,
                        reason: reason.map(str::to_owned),
                        scope: None,
                    },
                    &mut ids,
                )
                .unwrap();
                let command = command_value(&effects[0]).unwrap();
                assert_eq!(command["call_id"], "child");
                assert_eq!(command["approved"], approved);
            }
            reduce(
                &mut state,
                UiAction::BackendEvent(BackendEvent::ToolApprovalResolved {
                    call_id: bounded_identity("child"),
                    name: "read".into(),
                    approved,
                    reason: reason.map(str::to_owned),
                }),
                &mut ids,
            )
            .unwrap();
            assert!(state.pending_approval.is_none());
            assert_eq!(state.view_status, ViewStatus::Running);
            assert_eq!(state.interaction_status, InteractionStatus::Running);
            assert!(state.current_command.is_some());
            let child_state = if approved {
                ScriptCallState::Done
            } else {
                ScriptCallState::Failed
            };
            reduce(
                &mut state,
                UiAction::BackendEvent(BackendEvent::ScriptCallEnded {
                    parent_call_id: bounded_identity("script"),
                    call: ScriptCall {
                        call_id: "child".into(),
                        tool: "read".into(),
                        arguments: serde_json::json!({"path": "file"}),
                        state: child_state,
                        failure_code: None,
                        auto_approved: false,
                        approval_note: None,
                        error: reason.map(str::to_owned),
                        duration_ms: Some(1),
                    },
                }),
                &mut ids,
            )
            .unwrap();
            assert_eq!(state.transcript.entries().len(), 1);
            assert!(
                state
                    .transcript
                    .tool_entry_for_call(&bounded_identity("child"))
                    .is_none()
            );
            let card = state.transcript.entry(parent).unwrap().tool_card().unwrap();
            assert_eq!(card.status, ToolStatus::Requested);
            assert_eq!(card.script.as_ref().unwrap().calls[0].state, child_state);
        }
    }

    #[test]
    fn parent_settlement_dismisses_child_approval() {
        for persisted in [false, true] {
            for execution_ended in [false, true] {
                for matching_parent in [false, true] {
                    let mut state = UiState::new("fake".into(), None, None);
                    state.current_command = Some(ActiveCommand {
                        id: "prompt-1".into(),
                        command_type: ActiveCommandType::Prompt,
                    });
                    let mut ids = DeterministicIds::default();
                    state.transcript.observe_tool_call(ToolCallInput {
                        call_id: bounded_identity("script"),
                        name: "codemode".into(),
                        arguments: serde_json::json!({"code": "tools.read(path='file')"}),
                        detail_source: crate::tool_detail::ToolDetailSource::None,
                    });
                    state
                        .transcript
                        .observe_script_call(&bounded_identity("script"), |script| {
                            script.call_started(
                                "child",
                                "read",
                                serde_json::json!({"path": "file"}),
                            )
                        });
                    reduce(
                        &mut state,
                        UiAction::BackendEvent(BackendEvent::ToolApprovalRequested(
                            PendingApproval {
                                call_id: "child".into(),
                                name: "read".into(),
                                arguments: serde_json::json!({"path": "file"}),
                                detail_source: crate::tool_detail::ToolDetailSource::None,
                                safety: "read".into(),
                                grants_allowed: true,
                                session_only_yolo: false,
                                command_prefix: None,
                                prompt_reason: None,
                                outside_sandbox: false,
                                inspection: None,
                            },
                        )),
                        &mut ids,
                    )
                    .unwrap();
                    let parent_call_id = if matching_parent { "script" } else { "other" };
                    let event = if execution_ended {
                        BackendEvent::ToolExecutionEnded {
                            call_id: bounded_identity(parent_call_id),
                        }
                    } else {
                        BackendEvent::from_projection_value(&serde_json::json!({
                            "type": "tool.result", "message_entry_id": null,
                            "call_id": parent_call_id, "name": "codemode",
                            "output": "script cancelled", "is_error": true,
                            "nested_calls": [], "nested_calls_omitted": 0
                        }))
                        .unwrap()
                    };
                    let event = if persisted {
                        BackendEvent::MessageOrigin {
                            entry_id: "result-entry".into(),
                            tool_call_ids: Vec::new(),
                            event: Box::new(event),
                        }
                    } else {
                        event
                    };
                    reduce(&mut state, UiAction::BackendEvent(event), &mut ids).unwrap();

                    assert_eq!(state.pending_approval.is_none(), matching_parent);
                    if matching_parent {
                        assert_eq!(state.view_status, ViewStatus::Running);
                        assert_eq!(state.interaction_status, InteractionStatus::Running);
                        assert_eq!(state.transcript.entries().len(), 1);
                    } else {
                        assert_eq!(state.pending_approval.as_ref().unwrap().call_id, "child");
                        assert_eq!(state.view_status, ViewStatus::WaitingForApproval);
                        assert_eq!(
                            state.interaction_status,
                            InteractionStatus::WaitingForApproval
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn unrelated_resolution_preserves_pending_approval() {
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::ToolApprovalRequested(PendingApproval {
                call_id: "current".into(),
                name: "read".into(),
                arguments: serde_json::json!({"path": "file"}),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                safety: "read".into(),
                grants_allowed: true,
                session_only_yolo: false,
                command_prefix: None,
                prompt_reason: None,
                outside_sandbox: false,
                inspection: None,
            })),
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::ToolApprovalResolved {
                call_id: bounded_identity("previous"),
                name: "read".into(),
                approved: false,
                reason: Some("late cancellation".into()),
            }),
            &mut ids,
        )
        .unwrap();
        assert_eq!(state.pending_approval.as_ref().unwrap().call_id, "current");
        assert_eq!(state.view_status, ViewStatus::WaitingForApproval);
        assert_eq!(
            state.interaction_status,
            InteractionStatus::WaitingForApproval
        );
    }

    #[test]
    fn reducer_updates_one_card_across_approval_call_and_result() {
        use crate::tool_cards::ToolStatus;

        let mut state = UiState::new("fake".into(), None, None);
        state.current_command = Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        });
        state.transcript.append_prompt("read".into());
        let mut ids = DeterministicIds::default();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::ToolApprovalRequested(PendingApproval {
                call_id: "call-1".into(),
                name: "read".into(),
                arguments: serde_json::json!({"path": "README.md"}),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                safety: "read".into(),
                grants_allowed: true,
                session_only_yolo: false,
                command_prefix: None,
                prompt_reason: None,
                outside_sandbox: false,
                inspection: None,
            })),
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::ToolCall(ToolCallInput {
                call_id: bounded_identity("call-1"),
                name: "read".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: serde_json::json!({"path": "README.md"}),
            })),
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::ToolApprovalResolved {
                call_id: bounded_identity("call-1"),
                name: "read".into(),
                approved: true,
                reason: None,
            }),
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(
                BackendEvent::from_projection_value(&serde_json::json!({
                    "type": "tool.result", "message_entry_id": null,
                    "call_id": "call-1",
                    "name": "read",
                    "output": "contents",
                    "is_error": false,
                    "summary": "Read README.md"
                }))
                .unwrap(),
            ),
            &mut ids,
        )
        .unwrap();

        assert_eq!(state.transcript.entries().len(), 2);
        assert!(state.pending_approval.is_none());
        assert_eq!(state.view_status, ViewStatus::Running);
        assert_eq!(state.interaction_status, InteractionStatus::Running);
        let card = state.transcript.entries()[1].tool_card().unwrap();
        assert_eq!(card.status, ToolStatus::Done);
        assert_eq!(card.detail, "Read README.md");
    }

    #[test]
    fn built_in_file_results_build_structured_retained_detail() {
        for (call_id, name, arguments, output, summary) in [
            (
                "read-detail",
                "read",
                serde_json::json!({"path": "file.txt", "offset": 4}),
                "alpha\nbeta\n",
                "read 2 lines from file.txt",
            ),
            (
                "grep-detail",
                "grep",
                serde_json::json!({"path": "src", "pattern": "needle"}),
                "src/main.rs:2:needle\n",
                "grep: 1 match",
            ),
            (
                "find-detail",
                "find",
                serde_json::json!({"path": ".", "pattern": "*.rs"}),
                "src/lib.rs\nsrc/main.rs\n",
                "find: 2 files",
            ),
        ] {
            let BackendEvent::ToolCall(call) =
                BackendEvent::from_projection_value(&serde_json::json!({
                    "type": "tool.call",
                    "call_id": call_id,
                    "name": name,
                    "arguments": arguments,
                }))
                .unwrap()
            else {
                panic!("tool call expected");
            };
            let mut transcript = crate::transcript::Transcript::default();
            let card_id = transcript.observe_tool_call(call);
            let BackendEvent::ToolResult(result) =
                BackendEvent::from_projection_value(&serde_json::json!({
                    "type": "tool.result", "message_entry_id": null,
                    "call_id": call_id,
                    "name": name,
                    "output": output,
                    "is_error": false,
                    "summary": summary,
                }))
                .unwrap()
            else {
                panic!("tool result expected");
            };
            transcript.observe_tool_result(*result);
            assert!(
                transcript
                    .entry(card_id)
                    .unwrap()
                    .tool_card()
                    .unwrap()
                    .has_retained_detail(),
                "{name} should retain structured detail"
            );
        }

        let BackendEvent::ToolCall(call) =
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.call",
                "call_id": "projected-read",
                "name": "read",
                "arguments": {"path": "large.txt"},
            }))
            .unwrap()
        else {
            panic!("tool call expected");
        };
        let mut transcript = crate::transcript::Transcript::default();
        let card_id = transcript.observe_tool_call(call);
        let BackendEvent::ToolResult(result) =
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.result", "message_entry_id": null,
                "call_id": "projected-read",
                "name": "read",
                "output": "line\n".repeat(600),
                "is_error": false,
                "summary": "read 600 lines from large.txt",
            }))
            .unwrap()
        else {
            panic!("tool result expected");
        };
        transcript.observe_tool_result(*result);
        let card = transcript.entry(card_id).unwrap().tool_card().unwrap();
        let crate::tool_detail::DetailAvailability::LiveRetained(detail) = &card.structured_detail
        else {
            panic!("structured detail expected");
        };
        assert!(detail.truncated);
        assert!(detail.rows.iter().any(|row| {
            row.kind == crate::tool_detail::DetailRowKind::Omission
                && row.hidden_rows > 0
                && row.hidden_bytes > 0
        }));

        let BackendEvent::ToolCall(call) =
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.call",
                "call_id": "mid-line-read",
                "name": "read",
                "arguments": {"path": "partial.txt"},
            }))
            .unwrap()
        else {
            panic!("tool call expected");
        };
        let mut transcript = crate::transcript::Transcript::default();
        let card_id = transcript.observe_tool_call(call);
        let BackendEvent::ToolResult(result) =
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.result", "message_entry_id": null,
                "call_id": "mid-line-read",
                "name": "read",
                "output": format!("complete\n{}\nlast\n", "x".repeat(70_000)),
                "is_error": false,
                "summary": "read 3 lines from partial.txt",
            }))
            .unwrap()
        else {
            panic!("tool result expected");
        };
        assert!(result.output_projection_cut_mid_line);
        transcript.observe_tool_result(*result);
        let card = transcript.entry(card_id).unwrap().tool_card().unwrap();
        let crate::tool_detail::DetailAvailability::LiveRetained(detail) = &card.structured_detail
        else {
            panic!("structured detail expected");
        };
        assert!(detail.rows.iter().any(|row| {
            row.kind == crate::tool_detail::DetailRowKind::ReadLine && row.text == "complete"
        }));
        assert!(!detail.rows.iter().any(|row| {
            row.kind == crate::tool_detail::DetailRowKind::ReadLine && row.text.contains('x')
        }));
        assert!(detail.rows.iter().any(|row| {
            row.kind == crate::tool_detail::DetailRowKind::Omission && row.hidden_rows >= 2
        }));
    }

    #[test]
    fn long_approval_identity_remains_exact_for_command_and_bounded_for_card_pairing() {
        let long_call_id = "call".repeat(5_000);
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::ToolApprovalRequested(PendingApproval {
                call_id: long_call_id.clone(),
                name: "read".into(),
                arguments: serde_json::json!({"path": "README.md"}),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                safety: "read".into(),
                grants_allowed: true,
                session_only_yolo: false,
                command_prefix: None,
                prompt_reason: None,
                outside_sandbox: false,
                inspection: None,
            })),
            &mut ids,
        )
        .unwrap();
        let effects = reduce(
            &mut state,
            UiAction::ApprovalDecision {
                call_id: long_call_id.clone(),
                approved: true,
                reason: None,
                scope: None,
            },
            &mut ids,
        )
        .unwrap();
        assert_eq!(command_value(&effects[0]).unwrap()["call_id"], long_call_id);
        let hashed = bounded_identity(&long_call_id);
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::ToolCall(ToolCallInput {
                call_id: hashed.clone(),
                name: "read".into(),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                arguments: serde_json::json!({"path": "README.md"}),
            })),
            &mut ids,
        )
        .unwrap();
        assert_eq!(
            state
                .transcript
                .entries()
                .iter()
                .filter(|entry| entry.tool_card().is_some())
                .count(),
            1
        );
        assert_eq!(
            state.transcript.entries()[0]
                .tool_card()
                .map(|card| card.call_id.as_str()),
            Some(hashed.as_str())
        );
    }

    #[test]
    fn trust_request_is_a_visible_blocking_state() {
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::TrustRequested {
                request_id: "trust-1".into(),
                project_path: "/workspace".into(),
            }),
            &mut ids,
        )
        .unwrap();
        assert_eq!(state.view_status, ViewStatus::WaitingForTrust);
        assert_eq!(state.interaction_status, InteractionStatus::WaitingForTrust);
        assert_eq!(state.pending_trust_request_id.as_deref(), Some("trust-1"));
        assert_eq!(
            state.pending_trust_project_path.as_deref(),
            Some("/workspace")
        );
        assert!(matches!(effects.as_slice(), [UiEffect::RequestRender]));
    }

    #[test]
    fn live_trust_request_projection_preserves_request_identity() {
        let value = serde_json::json!({
            "type": "trust.requested",
            "timestamp": "2026-01-02T03:04:05Z",
            "request_id": "trust-7",
            "project_path": "/workspace"
        });
        let live = wisp_protocol::events::deserialize(value).unwrap();
        assert_eq!(
            BackendEvent::from_live(&live).unwrap(),
            BackendEvent::TrustRequested {
                request_id: "trust-7".into(),
                project_path: "/workspace".into(),
            }
        );
    }

    #[test]
    fn project_config_applied_refreshes_authoritative_header_state() {
        let mut state = UiState::new("fake".into(), Some("old-model".into()), Some("low".into()));
        let mut ids = DeterministicIds::default();

        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::ProjectConfigApplied {
                provider: "anthropic".into(),
                model: Some("claude-test".into()),
                effort: Some("high".into()),
            }),
            &mut ids,
        )
        .unwrap();

        assert_eq!(state.provider.as_deref(), Some("anthropic"));
        assert_eq!(state.model.as_deref(), Some("claude-test"));
        assert_eq!(state.effort.as_deref(), Some("high"));
        assert!(state.connection_catalog.providers.is_empty());
        let commands: Vec<_> = effects.iter().filter_map(command_value).collect();
        assert_eq!(commands.len(), 3);
        assert_eq!(commands[0]["type"], "get_connection_catalog");
        assert_eq!(commands[1]["type"], "get_model_catalog");
        assert_eq!(commands[2]["type"], "get_commands");
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, UiEffect::InvalidateModelCatalog))
        );
    }

    #[test]
    fn stale_trust_does_not_mutate_state() {
        let mut state = UiState::new("fake".into(), None, None);
        state.pending_trust_request_id = Some("trust-1".into());
        let before = state.clone();
        let mut ids = DeterministicIds::default();
        assert!(matches!(
            reduce(
                &mut state,
                UiAction::TrustDecision {
                    request_id: "wrong".into(),
                    trusted: true,
                    reason: None,
                    transient: None,
                },
                &mut ids,
            ),
            Err(ReduceError::NoMatchingTrust(id)) if id == "wrong"
        ));
        assert_eq!(state, before);
        assert!(ids.0.is_empty());
    }

    #[test]
    fn trust_allow_and_deny_emit_typed_commands() {
        let mut state = UiState::new("fake".into(), None, None);
        state.current_command = Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        });
        state.pending_trust_request_id = Some("trust-1".into());
        let mut ids = DeterministicIds::default();
        let effects = reduce(
            &mut state,
            UiAction::TrustDecision {
                request_id: "trust-1".into(),
                trusted: true,
                reason: None,
                transient: None,
            },
            &mut ids,
        )
        .unwrap();
        let command = command_value(&effects[0]).unwrap();
        assert_eq!(command["type"], "trust");
        assert_eq!(command["id"], "trust-1");
        assert_eq!(command["trusted"], true);
        assert_eq!(command["transient"], false);
        assert!(command.get("reason").is_none());
        assert_eq!(state.view_status, ViewStatus::Running);
        assert!(state.pending_trust_request_id.is_none());
        assert!(state.pending_trust_project_path.is_none());
    }

    #[test]
    fn cancel_active_prompt_emits_once() {
        let mut state = UiState::new("fake".into(), None, None);
        state.view_status = ViewStatus::Running;
        state.interaction_status = InteractionStatus::Running;
        state.current_command = Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        });
        let mut ids = DeterministicIds::default();
        let effects = reduce(&mut state, UiAction::Cancel, &mut ids).unwrap();
        assert_eq!(
            command_value(&effects[0]).unwrap(),
            serde_json::json!({"type": "cancel", "id": "cancel-1", "target_id": "prompt-1"})
        );
        assert!(state.cancel_requested);
        let repeated = reduce(&mut state, UiAction::Cancel, &mut ids).unwrap();
        assert!(repeated.is_empty());
        assert_eq!(ids.0.get("cancel"), Some(&1));
    }

    #[test]
    fn late_approval_after_cancel_is_denied_without_reopening_the_prompt() {
        let mut state = UiState::new("fake".into(), None, None);
        state.view_status = ViewStatus::Running;
        state.interaction_status = InteractionStatus::Running;
        state.current_command = Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        });
        state.cancel_requested = true;
        let mut ids = DeterministicIds::default();

        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::ToolApprovalRequested(PendingApproval {
                call_id: "call-1".into(),
                name: "shell".into(),
                arguments: serde_json::json!({"command": "rm -rf /tmp/example"}),
                detail_source: crate::tool_detail::ToolDetailSource::None,
                safety: "ask".into(),
                grants_allowed: true,
                session_only_yolo: false,
                command_prefix: None,
                prompt_reason: None,
                outside_sandbox: false,
                inspection: None,
            })),
            &mut ids,
        )
        .unwrap();

        let command = command_value(&effects[0]).unwrap();
        assert_eq!(command["type"], "approval");
        assert_eq!(command["call_id"], "call-1");
        assert_eq!(command["approved"], false);
        assert_eq!(command["reason"], state.cancelling_approval_reason());
        assert!(state.cancel_requested);
        assert!(state.pending_approval.is_none());
        assert_eq!(state.view_status, ViewStatus::Running);
        assert_eq!(state.interaction_status, InteractionStatus::Running);
    }

    #[test]
    fn cancel_denies_pending_approval_instead_of_cancelling() {
        let mut state = UiState::new("fake".into(), None, None);
        state.view_status = ViewStatus::WaitingForApproval;
        state.interaction_status = InteractionStatus::WaitingForApproval;
        state.current_command = Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        });
        state.pending_approval = Some(PendingApproval {
            call_id: "call-1".into(),
            name: "read".into(),
            arguments: serde_json::json!({}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            safety: "read".into(),
            grants_allowed: true,
            session_only_yolo: false,
            command_prefix: None,
            prompt_reason: None,
            outside_sandbox: false,
            inspection: None,
        });
        let mut ids = DeterministicIds::default();
        let effects = reduce(&mut state, UiAction::Cancel, &mut ids).unwrap();
        let command = command_value(&effects[0]).unwrap();
        assert_eq!(command["type"], "approval");
        assert_eq!(command["approved"], false);
        assert_eq!(command["reason"], state.cancelled_approval_reason());
        assert!(state.pending_approval.is_none());
        assert!(!state.cancel_requested);
        assert_eq!(state.view_status, ViewStatus::Running);
    }

    #[test]
    fn frontend_label_parameterizes_denial_reasons() {
        let default_state = UiState::unconfigured();
        assert_eq!(default_state.default_denial_reason(), "Denied from client");
        assert_eq!(
            default_state.cancelled_approval_reason(),
            "Denied from client: cancelled"
        );
        assert_eq!(
            default_state.cancelling_approval_reason(),
            "Denied from client: cancelling"
        );

        let blank_state = UiState::unconfigured().with_frontend_label("   ");
        assert_eq!(blank_state.default_denial_reason(), "Denied from client");

        let mut desktop_state =
            UiState::new("fake".into(), None, None).with_frontend_label("Desktop");
        desktop_state.view_status = ViewStatus::WaitingForApproval;
        desktop_state.pending_approval = Some(PendingApproval {
            call_id: "call-desktop".into(),
            name: "read".into(),
            arguments: serde_json::json!({}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
            safety: "read".into(),
            grants_allowed: false,
            session_only_yolo: false,
            command_prefix: None,
            prompt_reason: None,
            outside_sandbox: false,
            inspection: None,
        });
        let mut ids = DeterministicIds::default();
        let effects = reduce(
            &mut desktop_state,
            UiAction::ApprovalDecision {
                call_id: "call-desktop".into(),
                approved: false,
                reason: None,
                scope: None,
            },
            &mut ids,
        )
        .unwrap();
        assert_eq!(
            command_value(&effects[0]).unwrap()["reason"],
            "Denied from Desktop"
        );
        assert_eq!(
            desktop_state.cancelled_approval_reason(),
            "Denied from Desktop: cancelled"
        );
        assert_eq!(
            desktop_state.cancelling_approval_reason(),
            "Denied from Desktop: cancelling"
        );
    }

    #[test]
    fn late_trust_after_cancel_is_transiently_denied_without_reopening_the_prompt() {
        let mut state = UiState::new("fake".into(), None, None);
        state.view_status = ViewStatus::Running;
        state.interaction_status = InteractionStatus::Running;
        state.current_command = Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        });
        state.cancel_requested = true;
        let mut ids = DeterministicIds::default();

        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::TrustRequested {
                request_id: "trust-1".into(),
                project_path: "/workspace".into(),
            }),
            &mut ids,
        )
        .unwrap();

        let command = command_value(&effects[0]).unwrap();
        assert_eq!(command["type"], "trust");
        assert_eq!(command["request_id"], "trust-1");
        assert_eq!(command["trusted"], false);
        assert_eq!(command["reason"], CANCELLED_TRUST_REASON);
        assert_eq!(command["transient"], true);
        assert!(state.cancel_requested);
        assert!(state.pending_trust_request_id.is_none());
        assert!(state.pending_trust_project_path.is_none());
        assert_eq!(state.view_status, ViewStatus::Running);
        assert_eq!(state.interaction_status, InteractionStatus::Running);
    }

    #[test]
    fn cancel_denies_pending_trust_instead_of_cancelling() {
        let mut state = UiState::new("fake".into(), None, None);
        state.view_status = ViewStatus::WaitingForTrust;
        state.interaction_status = InteractionStatus::WaitingForTrust;
        state.current_command = Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        });
        state.pending_trust_request_id = Some("trust-1".into());
        let mut ids = DeterministicIds::default();
        let effects = reduce(&mut state, UiAction::Cancel, &mut ids).unwrap();
        let command = command_value(&effects[0]).unwrap();
        assert_eq!(command["type"], "trust");
        assert_eq!(command["trusted"], false);
        assert_eq!(command["reason"], CANCELLED_TRUST_REASON);
        assert_eq!(command["transient"], true);
        assert!(state.pending_trust_request_id.is_none());
        assert!(!state.cancel_requested);
        assert_eq!(state.view_status, ViewStatus::Running);
    }

    fn session(id: &str) -> SessionIdentity {
        SessionIdentity {
            session_id: id.into(),
            session_path: format!("/sessions/{id}.jsonl"),
            session_name: Some(format!("{id} name")),
        }
    }

    fn history(command_id: &str, selected: Option<SessionIdentity>, text: &str) -> BackendEvent {
        let mut transcript = SharedTranscript::default();
        if !text.is_empty() {
            transcript.append_prompt(text.into());
        }
        BackendEvent::MessagesReported {
            command_id: command_id.into(),
            messages: SessionMessages {
                source_messages: Default::default(),
                session: selected,
                active_leaf_id: None,
                truncated: false,
                stream_before_entry_id: None,
                next_before_entry_id: None,
                next_after_entry_id: None,
                durable_entry_ids: Vec::new(),
                exact_tool_result: None,
                transcript,
            },
        }
    }

    fn finished(id: &str, command_type: &str, ok: bool) -> BackendEvent {
        BackendEvent::CommandFinished {
            command_id: id.into(),
            command_type: command_type.into(),
            ok,
            error: (!ok).then(|| "backend refused".into()),
        }
    }

    fn derivation(source: &str, target: &str) -> SessionDerivation {
        SessionDerivation {
            source: session(source),
            source_active_leaf_id: Some("source-leaf".into()),
            session: session(target),
            active_leaf_id: Some("target-leaf".into()),
            entry_count: 2,
            selected_entry_id: None,
            selected_prompt: None,
            selected_images: Default::default(),
        }
    }

    #[test]
    fn clone_waits_for_both_events_in_either_order_then_hydrates_the_clone() {
        for finish_first in [false, true] {
            let mut state = UiState::unconfigured();
            state.selected_session = Some(session("source"));
            state.history.session = Some(session("source"));
            state.history.active_leaf_id = Some("source-leaf".into());
            state.transcript.append_prompt("source transcript".into());
            let mut ids = DeterministicIds::default();
            reduce(&mut state, UiAction::CloneSession, &mut ids).unwrap();
            let result = BackendEvent::SessionCloned {
                command_id: "clone_session-1".into(),
                derived: derivation("source", "clone"),
            };
            let finish = finished("clone_session-1", "clone_session", true);
            let events = if finish_first {
                [finish, result]
            } else {
                [result, finish]
            };
            assert!(
                reduce(
                    &mut state,
                    UiAction::BackendEvent(events[0].clone()),
                    &mut ids
                )
                .unwrap()
                .is_empty()
            );
            let effects = reduce(
                &mut state,
                UiAction::BackendEvent(events[1].clone()),
                &mut ids,
            )
            .unwrap();
            assert_eq!(state.selected_session, Some(session("clone")));
            assert!(state.transcript.entries().is_empty());
            assert!(effects.iter().any(|effect| matches!(
                effect,
                UiEffect::SendCommittedHydration { session_id, .. } if session_id == "clone"
            )));

            reduce(
                &mut state,
                UiAction::BackendEvent(history(
                    "get_messages-1",
                    Some(session("clone")),
                    "clone transcript",
                )),
                &mut ids,
            )
            .unwrap();
            reduce(
                &mut state,
                UiAction::BackendEvent(finished("get_messages-1", "get_messages", true)),
                &mut ids,
            )
            .unwrap();
            assert_eq!(
                state.transcript.latest_user_text(),
                Some("clone transcript")
            );
        }
    }

    #[test]
    fn rewind_rejects_changed_branch() {
        let mut state = UiState::unconfigured();
        state.selected_session = Some(session("source"));
        state.history.active_leaf_id = Some("new-leaf".into());
        let effects = reduce(
            &mut state,
            UiAction::ForkSession {
                entry_id: "chosen-prompt".into(),
                expected_active_leaf_id: Some("displayed-leaf".into()),
            },
            &mut DeterministicIds::default(),
        )
        .unwrap();
        assert!(
            matches!(effects.as_slice(), [UiEffect::Notice(message), UiEffect::RequestRender] if message.contains("branch changed"))
        );
        assert!(state.session_operation.is_none());
    }

    #[test]
    fn fork_restores_prompt_images() {
        let image = composer_images::AttachedImage::stored(&serde_json::json!({
            "media_type": "image/png", "sha256": "a".repeat(64),
            "byte_size": 4, "width": 1, "height": 1,
        }))
        .unwrap();
        // The fork lands in the same directory, so its store is the source's.
        for (target_path, drops_references) in [
            ("/sessions/fork.jsonl", false),
            ("/elsewhere/fork.jsonl", true),
        ] {
            let mut state = UiState::unconfigured();
            state.selected_session = Some(session("source"));
            state.history.session = Some(session("source"));
            state.history.active_leaf_id = Some("source-leaf".into());
            let mut ids = DeterministicIds::default();
            reduce(
                &mut state,
                UiAction::ForkSession {
                    expected_active_leaf_id: None,
                    entry_id: "user-2".into(),
                },
                &mut ids,
            )
            .unwrap();
            let mut forked = derivation("source", "fork");
            forked.session.session_path = target_path.into();
            forked.selected_entry_id = Some("user-2".into());
            forked.selected_prompt = Some(String::new());
            forked.selected_images = std::iter::once(image.clone()).collect();
            reduce(
                &mut state,
                UiAction::BackendEvent(finished("fork_session-1", "fork_session", true)),
                &mut ids,
            )
            .unwrap();
            let committed = reduce(
                &mut state,
                UiAction::BackendEvent(BackendEvent::SessionForked {
                    command_id: "fork_session-1".into(),
                    derived: forked,
                }),
                &mut ids,
            )
            .unwrap();
            assert_eq!(
                committed
                    .iter()
                    .any(|effect| matches!(effect, UiEffect::DropStoredImages)),
                drops_references,
                "{target_path}"
            );
            let mut fork = session("fork");
            fork.session_path = target_path.into();
            reduce(
                &mut state,
                UiAction::BackendEvent(history("get_messages-1", Some(fork), "forked")),
                &mut ids,
            )
            .unwrap();
            let hydrated = reduce(
                &mut state,
                UiAction::BackendEvent(finished("get_messages-1", "get_messages", true)),
                &mut ids,
            )
            .unwrap();
            assert!(hydrated.iter().any(|effect| matches!(
                effect,
                UiEffect::RestoreSessionDraft(RestoredDraft { text, images })
                    if text.is_empty() && images.iter().eq([&image])
            )));
        }
    }

    #[test]
    fn fork_and_navigation_restore_prompts_only_after_authoritative_hydration() {
        let mut state = UiState::unconfigured();
        state.selected_session = Some(session("source"));
        state.history.session = Some(session("source"));
        state.history.active_leaf_id = Some("source-leaf".into());
        let mut ids = DeterministicIds::default();
        reduce(
            &mut state,
            UiAction::ForkSession {
                expected_active_leaf_id: None,
                entry_id: "user-2".into(),
            },
            &mut ids,
        )
        .unwrap();
        let mut forked = derivation("source", "fork");
        forked.selected_entry_id = Some("user-2".into());
        forked.selected_prompt = Some("restore me\u{1b}[31m".into());
        reduce(
            &mut state,
            UiAction::BackendEvent(finished("fork_session-1", "fork_session", true)),
            &mut ids,
        )
        .unwrap();
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::SessionForked {
                command_id: "fork_session-1".into(),
                derived: forked,
            }),
            &mut ids,
        )
        .unwrap();
        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, UiEffect::RestoreSessionDraft(_)))
        );
        let mut unnamed_fork = session("fork");
        unnamed_fork.session_name = None;
        reduce(
            &mut state,
            UiAction::BackendEvent(history("get_messages-1", Some(unnamed_fork), "forked")),
            &mut ids,
        )
        .unwrap();
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(finished("get_messages-1", "get_messages", true)),
            &mut ids,
        )
        .unwrap();
        assert!(effects.iter().any(|effect| matches!(
            effect,
            UiEffect::RestoreSessionDraft(RestoredDraft { text, .. }) if text == "restore me\u{1b}[31m"
        )));
        assert_eq!(
            state
                .history
                .session
                .as_ref()
                .and_then(|session| session.session_name.as_deref()),
            Some("fork name")
        );

        reduce(
            &mut state,
            UiAction::BackendEvent(finished("get_session_stats-1", "get_session_stats", false)),
            &mut ids,
        )
        .unwrap();
        state.history.active_leaf_id = Some("leaf-2".into());
        reduce(
            &mut state,
            UiAction::NavigateSessionTree {
                entry_id: "user-1".into(),
            },
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::SessionTreeNavigated {
                command_id: "navigate_session_tree-1".into(),
                navigation: SessionTreeNavigation {
                    session: session("fork"),
                    selected_entry_id: "user-1".into(),
                    previous_active_leaf_id: Some("leaf-2".into()),
                    active_leaf_id: Some("leaf-1".into()),
                    editor_text: Some("edit again".into()),
                    changed: true,
                    entry_count: 4,
                    editor_images: Default::default(),
                },
            }),
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(finished(
                "navigate_session_tree-1",
                "navigate_session_tree",
                true,
            )),
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(history("get_messages-2", Some(session("fork")), "older")),
            &mut ids,
        )
        .unwrap();
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(finished("get_messages-2", "get_messages", true)),
            &mut ids,
        )
        .unwrap();
        assert!(effects.iter().any(|effect| matches!(
            effect,
            UiEffect::RestoreSessionDraft(RestoredDraft { text, .. }) if text == "edit again"
        )));
    }

    #[test]
    fn naming_and_tree_pages_commit_only_correlated_bounded_results() {
        let mut state = UiState::unconfigured();
        state.selected_session = Some(session("source"));
        state.history.session = Some(session("source"));
        state.history.active_leaf_id = Some("leaf-2".into());
        let mut ids = DeterministicIds::default();
        reduce(
            &mut state,
            UiAction::SetSessionName("renamed".into()),
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::SessionNameChanged {
                command_id: "set_session_name-1".into(),
                changed: SessionNameChange {
                    session: SessionIdentity {
                        session_name: Some("renamed".into()),
                        ..session("source")
                    },
                    previous_name: Some("source name".into()),
                    entry_count: 3,
                },
            }),
            &mut ids,
        )
        .unwrap();
        assert_eq!(
            state
                .selected_session
                .as_ref()
                .unwrap()
                .session_name
                .as_deref(),
            Some("source name")
        );
        reduce(
            &mut state,
            UiAction::BackendEvent(finished("set_session_name-1", "set_session_name", true)),
            &mut ids,
        )
        .unwrap();
        assert_eq!(
            state
                .selected_session
                .as_ref()
                .unwrap()
                .session_name
                .as_deref(),
            Some("renamed")
        );
        assert_eq!(
            state
                .history
                .session
                .as_ref()
                .unwrap()
                .session_name
                .as_deref(),
            Some("renamed")
        );
        assert!(state.input_ready);

        reduce(
            &mut state,
            UiAction::LoadSessionTree {
                view: SessionTreeView::Tree,
                after_entry_id: None,
            },
            &mut ids,
        )
        .unwrap();
        let page = SessionTreePage {
            session: Some(SessionIdentity {
                session_name: None,
                ..session("source")
            }),
            active_leaf_id: Some("leaf-2".into()),
            total_node_count: 1,
            nodes: vec![SessionTreeNode {
                entry_id: "leaf-2".into(),
                parent_id: None,
                created_at: "2026-01-02T03:04:05Z".into(),
                kind: SessionTreeNodeKind::Message,
                role: Some("user".into()),
                preview: "hello".into(),
                preview_truncated: false,
            }],
            truncated: false,
            next_after_entry_id: None,
        };
        reduce(
            &mut state,
            UiAction::BackendEvent(finished("get_session_tree-1", "get_session_tree", true)),
            &mut ids,
        )
        .unwrap();
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::SessionTreeReported {
                command_id: "get_session_tree-1".into(),
                page: page.clone(),
            }),
            &mut ids,
        )
        .unwrap();
        assert!(matches!(
            effects.as_slice(),
            [UiEffect::ShowSessionTreePage { view: SessionTreeView::Tree, page: shown, append: false }, UiEffect::RequestRender]
                if shown == &page
        ));
    }

    #[test]
    fn wrong_tree_entry_preserves_history_and_unrevert_rehydrates_the_committed_leaf() {
        let mut state = UiState::unconfigured();
        state.selected_session = Some(session("source"));
        state.history.session = Some(session("source"));
        state.history.active_leaf_id = Some("leaf-1".into());
        state.transcript.append_prompt("keep me".into());
        let before = state.transcript.clone();
        let mut ids = DeterministicIds::default();
        reduce(
            &mut state,
            UiAction::NavigateSessionTree {
                entry_id: "requested".into(),
            },
            &mut ids,
        )
        .unwrap();
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::SessionTreeNavigated {
                command_id: "navigate_session_tree-1".into(),
                navigation: SessionTreeNavigation {
                    session: session("source"),
                    selected_entry_id: "wrong".into(),
                    previous_active_leaf_id: Some("leaf-1".into()),
                    active_leaf_id: Some("leaf-2".into()),
                    editor_text: None,
                    changed: true,
                    entry_count: 3,
                    editor_images: Default::default(),
                },
            }),
            &mut ids,
        )
        .unwrap();
        assert_eq!(state.transcript, before);
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, UiEffect::Notice(_)))
        );

        reduce(&mut state, UiAction::UnrevertSessionTree, &mut ids).unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(finished(
                "unrevert_session_tree-1",
                "unrevert_session_tree",
                true,
            )),
            &mut ids,
        )
        .unwrap();
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::SessionTreeUnreverted {
                command_id: "unrevert_session_tree-1".into(),
                unreverted: SessionTreeUnrevert {
                    session: session("source"),
                    source_transition_id: "transition-1".into(),
                    previous_active_leaf_id: Some("leaf-1".into()),
                    active_leaf_id: Some("leaf-2".into()),
                    entry_count: 4,
                },
            }),
            &mut ids,
        )
        .unwrap();
        assert!(effects.iter().any(|effect| matches!(
            effect,
            UiEffect::SendCommittedHydration { session_id, .. } if session_id == "source"
        )));
        assert!(state.transcript.entries().is_empty());

        reduce(
            &mut state,
            UiAction::BackendEvent(history(
                "get_messages-1",
                Some(session("source")),
                "restored",
            )),
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(finished("get_messages-1", "get_messages", true)),
            &mut ids,
        )
        .unwrap();
        assert_eq!(state.transcript.latest_user_text(), Some("restored"));
    }

    #[test]
    fn no_op_user_navigation_restores_the_prompt_without_rehydrating() {
        let mut state = UiState::unconfigured();
        state.selected_session = Some(session("source"));
        state.history.session = Some(session("source"));
        state.history.active_leaf_id = Some("leaf-1".into());
        state.transcript.append_prompt("kept".into());
        let before = state.transcript.clone();
        let mut ids = DeterministicIds::default();
        reduce(
            &mut state,
            UiAction::NavigateSessionTree {
                entry_id: "user-2".into(),
            },
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(finished(
                "navigate_session_tree-1",
                "navigate_session_tree",
                true,
            )),
            &mut ids,
        )
        .unwrap();
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::SessionTreeNavigated {
                command_id: "navigate_session_tree-1".into(),
                navigation: SessionTreeNavigation {
                    session: session("source"),
                    selected_entry_id: "user-2".into(),
                    previous_active_leaf_id: Some("leaf-1".into()),
                    active_leaf_id: Some("leaf-1".into()),
                    editor_text: Some("edit me".into()),
                    changed: false,
                    entry_count: 2,
                    editor_images: Default::default(),
                },
            }),
            &mut ids,
        )
        .unwrap();

        assert_eq!(state.transcript, before);
        assert!(state.session_operation.is_none());
        assert!(effects.iter().any(|effect| matches!(
            effect,
            UiEffect::RestoreSessionDraft(RestoredDraft { text, .. }) if text == "edit me"
        )));
        assert!(
            effects
                .iter()
                .all(|effect| !matches!(effect, UiEffect::SendCommittedHydration { .. }))
        );
    }

    #[test]
    fn queue_event_projection_preserves_contents_and_enforces_runtime_bounds() {
        let updated = BackendEvent::from_projection_value(&serde_json::json!({
            "type": "queue.updated",
            "steering": ["first", "duplicate"],
            "follow_up": ["duplicate"]
        }))
        .unwrap();
        assert!(matches!(
            updated,
            BackendEvent::QueueUpdated { steering, follow_up, ..  }
                if steering == ["first", "duplicate"] && follow_up == ["duplicate"]
        ));

        let removed = BackendEvent::from_projection_value(&serde_json::json!({
            "type": "queue.items.removed",
            "command_id": "pop-1",
            "operation": "pop",
            "kind": "follow_up",
            "steering": [],
            "follow_up": ["draft"]
        }))
        .unwrap();
        assert!(matches!(
            removed,
            BackendEvent::QueueItemsRemoved {
                operation: QueueRemovalOperation::Pop,
                kind: Some(QueueKind::FollowUp),
                follow_up,
                ..
            } if follow_up == ["draft"]
        ));

        let injected = BackendEvent::from_projection_value(&serde_json::json!({
            "type": "queue.message.injected", "message_entry_id": null,
            "kind": "steering",
            "content": "expanded provider content",
            "skill_invocation": {"original_content": "/skill request"}
        }))
        .unwrap();
        assert_eq!(
            injected,
            BackendEvent::QueueMessageInjected {
                kind: QueueKind::Steering,
                content: "/skill request".into(),
                images: Vec::new(),
                image_parts: Vec::new(),
            }
        );

        assert!(
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "queue.updated",
                "steering": vec!["x"; QUEUE_MESSAGE_LIMIT / 2],
                "follow_up": vec!["y"; QUEUE_MESSAGE_LIMIT / 2]
            }))
            .is_ok()
        );
        assert!(
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "queue.updated",
                "steering": ["x".repeat(QUEUE_CONTENT_BYTES_LIMIT)],
                "follow_up": []
            }))
            .is_ok()
        );

        for invalid in [
            serde_json::json!({
                "type": "queue.items.removed",
                "command_id": "pop-1",
                "operation": "pop",
                "kind": null,
                "steering": [],
                "follow_up": []
            }),
            serde_json::json!({
                "type": "queue.items.removed",
                "command_id": "pop-1",
                "operation": "pop",
                "kind": "steering",
                "steering": ["first", "second"],
                "follow_up": []
            }),
            serde_json::json!({
                "type": "queue.items.removed",
                "command_id": "pop-1",
                "operation": "pop",
                "kind": "steering",
                "steering": [],
                "follow_up": ["wrong queue"]
            }),
        ] {
            assert!(matches!(
                BackendEvent::from_projection_value(&invalid),
                Err(EventProjectionError::InvalidField { .. })
            ));
        }

        assert!(matches!(
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "queue.updated",
                "steering": vec!["x"; QUEUE_MESSAGE_LIMIT + 1],
                "follow_up": []
            })),
            Err(EventProjectionError::TooManyQueueMessages { .. })
        ));
        assert!(matches!(
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "queue.items.removed",
                "command_id": "pop-1",
                "operation": "clear",
                "kind": null,
                "steering": vec!["x"; QUEUE_MESSAGE_LIMIT + 1],
                "follow_up": []
            })),
            Err(EventProjectionError::TooManyQueueMessages { .. })
        ));
        assert!(matches!(
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "queue.message.injected", "message_entry_id": null,
                "kind": "steering",
                "content": "x".repeat(QUEUE_CONTENT_BYTES_LIMIT + 1),
                "skill_invocation": null
            })),
            Err(EventProjectionError::OversizedQueueContent { .. })
        ));
    }

    #[test]
    fn queue_updates_replace_authoritatively_and_preserve_duplicate_identities() {
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::QueueUpdated {
                steering: vec!["first".into(), "duplicate".into(), "duplicate".into()],
                follow_up: vec!["follow-up".into()],
                follow_up_image_counts: Vec::new(),
                steering_image_counts: Vec::new(),
            }),
            &mut ids,
        )
        .unwrap();
        let identities = state
            .queue
            .steering
            .iter()
            .map(|message| message.identity)
            .collect::<Vec<_>>();

        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::QueueUpdated {
                steering: vec!["duplicate".into(), "first".into(), "duplicate".into()],
                follow_up: Vec::new(),
                follow_up_image_counts: Vec::new(),
                steering_image_counts: Vec::new(),
            }),
            &mut ids,
        )
        .unwrap();

        assert_eq!(state.queued_steering(), 3);
        assert_eq!(state.queued_follow_ups(), 0);
        assert_eq!(
            state
                .queue
                .steering
                .iter()
                .map(|message| message.identity)
                .collect::<Vec<_>>(),
            vec![identities[1], identities[0], identities[2]]
        );
    }

    #[test]
    fn queue_injection_uses_visible_content_and_removes_the_first_duplicate() {
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::QueueUpdated {
                steering: vec!["duplicate".into(), "duplicate".into()],
                follow_up: Vec::new(),
                follow_up_image_counts: Vec::new(),
                steering_image_counts: Vec::new(),
            }),
            &mut ids,
        )
        .unwrap();
        let second_identity = state.queue.steering[1].identity;

        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::QueueMessageInjected {
                kind: QueueKind::Steering,
                content: "duplicate".into(),
                images: Vec::new(),
                image_parts: Vec::new(),
            }),
            &mut ids,
        )
        .unwrap();

        assert_eq!(state.transcript.latest_user_text(), Some("duplicate"));
        assert_eq!(state.queue.steering.len(), 1);
        assert_eq!(state.queue.steering[0].identity, second_identity);
    }

    #[test]
    fn presented_submit_keeps_protocol_history_and_transcript_content_raw() {
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();
        let raw = "first\nsecond".to_string();
        let effects = reduce(
            &mut state,
            UiAction::SubmitPresented {
                content: raw.clone(),
                presentation: "[pasted text: 12 characters, 2 lines]".into(),
            },
            &mut ids,
        )
        .unwrap();

        assert_eq!(command_value(&effects[0]).unwrap()["prompt"], raw);
        assert!(effects.iter().any(
            |effect| matches!(effect, UiEffect::RecordPromptHistory(content) if content == &raw)
        ));
        let entry = state.transcript.entries().last().unwrap();
        assert_eq!(entry.content, raw);
        assert_eq!(
            entry.display_content(),
            "[pasted text: 12 characters, 2 lines]"
        );
    }

    #[test]
    fn duplicate_queue_injections_consume_local_presentations_fifo() {
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();
        for (presentation, queued_count) in [("first fold", 1), ("second fold", 2)] {
            reduce(
                &mut state,
                UiAction::SteerPresented {
                    content: "duplicate".into(),
                    presentation: presentation.into(),
                },
                &mut ids,
            )
            .unwrap();
            reduce(
                &mut state,
                UiAction::BackendEvent(BackendEvent::QueueUpdated {
                    steering: vec!["duplicate".into(); queued_count],
                    follow_up: Vec::new(),
                    follow_up_image_counts: Vec::new(),
                    steering_image_counts: Vec::new(),
                }),
                &mut ids,
            )
            .unwrap();
            reduce(
                &mut state,
                UiAction::BackendEvent(finished(&format!("steer-{queued_count}"), "steer", true)),
                &mut ids,
            )
            .unwrap();
        }

        for expected in ["first fold", "second fold"] {
            reduce(
                &mut state,
                UiAction::BackendEvent(BackendEvent::QueueMessageInjected {
                    kind: QueueKind::Steering,
                    content: "duplicate".into(),
                    images: Vec::new(),
                    image_parts: Vec::new(),
                }),
                &mut ids,
            )
            .unwrap();
            let entry = state.transcript.entries().last().unwrap();
            assert_eq!(entry.content, "duplicate");
            assert_eq!(entry.display_content(), expected);
        }
        assert!(state.queue.steering.is_empty());
    }

    #[test]
    fn successful_queue_completion_waits_for_authoritative_echo_match() {
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();
        reduce(
            &mut state,
            UiAction::FollowUpPresented {
                content: "raw queued".into(),
                presentation: "folded queued".into(),
            },
            &mut ids,
        )
        .unwrap();

        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(finished("follow_up-1", "follow_up", true)),
            &mut ids,
        )
        .unwrap();
        assert!(matches!(
            effects.as_slice(),
            [UiEffect::RecordPromptHistory(content)] if content == "raw queued"
        ));
        assert_eq!(state.pending_queue_submissions.len(), 1);

        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::QueueUpdated {
                steering: Vec::new(),
                follow_up: vec!["raw queued".into()],
                follow_up_image_counts: Vec::new(),
                steering_image_counts: Vec::new(),
            }),
            &mut ids,
        )
        .unwrap();
        assert!(state.pending_queue_submissions.is_empty());
        assert_eq!(
            state.queue.follow_up[0].local_display.as_deref(),
            Some("folded queued")
        );
    }

    #[test]
    fn queue_echo_presentations_are_bounded_without_dropping_raw_items() {
        let mut pending = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();
        for index in 0..=QUEUE_ECHO_PRESENTATION_LIMIT {
            reduce(
                &mut pending,
                UiAction::SteerPresented {
                    content: format!("raw-{index}"),
                    presentation: format!("fold-{index}"),
                },
                &mut ids,
            )
            .unwrap();
        }

        assert_eq!(
            pending.pending_queue_submissions.len(),
            QUEUE_ECHO_PRESENTATION_LIMIT + 1
        );
        assert!(
            pending.pending_queue_submissions["steer-1"]
                .local_display
                .is_none()
        );
        assert_eq!(
            pending
                .pending_queue_submissions
                .values()
                .filter(|pending| pending.local_display.is_some())
                .count(),
            QUEUE_ECHO_PRESENTATION_LIMIT
        );
        assert_eq!(
            pending.pending_queue_submissions["steer-1"].content,
            "raw-0"
        );

        let mut combined = UiState::new("fake".into(), None, None);
        let mut combined_ids = DeterministicIds::default();
        reduce(
            &mut combined,
            UiAction::FollowUpPresented {
                content: "accepted raw".into(),
                presentation: "accepted fold".into(),
            },
            &mut combined_ids,
        )
        .unwrap();
        reduce(
            &mut combined,
            UiAction::BackendEvent(BackendEvent::QueueUpdated {
                steering: Vec::new(),
                follow_up: vec!["accepted raw".into()],
                follow_up_image_counts: Vec::new(),
                steering_image_counts: Vec::new(),
            }),
            &mut combined_ids,
        )
        .unwrap();
        for index in 0..QUEUE_ECHO_PRESENTATION_LIMIT {
            reduce(
                &mut combined,
                UiAction::SteerPresented {
                    content: format!("pending raw-{index}"),
                    presentation: format!("pending fold-{index}"),
                },
                &mut combined_ids,
            )
            .unwrap();
        }
        assert_eq!(combined.queue.follow_up[0].content, "accepted raw");
        assert!(combined.queue.follow_up[0].local_display.is_none());
        assert_eq!(
            combined
                .pending_queue_submissions
                .values()
                .filter(|pending| pending.local_display.is_some())
                .count(),
            QUEUE_ECHO_PRESENTATION_LIMIT
        );
    }

    #[test]
    fn pending_queue_echo_presentations_enforce_combined_byte_budget() {
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();
        let raw = "x".repeat(QUEUE_ECHO_PRESENTATION_BYTES_LIMIT / 4);
        for index in 0..5 {
            reduce(
                &mut state,
                UiAction::FollowUpPresented {
                    content: format!("{raw}{index}"),
                    presentation: format!("fold-{index}"),
                },
                &mut ids,
            )
            .unwrap();
        }

        let retained = state
            .pending_queue_submissions
            .values()
            .filter_map(|pending| {
                pending
                    .local_display
                    .as_ref()
                    .map(|display| pending.content.len().saturating_add(display.len()))
            })
            .sum::<usize>();
        assert!(retained <= QUEUE_ECHO_PRESENTATION_BYTES_LIMIT);
        assert_eq!(
            state
                .pending_queue_submissions
                .values()
                .filter(|pending| pending.local_display.is_some())
                .count(),
            3
        );
        assert_eq!(state.pending_queue_submissions.len(), 5);
        assert!(
            state
                .pending_queue_submissions
                .values()
                .all(|pending| !pending.content.is_empty())
        );
    }

    #[test]
    fn clear_and_transport_abandon_queue_echo_presentations_only() {
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();
        reduce(
            &mut state,
            UiAction::FollowUpPresented {
                content: "queued raw".into(),
                presentation: "queued fold".into(),
            },
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::QueueUpdated {
                steering: Vec::new(),
                follow_up: vec!["queued raw".into()],
                follow_up_image_counts: Vec::new(),
                steering_image_counts: Vec::new(),
            }),
            &mut ids,
        )
        .unwrap();
        assert_eq!(
            state.queue.follow_up[0].local_display.as_deref(),
            Some("queued fold")
        );

        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::QueueItemsRemoved {
                command_id: "clear-1".into(),
                operation: QueueRemovalOperation::Clear,
                kind: None,
                steering: Vec::new(),
                follow_up: Vec::new(),
                follow_up_images: Vec::new(),
                steering_images: Vec::new(),
            }),
            &mut ids,
        )
        .unwrap();
        assert_eq!(state.queue.follow_up[0].content, "queued raw");
        assert!(state.queue.follow_up[0].local_display.is_none());

        let pending = state
            .pending_queue_submissions
            .get_mut("follow_up-1")
            .unwrap();
        pending.local_display = Some("pending fold".into());
        reduce(
            &mut state,
            UiAction::TransportClosed { error: None },
            &mut ids,
        )
        .unwrap();
        assert!(
            state
                .pending_queue_submissions
                .values()
                .all(|pending| pending.local_display.is_none())
        );
    }

    fn editable_queue_state() -> UiState {
        let mut state = UiState::new("fake".into(), None, None);
        state.current_command = Some(ActiveCommand {
            id: "active".into(),
            command_type: ActiveCommandType::Prompt,
        });
        state.view_status = ViewStatus::Running;
        state.interaction_status = InteractionStatus::Running;
        state.queue.management.token = Some("test-token".into());
        state
    }

    #[test]
    fn queue_restore_prefers_newest_local_order_over_fallback_queue_order() {
        let mut state = editable_queue_state();
        let mut ids = DeterministicIds::default();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::QueueUpdated {
                steering: Vec::new(),
                follow_up: vec!["older follow-up".into()],
                follow_up_image_counts: Vec::new(),
                steering_image_counts: Vec::new(),
            }),
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::Steer("newer steering".into()),
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::QueueUpdated {
                steering: vec!["newer steering".into()],
                follow_up: vec!["older follow-up".into()],
                follow_up_image_counts: Vec::new(),
                steering_image_counts: Vec::new(),
            }),
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(finished("steer-1", "steer", true)),
            &mut ids,
        )
        .unwrap();

        let effects = reduce(&mut state, UiAction::RestoreNewestQueueDraft, &mut ids).unwrap();
        assert_eq!(command_value(&effects[0]).unwrap()["kind"], "steering");
    }

    #[test]
    fn failed_queue_submission_restores_its_saved_draft() {
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();
        let effects = reduce(&mut state, UiAction::Steer("saved draft".into()), &mut ids).unwrap();
        assert_eq!(command_value(&effects[0]).unwrap()["type"], "steer");

        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(finished("steer-1", "steer", false)),
            &mut ids,
        )
        .unwrap();
        assert!(matches!(
            effects.as_slice(),
            [UiEffect::RestoreDraft { content, local_order: Some(0), .. }] if content == "saved draft"
        ));
        assert!(state.pending_queue_submissions.is_empty());
    }

    #[test]
    fn queue_restore_waits_for_matching_pop_removal_in_either_event_order() {
        let mut fallback = editable_queue_state();
        let mut fallback_ids = DeterministicIds::default();
        reduce(
            &mut fallback,
            UiAction::BackendEvent(BackendEvent::QueueUpdated {
                steering: vec!["steering".into()],
                follow_up: vec!["follow-up".into()],
                follow_up_image_counts: Vec::new(),
                steering_image_counts: Vec::new(),
            }),
            &mut fallback_ids,
        )
        .unwrap();
        let effects = reduce(
            &mut fallback,
            UiAction::RestoreNewestQueueDraft,
            &mut fallback_ids,
        )
        .unwrap();
        assert_eq!(command_value(&effects[0]).unwrap()["kind"], "follow_up");

        for removal_first in [true, false] {
            let mut state = editable_queue_state();
            let mut ids = DeterministicIds::default();
            reduce(
                &mut state,
                UiAction::BackendEvent(BackendEvent::QueueUpdated {
                    steering: Vec::new(),
                    follow_up: vec!["draft".into()],
                    follow_up_image_counts: Vec::new(),
                    steering_image_counts: Vec::new(),
                }),
                &mut ids,
            )
            .unwrap();
            let effects = reduce(&mut state, UiAction::RestoreNewestQueueDraft, &mut ids).unwrap();
            assert_eq!(command_value(&effects[0]).unwrap()["kind"], "follow_up");

            let removed = BackendEvent::QueueItemsRemoved {
                command_id: "pop_queue-1".into(),
                operation: QueueRemovalOperation::Pop,
                kind: Some(QueueKind::FollowUp),
                steering: Vec::new(),
                follow_up: vec!["draft".into()],
                follow_up_images: Vec::new(),
                steering_images: Vec::new(),
            };
            let finished = finished("pop_queue-1", "pop_queue", true);
            let (first, second) = if removal_first {
                (removed, finished)
            } else {
                (finished, removed)
            };
            assert!(
                reduce(&mut state, UiAction::BackendEvent(first), &mut ids)
                    .unwrap()
                    .is_empty()
            );
            let effects = reduce(&mut state, UiAction::BackendEvent(second), &mut ids).unwrap();
            assert!(matches!(
                effects.as_slice(),
                [UiEffect::RestoreDraft { content, local_order: None, .. }] if content == "draft"
            ));
            assert!(state.pending_queue_restore.is_none());
        }
    }

    #[test]
    fn stale_queue_removal_and_cancel_leave_queue_state_intact() {
        let mut state = editable_queue_state();
        let mut ids = DeterministicIds::default();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::QueueUpdated {
                steering: vec!["steering".into()],
                follow_up: Vec::new(),
                follow_up_image_counts: Vec::new(),
                steering_image_counts: Vec::new(),
            }),
            &mut ids,
        )
        .unwrap();
        let before = state.queue.clone();
        reduce(&mut state, UiAction::RestoreNewestQueueDraft, &mut ids).unwrap();
        assert!(
            reduce(
                &mut state,
                UiAction::BackendEvent(BackendEvent::QueueItemsRemoved {
                    command_id: "stale-pop".into(),
                    operation: QueueRemovalOperation::Pop,
                    kind: Some(QueueKind::Steering),
                    steering: vec!["steering".into()],
                    follow_up: Vec::new(),
                    follow_up_images: Vec::new(),
                    steering_images: Vec::new(),
                }),
                &mut ids,
            )
            .unwrap()
            .is_empty()
        );
        assert!(
            reduce(
                &mut state,
                UiAction::BackendEvent(finished("pop_queue-1", "pop_queue", true)),
                &mut ids,
            )
            .unwrap()
            .is_empty()
        );
        assert_eq!(state.queue, before);
        state.current_command = None;

        assert!(
            reduce(&mut state, UiAction::Cancel, &mut ids)
                .unwrap()
                .is_empty()
        );
        assert_eq!(state.queue, before);
    }

    #[test]
    fn queue_submission_rejects_blank_and_combined_capacity_overflow() {
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();
        let effects = reduce(&mut state, UiAction::Steer(" \n\t".into()), &mut ids).unwrap();
        assert!(matches!(
            effects.as_slice(),
            [UiEffect::Notice(_), UiEffect::RequestRender]
        ));
        assert!(state.pending_queue_submissions.is_empty());

        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::QueueUpdated {
                steering: vec!["x".into(); QUEUE_MESSAGE_LIMIT - 2],
                follow_up: Vec::new(),
                follow_up_image_counts: Vec::new(),
                steering_image_counts: Vec::new(),
            }),
            &mut ids,
        )
        .unwrap();
        assert!(state.queue_submission_preflight("x", false).is_ok());
        reduce(&mut state, UiAction::Steer("x".into()), &mut ids).unwrap();
        assert!(state.queue_submission_preflight("x", false).is_ok());
        reduce(&mut state, UiAction::FollowUp("x".into()), &mut ids).unwrap();
        assert_eq!(
            state.queue_submission_preflight("x", false),
            Err(QueueSubmissionPreflightError::Full)
        );
        let effects = reduce(&mut state, UiAction::Steer("x".into()), &mut ids).unwrap();
        assert!(matches!(
            effects.as_slice(),
            [UiEffect::Notice(_), UiEffect::RequestRender]
        ));
        assert_eq!(state.pending_queue_submissions.len(), 2);
    }

    #[test]
    fn queue_submission_accepts_exact_byte_capacity_and_rejects_one_over() {
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::QueueUpdated {
                steering: vec!["x".repeat(QUEUE_CONTENT_BYTES_LIMIT - 1)],
                follow_up: Vec::new(),
                follow_up_image_counts: Vec::new(),
                steering_image_counts: Vec::new(),
            }),
            &mut ids,
        )
        .unwrap();
        assert!(state.queue_submission_preflight("x", false).is_ok());
        reduce(&mut state, UiAction::Steer("x".into()), &mut ids).unwrap();
        assert_eq!(
            state.queue_submission_preflight("x", false),
            Err(QueueSubmissionPreflightError::Full)
        );
        let effects = reduce(&mut state, UiAction::FollowUp("x".into()), &mut ids).unwrap();
        assert!(matches!(
            effects.as_slice(),
            [UiEffect::Notice(_), UiEffect::RequestRender]
        ));
    }

    #[test]
    fn queue_pop_removes_the_last_matching_duplicate() {
        let mut state = editable_queue_state();
        let mut ids = DeterministicIds::default();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::QueueUpdated {
                steering: vec!["duplicate".into(), "between".into(), "duplicate".into()],
                follow_up: Vec::new(),
                follow_up_image_counts: Vec::new(),
                steering_image_counts: Vec::new(),
            }),
            &mut ids,
        )
        .unwrap();
        let first_identity = state.queue.steering[0].identity;
        let last_identity = state.queue.steering[2].identity;
        reduce(&mut state, UiAction::RestoreNewestQueueDraft, &mut ids).unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::QueueItemsRemoved {
                command_id: "pop_queue-1".into(),
                operation: QueueRemovalOperation::Pop,
                kind: Some(QueueKind::Steering),
                steering: vec!["duplicate".into()],
                follow_up: Vec::new(),
                follow_up_images: Vec::new(),
                steering_images: Vec::new(),
            }),
            &mut ids,
        )
        .unwrap();
        assert_eq!(state.queue.steering.len(), 2);
        assert_eq!(state.queue.steering[0].identity, first_identity);
        assert_ne!(state.queue.steering[1].identity, last_identity);
    }

    #[test]
    fn session_commits_clear_queue_cache_and_refresh_queue_state() {
        let mut startup = UiState::unconfigured();
        let mut ids = DeterministicIds::default();
        reduce(&mut startup, UiAction::StartupHydration, &mut ids).unwrap();
        reduce(
            &mut startup,
            UiAction::BackendEvent(history("get_messages-1", None, "history")),
            &mut ids,
        )
        .unwrap();
        let effects = reduce(
            &mut startup,
            UiAction::BackendEvent(finished("get_messages-1", "get_messages", true)),
            &mut ids,
        )
        .unwrap();
        assert!(effects.iter().any(|effect| {
            command_value(effect).is_some_and(|command| command["type"] == "get_queue_state")
        }));

        for action in [
            UiAction::SelectSession {
                session_id: "next".into(),
            },
            UiAction::NewSession,
        ] {
            let mut state = UiState::new("fake".into(), None, None);
            let mut ids = DeterministicIds::default();
            reduce(
                &mut state,
                UiAction::BackendEvent(BackendEvent::QueueUpdated {
                    steering: vec!["stale".into()],
                    follow_up: vec!["stale follow-up".into()],
                    follow_up_image_counts: Vec::new(),
                    steering_image_counts: Vec::new(),
                }),
                &mut ids,
            )
            .unwrap();
            let effects = reduce(&mut state, action, &mut ids).unwrap();
            let command = command_value(&effects[0]).unwrap();
            let effects = if command["type"] == "select_session" {
                reduce(
                    &mut state,
                    UiAction::BackendEvent(BackendEvent::SessionSelected {
                        command_id: "select_session-1".into(),
                        session: session("next"),
                    }),
                    &mut ids,
                )
                .unwrap();
                reduce(
                    &mut state,
                    UiAction::BackendEvent(finished("select_session-1", "select_session", true)),
                    &mut ids,
                )
                .unwrap()
            } else {
                reduce(
                    &mut state,
                    UiAction::BackendEvent(finished("new_session-1", "new_session", true)),
                    &mut ids,
                )
                .unwrap()
            };
            assert!(state.queue.steering.is_empty());
            assert!(state.queue.follow_up.is_empty());
            assert!(effects.iter().any(|effect| {
                command_value(effect).is_some_and(|command| command["type"] == "get_queue_state")
            }));
        }
    }

    #[test]
    fn startup_excerpt_cannot_install_history_or_outlive_the_first_page() {
        let excerpt = || {
            UiAction::BackendEvent(BackendEvent::StartupHistoryPreview {
                lines: vec!["Assistant: old snapshot".into()],
            })
        };
        for succeeds in [true, false] {
            let mut state = UiState::unconfigured();
            let mut ids = DeterministicIds::default();
            assert!(reduce(&mut state, excerpt(), &mut ids).unwrap().is_empty());
            reduce(&mut state, UiAction::StartupHydration, &mut ids).unwrap();
            reduce(&mut state, excerpt(), &mut ids).unwrap();
            assert_eq!(
                state.history_preview().unwrap(),
                &["Assistant: old snapshot"]
            );
            assert!(state.selected_session.is_none() && !state.input_ready);
            assert!(state.transcript.entries().is_empty());
            assert!(state.history.represented_durable_entry_ids.is_empty());
            assert!(reduce(&mut state, excerpt(), &mut ids).unwrap().is_empty());
            if succeeds {
                reduce(
                    &mut state,
                    UiAction::BackendEvent(hydration_page("get_messages-1", 0, 2)),
                    &mut ids,
                )
                .unwrap();
            }
            reduce(
                &mut state,
                UiAction::BackendEvent(finished("get_messages-1", "get_messages", succeeds)),
                &mut ids,
            )
            .unwrap();
            assert!(state.history_preview().is_none());
            assert_eq!(
                state.transcript.entries().len(),
                if succeeds { 2 } else { 0 }
            );
            assert!(reduce(&mut state, excerpt(), &mut ids).unwrap().is_empty());
        }
    }

    #[test]
    fn startup_restores_saved_title() {
        let mut state = UiState::unconfigured();
        let mut ids = DeterministicIds::default();
        reduce(&mut state, UiAction::StartupHydration, &mut ids).unwrap();
        let report = BackendEvent::from_projection_value(&serde_json::json!({
            "type": "rpc.messages",
            "command_id": "get_messages-1",
            "session_id": "first",
            "session_path": "/sessions/first.jsonl",
            "session_name": "Fix retry timeouts",
            "messages": [],
            "truncated": false
        }))
        .unwrap();
        for event in [report, finished("get_messages-1", "get_messages", true)] {
            reduce(&mut state, UiAction::BackendEvent(event), &mut ids).unwrap();
        }
        assert_eq!(
            state.selected_session.unwrap().session_name.as_deref(),
            Some("Fix retry timeouts")
        );
    }

    #[test]
    fn startup_hydration_commits_only_after_a_matching_report_and_finish_in_any_order() {
        for report_first in [true, false] {
            let mut state = UiState::unconfigured();
            let mut ids = DeterministicIds::default();
            let effects = reduce(&mut state, UiAction::StartupHydration, &mut ids).unwrap();
            assert_eq!(command_value(&effects[0]).unwrap()["type"], "get_messages");
            assert!(!state.input_ready);
            let report = history("get_messages-1", None, "startup history");
            let finish = finished("get_messages-1", "get_messages", true);
            for event in if report_first {
                [report, finish]
            } else {
                [finish, report]
            } {
                reduce(&mut state, UiAction::BackendEvent(event), &mut ids).unwrap();
            }
            assert!(state.session_operation.is_none());
            assert!(state.input_ready);
            assert_eq!(state.transcript.latest_user_text(), Some("startup history"));
            assert!(state.selected_session.is_none());
        }
    }

    #[test]
    fn startup_failure_is_recoverable_and_wrong_or_duplicate_reports_are_ignored() {
        let mut state = UiState::unconfigured();
        let mut ids = DeterministicIds::default();
        reduce(&mut state, UiAction::StartupHydration, &mut ids).unwrap();
        let before = state.clone();
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(history("late", None, "wrong")),
            &mut ids,
        )
        .unwrap();
        assert!(effects.is_empty());
        assert_eq!(state, before);
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(finished("get_messages-1", "get_messages", false)),
            &mut ids,
        )
        .unwrap();
        assert!(state.session_operation.is_none());
        assert!(state.input_ready);
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, UiEffect::Notice(_)))
        );
        let after_failure = state.clone();
        assert!(
            reduce(
                &mut state,
                UiAction::BackendEvent(history("get_messages-1", None, "late")),
                &mut ids,
            )
            .unwrap()
            .is_empty()
        );
        assert_eq!(state, after_failure);
    }

    #[test]
    fn history_projection_failure_is_a_correlated_hydration_failure() {
        let event = BackendEvent::from_projection_value(&serde_json::json!({
            "type": "rpc.messages",
            "command_id": "get_messages-1",
            "session_id": null,
            "session_path": null,
            "truncated": false,
            "messages": [{
                "role": "assistant",
                "content": "",
                "content_truncated": false,
                "tool_calls": [{"call_id": "call", "name": "read", "arguments": []}],
            }],
        }))
        .unwrap();
        assert!(matches!(
            event,
            BackendEvent::MessagesProjectionFailed { ref command_id, .. }
                if command_id == "get_messages-1"
        ));

        let mut state = UiState::unconfigured();
        let mut ids = DeterministicIds::default();
        reduce(&mut state, UiAction::StartupHydration, &mut ids).unwrap();
        let effects = reduce(&mut state, UiAction::BackendEvent(event), &mut ids).unwrap();
        assert!(state.session_operation.is_none());
        assert!(state.input_ready);
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, UiEffect::Notice(notice) if notice.contains("startup history failed")))
        );
    }

    #[test]
    fn invisible_system_entries_are_not_retained_as_window_members() {
        let mut transcript = SharedTranscript::default();
        transcript.append_prompt("visible".into());
        transcript.mark_history_entries(0, "user-entry");
        let mut state = UiState::unconfigured();

        install_history_snapshot(
            &mut state,
            SessionMessages {
                source_messages: Default::default(),
                session: Some(session("active")),
                active_leaf_id: Some("leaf".into()),
                truncated: true,
                stream_before_entry_id: None,
                next_before_entry_id: Some("system-entry".into()),
                next_after_entry_id: None,
                durable_entry_ids: vec!["system-entry".into(), "user-entry".into()],
                exact_tool_result: None,
                transcript,
            },
        );

        assert_eq!(
            state.history.represented_durable_entry_order,
            vec!["user-entry"]
        );
        assert_eq!(
            state.history.represented_durable_entry_ids,
            ["user-entry".to_owned()].into_iter().collect()
        );
    }

    fn hydration_page(command_id: &str, start: usize, end: usize) -> BackendEvent {
        BackendEvent::from_projection_value(&serde_json::json!({
            "type": "rpc.messages", "command_id": command_id,
            "session_id": "active", "session_path": "/sessions/active.jsonl",
            "active_leaf_id": "leaf", "truncated": start > 0,
            "stream_before_entry_id": (command_id == "get_messages-2").then(|| format!("entry-{end}")),
            "next_before_entry_id": (start > 0).then(|| format!("entry-{start}")),
            "messages": (start..end).map(|index| serde_json::json!({
                "entry_id": format!("entry-{index}"), "role": "user",
                "content": format!("message-{index}"), "content_truncated": false,
            })).collect::<Vec<_>>()
        }))
        .unwrap()
    }

    fn transport_history_page(
        command_id: &str,
        mut messages: Vec<Value>,
        truncated: bool,
        stream_before: Option<&str>,
    ) -> BackendEvent {
        for message in &mut messages {
            message["created_at"] = serde_json::json!("2026-01-02T03:04:05Z");
            message["content_original_bytes"] =
                serde_json::json!(message["content"].as_str().unwrap().len());
        }
        let event = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.messages", "timestamp": "2026-01-02T03:04:05Z", "command_id": command_id,
            "session_id": "active", "session_path": "/sessions/active.jsonl", "active_leaf_id": "leaf",
            "stream_before_entry_id": stream_before,
            "truncated": truncated, "next_before_entry_id": truncated.then(|| &messages[0]["entry_id"]),
            "messages": messages,
        })).unwrap();
        BackendEvent::from_transport(&event).unwrap()
    }

    #[test]
    fn older_wire_pages_defer_tool_projection_until_command_success() {
        for selecting in [false, true] {
            let mut state = UiState::new("fake".into(), None, None);
            let mut ids = DeterministicIds::default();
            if selecting {
                commit_session_and_hydrate(
                    &mut state,
                    session("active"),
                    None,
                    "Session selection",
                    &mut ids,
                )
                .unwrap();
            } else {
                reduce(&mut state, UiAction::StartupHydration, &mut ids).unwrap();
            }
            let latest = transport_history_page(
                "get_messages-1",
                vec![
                    serde_json::json!({
                        "entry_id": "result", "role": "tool", "content": "output",
                        "tool_call_id": "c", "tool_name": "read"
                    }),
                    serde_json::json!({"entry_id": "text", "role": "assistant", "content": "done"}),
                ],
                true,
                None,
            );
            let older = transport_history_page(
                "get_messages-2",
                vec![
                    serde_json::json!({"entry_id": "call", "role": "assistant", "content": "", "tool_calls": [
                        {"call_id": "c", "name": "read", "arguments": {}, "arguments_original_bytes": 2}
                    ]}),
                ],
                false,
                Some("result"),
            );
            for event in [
                finished("get_messages-1", "get_messages", true),
                latest,
                older,
            ] {
                reduce(&mut state, UiAction::BackendEvent(event), &mut ids).unwrap();
            }
            assert_eq!(state.history_preview().unwrap(), ["Assistant: done"]);
            let Some(
                SessionOperation::StartupHydration {
                    report: Some(report),
                    ..
                }
                | SessionOperation::HydratingSelection {
                    report: Some(report),
                    ..
                },
            ) = &state.session_operation
            else {
                panic!("expected a pending history page")
            };
            assert!(report.transcript.entries().is_empty());
            assert_eq!(report.durable_entry_ids, ["call"]);
            assert!(state.transcript.entries().is_empty());
            reduce(
                &mut state,
                UiAction::BackendEvent(finished("get_messages-2", "get_messages", true)),
                &mut ids,
            )
            .unwrap();
            let entries = state.transcript.entries();
            assert_eq!(entries.len(), 2);
            for id in ["call", "result"] {
                assert_eq!(
                    state.transcript.tool_entry_with_origin(id),
                    Some(entries[0].id)
                );
            }
            assert_eq!(entries[1].content, "done");
        }
    }

    #[test]
    fn oversized_entry_repeated_as_cursor_fails_only_the_history_command() {
        let id = "x".repeat(4097);
        let event = wisp_protocol::events::deserialize(serde_json::json!({
            "type": "rpc.messages", "timestamp": "2026-01-02T03:04:05Z",
            "command_id": "get_messages-1", "truncated": true, "next_before_entry_id": id,
            "messages": [{
                "entry_id": id, "created_at": "2026-01-02T03:04:05Z", "role": "user",
                "content": "text", "content_original_bytes": 4
            }]
        }))
        .unwrap();
        for decode in [BackendEvent::from_live, BackendEvent::from_transport] {
            assert!(matches!(
                decode(&event).unwrap(),
                BackendEvent::MessagesProjectionFailed {command_id, error}
                    if command_id == "get_messages-1" && error.contains("entry_id")
            ));
        }
    }

    #[test]
    fn invalid_older_wire_pages_fail_before_requesting_more_history() {
        for messages in [
            vec![
                serde_json::json!({"entry_id": "bad", "role": "assistant", "content": "", "tool_calls_truncated": true}),
            ],
            vec![
                serde_json::json!({"entry_id": "bad", "role": "assistant", "content": "", "tool_calls_original_count": 1}),
            ],
            vec![
                serde_json::json!({"entry_id": "duplicate", "role": "user", "content": "message"});
                2
            ],
        ] {
            let mut state = UiState::unconfigured();
            state.transcript.append_prompt("existing".into());
            let mut ids = DeterministicIds::default();
            reduce(&mut state, UiAction::StartupHydration, &mut ids).unwrap();
            for event in [
                hydration_page("get_messages-1", 2, 4),
                finished("get_messages-1", "get_messages", true),
            ] {
                reduce(&mut state, UiAction::BackendEvent(event), &mut ids).unwrap();
            }
            let page = transport_history_page("get_messages-2", messages, true, Some("entry-2"));
            let effects = reduce(&mut state, UiAction::BackendEvent(page), &mut ids).unwrap();
            assert!(state.session_operation.is_none());
            assert!(effects.iter().any(|effect| {
                matches!(effect, UiEffect::Notice(notice) if notice.contains("startup history failed"))
            }));
            assert_eq!(state.transcript.latest_user_text(), Some("existing"));
        }
    }

    #[test]
    fn session_open_loads_every_page_before_exposing_the_transcript() {
        for selecting in [false, true] {
            let mut state = UiState::new("fake".into(), None, None);
            let mut ids = DeterministicIds::default();
            if selecting {
                commit_session_and_hydrate(
                    &mut state,
                    session("active"),
                    Some("draft".into()),
                    "Session selection",
                    &mut ids,
                )
                .unwrap();
                state.input_ready = false;
            } else {
                reduce(&mut state, UiAction::StartupHydration, &mut ids).unwrap();
            }
            let mut end: usize = 15_001;
            let mut page = 1;
            while end > 0 {
                let limit = if page == 1 { 200 } else { 500 };
                let start = end.saturating_sub(limit);
                let command_id = if page == 1 {
                    "get_messages-1"
                } else {
                    "get_messages-2"
                };
                let mut effects = reduce(
                    &mut state,
                    UiAction::BackendEvent(hydration_page(command_id, start, end)),
                    &mut ids,
                )
                .unwrap();
                assert!(effects.iter().all(|effect| command_value(effect).is_none()));
                assert!(state.transcript.entries().is_empty());
                if page == 1 || start == 0 {
                    effects = reduce(
                        &mut state,
                        UiAction::BackendEvent(finished(command_id, "get_messages", true)),
                        &mut ids,
                    )
                    .unwrap();
                }
                if start > 0 {
                    assert!(!state.input_ready);
                    assert!(state.transcript.entries().is_empty());
                    let Some(
                        SessionOperation::StartupHydration {
                            loaded: Some(loaded),
                            ..
                        }
                        | SessionOperation::HydratingSelection {
                            loaded: Some(loaded),
                            ..
                        },
                    ) = &state.session_operation
                    else {
                        panic!("hydration must remain pending")
                    };
                    let preview = state.history_preview().expect("validated latest page");
                    assert_eq!(preview.len(), 8);
                    assert!(preview.last().unwrap().ends_with("message-15000"));
                    // Pages are retained without rebuilding any accumulated transcript or ID Vec.
                    assert!(loaded.report.transcript.entries().is_empty());
                    assert!(loaded.report.durable_entry_ids.is_empty());
                    assert_eq!(loaded.pages.len(), page);
                    assert_eq!(loaded.seen_entry_ids.len(), 15_001 - start);
                    if page == 1 {
                        let command = effects.iter().find_map(command_value).unwrap();
                        assert_eq!(command["before_entry_id"], format!("entry-{start}"));
                        assert_eq!(command["limit"], 500);
                        assert_eq!(command["stream_older"], true);
                    }
                } else if selecting {
                    assert!(effects.iter().any(|effect| matches!(effect, UiEffect::RestoreSessionDraft(RestoredDraft { text, .. }) if text == "draft")));
                }
                end = start;
                page += 1;
            }
            assert_eq!(page - 1, 31);
            assert!(state.input_ready);
            assert!(state.session_operation.is_none());
            assert_eq!(state.transcript.entries().len(), 15_001);
            assert!(state.history.oldest_cursor.is_none());
            assert_eq!(state.history.represented_durable_entry_order.len(), 15_001);
            for (index, entry) in state.transcript.entries().iter().enumerate() {
                assert_eq!(entry.content, format!("message-{index}"));
            }
            reduce(
                &mut state,
                UiAction::BackendEvent(BackendEvent::MessageCompleted {
                    turn: 1,
                    content: "new reply".into(),
                    cost: None,
                    output_tokens: None,
                }),
                &mut ids,
            )
            .unwrap();
            assert_eq!(state.transcript.entries().len(), 15_002);
        }
    }

    #[test]
    fn full_hydration_preserves_process_calls_across_page_boundaries() {
        for (polls, process_count, completed) in
            [(1_500, 1, true), (260, 129, true), (260, 129, false)]
        {
            let messages = (0..polls)
            .flat_map(|index| {
                let status = if completed {
                    "completed with exit code 0"
                } else {
                    "is still running"
                };
                [
                    serde_json::json!({
                        "entry_id": format!("call-{index}"), "role": "assistant",
                        "content": "", "content_truncated": false,
                        "tool_calls": [{"call_id": format!("poll-{index}"), "name": "bash",
                            "arguments": {"operation": "poll", "process_id": format!("process-{}", index % process_count)}}],
                    }),
                    serde_json::json!({
                        "entry_id": format!("result-{index}"), "role": "tool",
                        "tool_call_id": format!("poll-{index}"), "tool_name": "bash",
                        "content": format!("Process process-{} {status}\nstdout:\noutput-{index}\n", index % process_count),
                        "content_truncated": false, "tool_result": {"status": "done"},
                    }),
                ]
            })
            .collect::<Vec<_>>();
            let mut loaded = None;
            // Odd page lengths split calls from their results as well as process operations.
            for start in (0..messages.len()).step_by(75).rev() {
                let end = (start + 75).min(messages.len());
                let event = BackendEvent::from_projection_value(&serde_json::json!({
                "type": "rpc.messages", "command_id": "history",
                "session_id": "active", "session_path": "/sessions/active.jsonl",
                "active_leaf_id": "leaf", "truncated": start > 0,
                "next_before_entry_id": (start > 0).then(|| messages[start]["entry_id"].clone()),
                "messages": &messages[start..end],
            }))
            .unwrap();
                let BackendEvent::MessagesReported { messages: page, .. } = event else {
                    panic!("expected a valid history page")
                };
                loaded = Some(merge_hydration_page(loaded, page).unwrap());
            }
            let loaded = loaded.unwrap();
            assert!(loaded.pages.is_empty());
            assert!(loaded.seen_entry_ids.is_empty());
            assert!(loaded.report.source_messages.is_empty());
            assert_eq!(loaded.report.durable_entry_ids.len(), polls * 2);
            let mut transcript = loaded.report.transcript;
            assert_eq!(transcript.entries().len(), process_count);
            assert_eq!(transcript.represented_durable_entry_ids().len(), polls * 2);
            for (index, entry) in transcript.entries().iter().enumerate() {
                let card = entry
                    .process_card()
                    .expect("every process keeps its historical card");
                let expected_polls = (polls - 1 - index) / process_count + 1;
                assert_eq!(card.call_count, expected_polls as u32);
                assert_eq!(card.poll_count, expected_polls as u32);
                assert_eq!(
                    card.display_state,
                    if completed {
                        crate::tool_cards::ProcessDisplayState::Completed
                    } else {
                        crate::tool_cards::ProcessDisplayState::Running
                    }
                );
                let last_poll = index + (expected_polls - 1) * process_count;
                assert!(
                    card.retained_output
                        .text
                        .contains(&format!("output-{last_poll}"))
                );
                if process_count == 1 {
                    let output = &card.retained_output.text;
                    assert!(
                        output.find("output-1498").unwrap() < output.find("output-1499").unwrap()
                    );
                }
            }
            let existing = transcript.entries()[0].id;
            let resumed = transcript.observe_tool_call(ToolCallInput {
                call_id: "live-poll".into(),
                name: "bash".into(),
                arguments: serde_json::json!({"operation": "poll", "process_id": bounded_identity("process-0")}),
                detail_source: ToolDetailSource::None,
            });
            assert_eq!(
                resumed, existing,
                "resume reuses a recently polled process card"
            );
            assert_eq!(transcript.entries().len(), process_count);
        }
    }

    #[test]
    fn truncated_previews_require_a_session_and_leaf_before_streaming() {
        for field in ["session", "id", "path", "leaf", "empty leaf"] {
            let mut state = UiState::unconfigured();
            let mut ids = DeterministicIds::default();
            reduce(&mut state, UiAction::StartupHydration, &mut ids).unwrap();
            let mut page = hydration_page("get_messages-1", 2, 4);
            let BackendEvent::MessagesReported { messages, .. } = &mut page else {
                unreachable!()
            };
            match field {
                "session" => messages.session = None,
                "id" => messages.session.as_mut().unwrap().session_id.clear(),
                "path" => messages.session.as_mut().unwrap().session_path.clear(),
                "leaf" => messages.active_leaf_id = None,
                _ => messages.active_leaf_id = Some(String::new()),
            }
            let effects = reduce(&mut state, UiAction::BackendEvent(page), &mut ids).unwrap();
            assert!(
                effects.iter().any(|e| matches!(e, UiEffect::Notice(_))),
                "{field}"
            );
            assert!(state.session_operation.is_none());
        }
    }

    #[test]
    fn broken_history_streams_never_install_partial_transcripts() {
        for case in ["gap", "repeat", "extra", "early finish", "failed finish"] {
            let mut state = UiState::unconfigured();
            state.transcript.append_prompt("existing".into());
            let mut ids = DeterministicIds::default();
            reduce(&mut state, UiAction::StartupHydration, &mut ids).unwrap();
            for event in [
                hydration_page("get_messages-1", 4, 6),
                finished("get_messages-1", "get_messages", true),
                hydration_page("get_messages-2", 2, 4),
            ] {
                reduce(&mut state, UiAction::BackendEvent(event), &mut ids).unwrap();
            }
            if case == "extra" {
                reduce(
                    &mut state,
                    UiAction::BackendEvent(hydration_page("get_messages-2", 0, 2)),
                    &mut ids,
                )
                .unwrap();
            }
            let event = match case {
                "gap" => hydration_page("get_messages-2", 0, 1),
                "repeat" => hydration_page("get_messages-2", 2, 4),
                "extra" => hydration_page("get_messages-2", 0, 2),
                _ => finished("get_messages-2", "get_messages", case == "early finish"),
            };
            let effects = reduce(&mut state, UiAction::BackendEvent(event), &mut ids).unwrap();
            assert!(
                effects.iter().any(|e| matches!(e, UiEffect::Notice(_))),
                "{case}"
            );
            assert!(state.session_operation.is_none());
            assert_eq!(state.transcript.latest_user_text(), Some("existing"));
        }
    }

    #[test]
    fn hydration_rejects_stale_duplicate_and_failed_later_pages_atomically() {
        for failure in ["duplicate", "scope", "leaf", "cursor", "failure"] {
            let mut state = UiState::unconfigured();
            state.transcript.append_prompt("existing".into());
            let mut ids = DeterministicIds::default();
            reduce(&mut state, UiAction::StartupHydration, &mut ids).unwrap();
            reduce(
                &mut state,
                UiAction::BackendEvent(hydration_page("get_messages-1", 2, 4)),
                &mut ids,
            )
            .unwrap();
            reduce(
                &mut state,
                UiAction::BackendEvent(finished("get_messages-1", "get_messages", true)),
                &mut ids,
            )
            .unwrap();
            let mut event = hydration_page("get_messages-2", 0, 2);
            let BackendEvent::MessagesReported { messages, .. } = &mut event else {
                unreachable!()
            };
            match failure {
                "duplicate" => messages.durable_entry_ids[0] = "entry-2".into(),
                "scope" => messages.session = Some(session("other")),
                "leaf" => messages.active_leaf_id = Some("other".into()),
                "cursor" => messages.next_before_entry_id = Some("entry-2".into()),
                _ => {}
            }
            reduce(&mut state, UiAction::BackendEvent(event), &mut ids).unwrap();
            let effects = reduce(
                &mut state,
                UiAction::BackendEvent(finished(
                    "get_messages-2",
                    "get_messages",
                    failure != "failure",
                )),
                &mut ids,
            )
            .unwrap();
            assert!(
                effects
                    .iter()
                    .any(|effect| matches!(effect, UiEffect::Notice(_)))
            );
            assert!(state.session_operation.is_none());
            assert!(state.input_ready);
            assert_eq!(state.transcript.entries().len(), 1);
            assert_eq!(state.transcript.entries()[0].content, "existing");
        }
    }

    #[test]
    fn catalog_preserves_backend_order_and_opens_after_both_correlated_events() {
        let mut state = UiState::unconfigured();
        let mut ids = DeterministicIds::default();
        reduce(&mut state, UiAction::LoadSessionCatalog, &mut ids).unwrap();
        let sessions = vec![
            SessionSummary {
                session_id: "second".into(),
                session_path: "/sessions/second.jsonl".into(),
                name: None,
                updated_at: "later".into(),
                entry_count: 2,
            },
            SessionSummary {
                session_id: "first".into(),
                session_path: "/sessions/first.jsonl".into(),
                name: None,
                updated_at: "earlier".into(),
                entry_count: 1,
            },
        ];
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::SessionsReported {
                command_id: "get_sessions-1".into(),
                navigation: CatalogNavigation::default(),
                sessions: sessions.clone(),
                selected_session: Some(session("first")),
            }),
            &mut ids,
        )
        .unwrap();
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(finished("get_sessions-1", "get_sessions", true)),
            &mut ids,
        )
        .unwrap();
        assert!(matches!(
            effects.as_slice(),
            [UiEffect::ShowSessionPicker { sessions: shown, selected_session_id: Some(selected), .. }, ..]
                if shown == &sessions && selected == "first"
        ));
        assert!(state.input_ready);
    }

    #[test]
    fn selection_failure_preserves_old_content_but_committed_hydration_failure_clears_it() {
        let mut state = UiState::unconfigured();
        state.selected_session = Some(session("old"));
        state.transcript.append_prompt("old content".into());
        state.last_command_error = Some("old session's failure".into());
        let before = state.clone();
        let mut ids = DeterministicIds::default();
        reduce(
            &mut state,
            UiAction::SelectSession {
                session_id: "new".into(),
            },
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::SessionSelected {
                command_id: "select_session-1".into(),
                session: session("new"),
            }),
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(finished("select_session-1", "select_session", false)),
            &mut ids,
        )
        .unwrap();
        assert_eq!(state.selected_session, before.selected_session);
        assert_eq!(state.transcript, before.transcript);
        assert!(
            state.last_command_error.is_some(),
            "a failed switch keeps it"
        );

        reduce(
            &mut state,
            UiAction::SelectSession {
                session_id: "new".into(),
            },
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::SessionSelected {
                command_id: "select_session-2".into(),
                session: session("new"),
            }),
            &mut ids,
        )
        .unwrap();
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(finished("select_session-2", "select_session", true)),
            &mut ids,
        )
        .unwrap();
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, UiEffect::ReplaceTranscript))
        );
        assert_eq!(state.selected_session, Some(session("new")));
        assert!(state.transcript.entries().is_empty());
        assert_eq!(
            state.last_command_error, None,
            "the resumed session starts clean"
        );
        reduce(
            &mut state,
            UiAction::BackendEvent(finished("get_messages-1", "get_messages", false)),
            &mut ids,
        )
        .unwrap();
        assert_eq!(state.selected_session, Some(session("new")));
        assert!(state.transcript.entries().is_empty());
        assert!(state.input_ready);
    }

    #[test]
    fn selection_hydration_rejects_a_correlated_wrong_session_report() {
        let mut state = UiState::unconfigured();
        let mut ids = DeterministicIds::default();
        reduce(
            &mut state,
            UiAction::SelectSession {
                session_id: "new".into(),
            },
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::SessionSelected {
                command_id: "select_session-1".into(),
                session: session("new"),
            }),
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(finished("select_session-1", "select_session", true)),
            &mut ids,
        )
        .unwrap();

        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(history(
                "get_messages-1",
                Some(session("wrong")),
                "wrong content",
            )),
            &mut ids,
        )
        .unwrap();

        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, UiEffect::Notice(_)))
        );
        assert!(state.session_operation.is_none());
        assert!(state.input_ready);
        assert!(state.transcript.entries().is_empty());
    }

    #[test]
    fn new_session_is_transactional_and_never_hydrates() {
        let mut state = UiState::unconfigured();
        state.selected_session = Some(session("old"));
        state.transcript.append_prompt("old content".into());
        state.last_command_error = Some("old session's failure".into());
        let before = state.clone();
        let mut ids = DeterministicIds::default();
        reduce(&mut state, UiAction::NewSession, &mut ids).unwrap();
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(finished("new_session-1", "new_session", false)),
            &mut ids,
        )
        .unwrap();
        assert_eq!(state.selected_session, before.selected_session);
        assert_eq!(state.transcript, before.transcript);
        // A failed `/new` keeps the old session, and its failure with it.
        assert!(state.last_command_error.is_some());
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, UiEffect::Notice(_)))
        );

        reduce(&mut state, UiAction::NewSession, &mut ids).unwrap();
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(finished("new_session-2", "new_session", true)),
            &mut ids,
        )
        .unwrap();
        assert!(state.selected_session.is_none());
        assert!(state.transcript.entries().is_empty());
        assert_eq!(
            state.last_command_error, None,
            "the new session starts clean"
        );
        assert!(effects.iter().any(|effect| {
            command_value(effect).is_some_and(|command| command["type"] == "get_queue_state")
        }));
        // Images restored from the old session may not be in the new one's store.
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, UiEffect::DropStoredImages))
        );
    }

    fn connection_catalog(label: &str, source: &str) -> ConnectionCatalogSnapshot {
        ConnectionCatalogSnapshot {
            providers: vec![wisp_protocol::events::ConnectionProviderSnapshot {
                id: "openai".into(),
                label: label.into(),
                methods: vec![wisp_protocol::events::ConnectionMethodSnapshot {
                    provider: "openai".into(),
                    label: "API key".into(),
                    kind: "api_key".into(),
                    source: source.into(),
                    environment_variable: Some("OPENAI_API_KEY".into()),
                    oauth_expires_at: None,
                    has_stored_credential: source == "stored",
                }],
            }],
        }
    }

    #[test]
    fn startup_and_refresh_commit_only_matching_connection_reports_and_finishes() {
        let old = connection_catalog("Old", "missing");
        let fresh = connection_catalog("Fresh", "environment");
        let mut startup = UiState::unconfigured();
        startup.connection_catalog = old.clone();
        let mut ids = DeterministicIds::default();
        let effects = reduce(&mut startup, UiAction::StartupHydration, &mut ids).unwrap();
        assert!(effects.iter().any(|effect| {
            command_value(effect).is_some_and(|command| command["type"] == "get_messages")
        }));
        let effects = reduce(&mut startup, UiAction::LoadConnectionCatalog, &mut ids).unwrap();
        assert!(effects.iter().any(|effect| {
            command_value(effect).is_some_and(|command| command["type"] == "get_connection_catalog")
        }));

        for finish_first in [false, true] {
            let mut state = UiState::unconfigured();
            state.connection_catalog = old.clone();
            let mut ids = DeterministicIds::default();
            reduce(&mut state, UiAction::LoadConnectionCatalog, &mut ids).unwrap();
            let report = BackendEvent::ConnectionCatalogReported {
                command_id: "get_connection_catalog-1".into(),
                catalog: fresh.clone(),
            };
            let finished = finished("get_connection_catalog-1", "get_connection_catalog", true);
            let events = if finish_first {
                [finished, report]
            } else {
                [report, finished]
            };
            reduce(
                &mut state,
                UiAction::BackendEvent(BackendEvent::ConnectionCatalogReported {
                    command_id: "stale".into(),
                    catalog: connection_catalog("Stale", "stored"),
                }),
                &mut ids,
            )
            .unwrap();
            assert_eq!(state.connection_catalog, old);
            reduce(
                &mut state,
                UiAction::BackendEvent(events[0].clone()),
                &mut ids,
            )
            .unwrap();
            assert_eq!(state.connection_catalog, old);
            let effects = reduce(
                &mut state,
                UiAction::BackendEvent(events[1].clone()),
                &mut ids,
            )
            .unwrap();
            assert_eq!(state.connection_catalog, fresh);
            assert!(effects.iter().any(|effect| matches!(
                effect,
                UiEffect::ConnectionCatalogUpdated(catalog) if catalog == &fresh
            )));
        }

        let mut state = UiState::unconfigured();
        let mut ids = DeterministicIds::default();
        reduce(&mut state, UiAction::LoadConnectionCatalog, &mut ids).unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::ConnectionCatalogReported {
                command_id: "get_connection_catalog-1".into(),
                catalog: fresh.clone(),
            }),
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(finished(
                "get_connection_catalog-1",
                "get_connection_catalog",
                true,
            )),
            &mut ids,
        )
        .unwrap();
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::ProjectConfigApplied {
                provider: "openai".into(),
                model: None,
                effort: None,
            }),
            &mut ids,
        )
        .unwrap();
        assert!(effects.iter().any(|effect| {
            command_value(effect).is_some_and(|command| {
                command["type"] == "get_connection_catalog"
                    && command["id"] == "get_connection_catalog-2"
            })
        }));

        // Foreign finishes do not capture or overwrite the active catalog operation,
        // and only the first report and first finish are kept.
        let mut state = UiState::new("fake".into(), None, None);
        state.connection_catalog = old.clone();
        let mut ids = DeterministicIds::default();
        reduce(&mut state, UiAction::LoadConnectionCatalog, &mut ids).unwrap();
        reduce(&mut state, UiAction::Submit("run".into()), &mut ids).unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(finished("prompt-1", "get_connection_catalog", false)),
            &mut ids,
        )
        .unwrap();
        assert!(state.current_command.is_some());
        assert!(state.connection_operation.is_some());
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(finished("prompt-1", "prompt", true)),
            &mut ids,
        )
        .unwrap();
        assert!(state.current_command.is_none());
        assert!(!effects.is_empty());
        reduce(
            &mut state,
            UiAction::BackendEvent(finished("get_connection_catalog-1", "prompt", false)),
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::ConnectionCatalogReported {
                command_id: "get_connection_catalog-1".into(),
                catalog: fresh.clone(),
            }),
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::ConnectionCatalogReported {
                command_id: "get_connection_catalog-1".into(),
                catalog: connection_catalog("Duplicate", "stored"),
            }),
            &mut ids,
        )
        .unwrap();
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(finished(
                "get_connection_catalog-1",
                "get_connection_catalog",
                true,
            )),
            &mut ids,
        )
        .unwrap();
        assert_eq!(state.connection_catalog, fresh);
        assert!(effects.iter().any(|effect| matches!(
            effect,
            UiEffect::ConnectionCatalogUpdated(catalog) if catalog == &fresh
        )));

        let mut state = UiState::unconfigured();
        state.connection_catalog = old.clone();
        let mut ids = DeterministicIds::default();
        reduce(&mut state, UiAction::LoadConnectionCatalog, &mut ids).unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(finished(
                "get_connection_catalog-1",
                "get_connection_catalog",
                true,
            )),
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(finished(
                "get_connection_catalog-1",
                "get_connection_catalog",
                false,
            )),
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::ConnectionCatalogReported {
                command_id: "get_connection_catalog-1".into(),
                catalog: fresh.clone(),
            }),
            &mut ids,
        )
        .unwrap();
        assert_eq!(state.connection_catalog, fresh);
    }

    #[test]
    fn successful_connection_mutations_finish_without_a_catalog_report() {
        let actions = [
            (
                UiAction::StoreApiKey {
                    provider: "openai".into(),
                    api_key: ApiKey::new("secret".into()).unwrap(),
                },
                "store_api_key-1",
                "store_api_key",
            ),
            (
                UiAction::DisconnectProvider {
                    provider: "openai".into(),
                },
                "disconnect_provider-1",
                "disconnect_provider",
            ),
        ];

        for (action, command_id, command_type) in actions {
            let mut state = UiState::unconfigured();
            state.connection_catalog = connection_catalog("Stale", "stored");
            let mut ids = DeterministicIds::default();
            reduce(&mut state, action, &mut ids).unwrap();

            let effects = reduce(
                &mut state,
                UiAction::BackendEvent(finished(command_id, command_type, true)),
                &mut ids,
            )
            .unwrap();

            assert!(state.connection_operation.is_none());
            assert!(state.connection_catalog.providers.is_empty());
            assert!(effects.iter().any(|effect| matches!(
                effect,
                UiEffect::ConnectionCatalogUpdated(catalog) if catalog.providers.is_empty()
            )));
            assert!(effects.iter().any(|effect| matches!(
                effect,
                UiEffect::Notice(notice)
                    if notice
                        == "Credentials updated, but connection status could not be refreshed."
            )));
        }

        let mut state = UiState::unconfigured();
        state.connection_catalog = connection_catalog("Stale", "stored");
        let mut ids = DeterministicIds::default();
        reduce(
            &mut state,
            UiAction::BeginDeviceCode {
                provider: "openai-codex".into(),
            },
            &mut ids,
        )
        .unwrap();
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(finished("begin_device_code-1", "begin_device_code", true)),
            &mut ids,
        )
        .unwrap();

        assert!(state.connection_operation.is_none());
        assert!(state.connection_catalog.providers.is_empty());
        assert!(effects.iter().any(|effect| matches!(
            effect,
            UiEffect::ConnectionCatalogUpdated(catalog) if catalog.providers.is_empty()
        )));
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, UiEffect::FinishDeviceCode))
        );
        assert!(effects.iter().any(|effect| matches!(
            effect,
            UiEffect::Notice(notice)
                if notice
                    == "Connected: openai-codex. Connection status could not be refreshed."
        )));
    }

    #[test]
    fn project_config_applied_defers_catalog_reload_during_device_login() {
        let mut state = UiState::unconfigured();
        let mut ids = DeterministicIds::default();
        reduce(
            &mut state,
            UiAction::BeginDeviceCode {
                provider: "openai-codex".into(),
            },
            &mut ids,
        )
        .unwrap();

        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::ProjectConfigApplied {
                provider: "openai".into(),
                model: None,
                effort: None,
            }),
            &mut ids,
        )
        .unwrap();
        assert!(state.connection_catalog_reload_pending);
        let commands: Vec<_> = effects.iter().filter_map(command_value).collect();
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0]["type"], "get_model_catalog");
        assert_eq!(commands[1]["type"], "get_commands");

        let challenge = DeviceCodeChallenge {
            provider: "openai-codex".into(),
            verification_uri: "https://example.test/device".into(),
            user_code: "ABCD".into(),
        };
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::DeviceCodeReported {
                command_id: "begin_device_code-1".into(),
                challenge: challenge.clone(),
            }),
            &mut ids,
        )
        .unwrap();
        assert!(effects.iter().any(|effect| matches!(
            effect,
            UiEffect::ShowDeviceCode(received) if received == &challenge
        )));

        let effects = reduce(&mut state, UiAction::CancelDeviceCode, &mut ids).unwrap();
        assert_eq!(
            command_value(&effects[0]).unwrap(),
            serde_json::json!({
                "type": "cancel",
                "id": "cancel-1",
                "target_id": "begin_device_code-1",
            })
        );

        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(finished("begin_device_code-1", "begin_device_code", false)),
            &mut ids,
        )
        .unwrap();
        assert!(!state.connection_catalog_reload_pending);
        assert!(effects.iter().any(|effect| {
            command_value(effect).is_some_and(|command| {
                command["type"] == "get_connection_catalog"
                    && command["id"] == "get_connection_catalog-1"
            })
        }));
    }

    #[test]
    fn connection_secrets_are_redacted_and_device_progress_is_monotonic() {
        let secret = "key-do-not-retain";
        let action = UiAction::StoreApiKey {
            provider: "openai".into(),
            api_key: ApiKey::new(secret.into()).unwrap(),
        };
        assert!(!format!("{action:?}").contains(secret));
        let mut state = UiState::unconfigured();
        let mut ids = DeterministicIds::default();
        let effects = reduce(&mut state, action, &mut ids).unwrap();
        assert!(matches!(
            effects.first(),
            Some(UiEffect::SendSecretCommand(_))
        ));
        assert!(!format!("{state:?}").contains(secret));
        assert!(!format!("{effects:?}").contains(secret));
        assert!(state.transcript.entries().is_empty());

        let effects = reduce(
            &mut state,
            UiAction::BeginDeviceCode {
                provider: "openai-codex".into(),
            },
            &mut ids,
        )
        .unwrap();
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, UiEffect::Notice(_)))
        );

        let mut device = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();
        reduce(
            &mut device,
            UiAction::BeginDeviceCode {
                provider: "openai-codex".into(),
            },
            &mut ids,
        )
        .unwrap();
        reduce(&mut device, UiAction::Submit("run".into()), &mut ids).unwrap();
        reduce(
            &mut device,
            UiAction::BackendEvent(finished("prompt-1", "begin_device_code", false)),
            &mut ids,
        )
        .unwrap();
        assert!(device.current_command.is_some());
        assert!(device.connection_operation.is_some());
        let effects = reduce(
            &mut device,
            UiAction::BackendEvent(finished("prompt-1", "prompt", true)),
            &mut ids,
        )
        .unwrap();
        assert!(device.current_command.is_none());
        assert!(!effects.is_empty());
        reduce(
            &mut device,
            UiAction::BackendEvent(finished("begin_device_code-1", "prompt", false)),
            &mut ids,
        )
        .unwrap();
        let challenge = DeviceCodeChallenge {
            provider: "openai-codex".into(),
            verification_uri: "https://example.test/device".into(),
            user_code: "ABCD".into(),
        };
        assert!(
            reduce(
                &mut device,
                UiAction::BackendEvent(BackendEvent::DeviceCodeReported {
                    command_id: "begin_device_code-1".into(),
                    challenge: DeviceCodeChallenge {
                        provider: "openai".into(),
                        ..challenge.clone()
                    },
                }),
                &mut ids,
            )
            .unwrap()
            .is_empty()
        );
        let effects = reduce(
            &mut device,
            UiAction::BackendEvent(BackendEvent::DeviceCodeReported {
                command_id: "begin_device_code-1".into(),
                challenge: challenge.clone(),
            }),
            &mut ids,
        )
        .unwrap();
        assert!(effects.iter().any(|effect| matches!(
            effect,
            UiEffect::ShowDeviceCode(received) if received == &challenge
        )));
        assert!(
            reduce(
                &mut device,
                UiAction::BackendEvent(BackendEvent::DeviceCodeReported {
                    command_id: "begin_device_code-1".into(),
                    challenge: DeviceCodeChallenge {
                        user_code: "LATE".into(),
                        ..challenge
                    },
                }),
                &mut ids,
            )
            .unwrap()
            .is_empty()
        );
        let progress = DeviceCodeProgress {
            provider: "openai-codex".into(),
            attempt: 2,
        };
        assert!(reduce(
            &mut device,
            UiAction::BackendEvent(BackendEvent::DeviceCodeProgress {
                command_id: "begin_device_code-1".into(),
                progress: progress.clone(),
            }),
            &mut ids,
        )
        .unwrap()
        .iter()
        .any(|effect| matches!(effect, UiEffect::DeviceCodeProgress(received) if received == &progress)));
        assert!(
            reduce(
                &mut device,
                UiAction::BackendEvent(BackendEvent::DeviceCodeProgress {
                    command_id: "begin_device_code-1".into(),
                    progress,
                }),
                &mut ids,
            )
            .unwrap()
            .is_empty()
        );
        assert!(
            reduce(
                &mut device,
                UiAction::BackendEvent(BackendEvent::DeviceCodeProgress {
                    command_id: "stale".into(),
                    progress: DeviceCodeProgress {
                        provider: "openai-codex".into(),
                        attempt: 3,
                    },
                }),
                &mut ids,
            )
            .unwrap()
            .is_empty()
        );
        let effects = reduce(&mut device, UiAction::CancelDeviceCode, &mut ids).unwrap();
        assert_eq!(
            command_value(&effects[0]).unwrap(),
            serde_json::json!({
                "type": "cancel",
                "id": "cancel-1",
                "target_id": "begin_device_code-1",
            })
        );
        let effects = reduce(
            &mut device,
            UiAction::BackendEvent(finished("begin_device_code-1", "begin_device_code", false)),
            &mut ids,
        )
        .unwrap();
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, UiEffect::FinishDeviceCode))
        );
        assert!(effects.iter().any(|effect| matches!(
            effect,
            UiEffect::Notice(notice) if notice == "Device login cancelled."
        )));

        // Device login commits the first catalog report and first finish.
        let fresh = connection_catalog("Fresh", "stored");
        let mut device = UiState::unconfigured();
        let mut ids = DeterministicIds::default();
        reduce(
            &mut device,
            UiAction::BeginDeviceCode {
                provider: "openai-codex".into(),
            },
            &mut ids,
        )
        .unwrap();
        let report = BackendEvent::ConnectionCatalogReported {
            command_id: "begin_device_code-1".into(),
            catalog: fresh.clone(),
        };
        let duplicate = BackendEvent::ConnectionCatalogReported {
            command_id: "begin_device_code-1".into(),
            catalog: connection_catalog("Duplicate", "stored"),
        };
        let ok_finish = finished("begin_device_code-1", "begin_device_code", true);
        let late_fail = finished("begin_device_code-1", "begin_device_code", false);
        reduce(&mut device, UiAction::BackendEvent(report), &mut ids).unwrap();
        reduce(&mut device, UiAction::BackendEvent(duplicate), &mut ids).unwrap();
        let effects = reduce(&mut device, UiAction::BackendEvent(ok_finish), &mut ids).unwrap();
        assert!(device.connection_operation.is_none());
        assert_eq!(device.connection_catalog, fresh);
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, UiEffect::FinishDeviceCode))
        );
        assert!(effects.iter().any(|effect| matches!(
            effect,
            UiEffect::Notice(notice) if notice == "Connected: openai-codex"
        )));
        assert!(
            reduce(&mut device, UiAction::BackendEvent(late_fail), &mut ids)
                .unwrap()
                .is_empty()
        );

        let mut device = UiState::unconfigured();
        let mut ids = DeterministicIds::default();
        reduce(
            &mut device,
            UiAction::BeginDeviceCode {
                provider: "openai-codex".into(),
            },
            &mut ids,
        )
        .unwrap();
        if let Some(ConnectionOperation::DeviceCode {
            ref mut completion, ..
        }) = device.connection_operation
        {
            *completion = Some(SessionCompletion {
                ok: true,
                error: None,
            });
        }
        let effects = reduce(
            &mut device,
            UiAction::BackendEvent(BackendEvent::ConnectionCatalogReported {
                command_id: "begin_device_code-1".into(),
                catalog: fresh.clone(),
            }),
            &mut ids,
        )
        .unwrap();
        assert!(device.connection_operation.is_none());
        assert_eq!(device.connection_catalog, fresh);
        assert!(effects.iter().any(|effect| matches!(
            effect,
            UiEffect::Notice(notice) if notice == "Connected: openai-codex"
        )));

        let mut device = UiState::unconfigured();
        if let ConnectionOperation::DeviceCode {
            ref mut completion, ..
        } = *device
            .connection_operation
            .insert(ConnectionOperation::DeviceCode {
                command_id: "begin_device_code-1".into(),
                provider: "openai-codex".into(),
                report: None,
                challenge: None,
                progress: None,
                completion: Some(SessionCompletion {
                    ok: true,
                    error: None,
                }),
                cancel_requested: false,
            })
        {
            assert!(completion.is_some());
        }
        let effects = reduce(
            &mut device,
            UiAction::BackendEvent(finished("begin_device_code-1", "begin_device_code", false)),
            &mut ids,
        )
        .unwrap();
        assert!(effects.iter().any(|effect| matches!(
            effect,
            UiEffect::Notice(notice)
                if notice
                    == "Connected: openai-codex. Connection status could not be refreshed."
        )));
    }

    #[test]
    fn session_commands_during_history_requests_return_a_notice() {
        let mut state = UiState::new("fake".into(), None, None);
        state.history_request = Some(HistoryRequest {
            command_id: "history-1".into(),
            kind: HistoryRequestKind::Latest,
            active_leaf_may_advance: false,
            report: None,
            completion: None,
        });
        let mut ids = DeterministicIds::default();

        let effects = reduce(&mut state, UiAction::Submit("keep me".into()), &mut ids).unwrap();
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, UiEffect::Notice(_)))
        );
        assert!(
            effects
                .iter()
                .all(|effect| !matches!(effect, UiEffect::SendCommand(_)))
        );
        assert!(state.current_command.is_none());
        assert!(state.transcript.entries().is_empty());

        for action in [UiAction::LoadSessionCatalog, UiAction::NewSession] {
            let effects = reduce(&mut state, action, &mut ids).unwrap();
            assert!(
                effects
                    .iter()
                    .any(|effect| matches!(effect, UiEffect::Notice(_)))
            );
            assert!(
                effects
                    .iter()
                    .all(|effect| !matches!(effect, UiEffect::SendCommand(_)))
            );
            assert!(state.session_operation.is_none());
            assert!(state.history_request.is_some());
        }
    }

    #[test]
    fn oversized_session_ids_do_not_mutate_state_and_a_later_request_is_recoverable() {
        let mut state = UiState::unconfigured();
        let before = state.clone();
        let mut ids = DeterministicIds::default();
        let effects = reduce(
            &mut state,
            UiAction::SelectSession {
                session_id: "x".repeat(SESSION_ID_MAX_BYTES + 1),
            },
            &mut ids,
        )
        .unwrap();
        assert_eq!(state, before);
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, UiEffect::Notice(_)))
        );
        let effects = reduce(
            &mut state,
            UiAction::SelectSession {
                session_id: "valid".into(),
            },
            &mut ids,
        )
        .unwrap();
        assert_eq!(
            command_value(&effects[0]).unwrap()["type"],
            "select_session"
        );
    }

    fn recovery_page(
        state: &mut UiState,
        ids: &mut DeterministicIds,
        command: &str,
        origins: &[&str],
        next: Option<&str>,
    ) -> Vec<UiEffect> {
        reduce(
            state,
            UiAction::BackendEvent(finished(command, "get_messages", true)),
            ids,
        )
        .unwrap();
        let report = recovery_report(
            command,
            origins,
            next,
            state.history.session.clone(),
            state.history.active_leaf_id.clone(),
        );
        reduce(state, UiAction::BackendEvent(report), ids).unwrap()
    }

    fn recovery_report(
        command: &str,
        origins: &[&str],
        next: Option<&str>,
        session: Option<SessionIdentity>,
        active_leaf_id: Option<String>,
    ) -> BackendEvent {
        let mut transcript = SharedTranscript::default();
        for origin in origins {
            let start = transcript.entries().len();
            transcript.append_prompt((*origin).into());
            transcript.mark_history_entries(start, origin);
        }
        BackendEvent::MessagesReported {
            command_id: command.into(),
            messages: SessionMessages {
                source_messages: Default::default(),
                session,
                active_leaf_id,
                truncated: next.is_some(),
                stream_before_entry_id: None,
                next_before_entry_id: next.map(str::to_owned),
                next_after_entry_id: None,
                durable_entry_ids: origins.iter().map(|origin| (*origin).into()).collect(),
                exact_tool_result: None,
                transcript,
            },
        }
    }

    /// 1,202 live prompts, enough that retention evicts the oldest into a gap.
    fn evicted_live_history() -> UiState {
        let mut state = UiState::new("fake".into(), None, None);
        for index in 0..1_202 {
            let target = state.transcript.append_prompt(format!("message-{index}"));
            state
                .transcript
                .add_live_origin(target, &format!("message-{index}"));
        }
        state.transcript.enforce_live_retention(None);
        state
    }

    fn rejected(effects: &[UiEffect]) -> bool {
        effects
            .iter()
            .any(|effect| matches!(effect, UiEffect::HistoryRequestFailed))
    }

    fn history_notice(effects: &[UiEffect]) -> Option<&str> {
        effects.iter().find_map(|effect| match effect {
            UiEffect::Notice(text) => Some(text.as_str()),
            _ => None,
        })
    }

    #[test]
    fn recovery_rejects_a_page_from_another_session() {
        let mut state = evicted_live_history();
        let before = state.transcript.clone();
        let mut ids = DeterministicIds::default();
        reduce(&mut state, UiAction::RecoverLiveHistory, &mut ids).unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(finished("get_messages-1", "get_messages", true)),
            &mut ids,
        )
        .unwrap();
        let report = recovery_report(
            "get_messages-1",
            &["message-1"],
            None,
            Some(session("other")),
            None,
        );
        let effects = reduce(&mut state, UiAction::BackendEvent(report), &mut ids).unwrap();

        assert!(rejected(&effects), "{effects:?}");
        assert_eq!(state.transcript, before);
    }

    #[test]
    fn recovery_rejects_a_next_cursor_outside_its_page() {
        let mut state = evicted_live_history();
        let mut ids = DeterministicIds::default();
        reduce(&mut state, UiAction::RecoverLiveHistory, &mut ids).unwrap();
        recovery_page(&mut state, &mut ids, "get_messages-1", &["message-1"], None);
        reduce(&mut state, UiAction::RecoverLiveHistory, &mut ids).unwrap();
        let before = state.transcript.clone();

        let effects = recovery_page(
            &mut state,
            &mut ids,
            "get_messages-2",
            &["message-0"],
            Some("unrelated-entry"),
        );

        assert!(rejected(&effects), "{effects:?}");
        assert_eq!(state.transcript, before);
    }

    #[test]
    fn recovery_waits_for_terminal_retries_failure_and_rejects_nonadvancing_pages() {
        let mut state = UiState::new("fake".into(), None, None);
        for index in 0..1_202 {
            let target = state.transcript.append_prompt(format!("message-{index}"));
            state
                .transcript
                .add_live_origin(target, &format!("message-{index}"));
        }
        state.transcript.enforce_live_retention(None);
        let before = state.transcript.clone();
        let mut ids = DeterministicIds::default();
        reduce(&mut state, UiAction::RecoverLiveHistory, &mut ids).unwrap();
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(finished("get_messages-1", "get_messages", false)),
            &mut ids,
        )
        .unwrap();
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, UiEffect::HistoryRequestFailed))
        );
        assert_eq!(state.transcript, before);
        reduce(&mut state, UiAction::RecoverLiveHistory, &mut ids).unwrap();
        recovery_page(&mut state, &mut ids, "get_messages-2", &["message-1"], None);
        assert_eq!(
            state
                .transcript
                .live_history_gap()
                .unwrap()
                .cursor
                .as_deref(),
            Some("message-1")
        );
        reduce(&mut state, UiAction::RecoverLiveHistory, &mut ids).unwrap();
        let before = state.transcript.clone();
        let effects = recovery_page(
            &mut state,
            &mut ids,
            "get_messages-3",
            &["message-0"],
            Some("message-1"),
        );
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, UiEffect::HistoryRequestFailed))
        );
        assert_eq!(state.transcript, before);
        assert!(state.history_request.is_none());
        reduce(&mut state, UiAction::RecoverLiveHistory, &mut ids).unwrap();
        recovery_page(&mut state, &mut ids, "get_messages-4", &["message-0"], None);
        assert!(state.transcript.live_history_gap().is_none());
        assert_eq!(state.transcript.entries().len(), 1_202);
    }

    #[test]
    fn recovery_retains_new_pages_when_the_historical_prefix_is_full() {
        let mut state = UiState::new("fake".into(), None, None);
        for index in 0..TUI_TRANSCRIPT_RETAINED_ENTRY_LIMIT {
            let origin = format!("prefix-{index}");
            let start = state.transcript.entries().len();
            state.transcript.append_prompt(origin.clone());
            state.transcript.mark_history_entries(start, &origin);
            state.history.represented_durable_entry_order.push(origin);
        }
        state.history.oldest_cursor = Some("prefix-0".into());
        for index in 0..1_202 {
            let target = state.transcript.append_prompt(format!("message-{index}"));
            state
                .transcript
                .add_live_origin(target, &format!("message-{index}"));
        }
        state.transcript.enforce_live_retention(None);
        let mut ids = DeterministicIds::default();
        reduce(&mut state, UiAction::RecoverLiveHistory, &mut ids).unwrap();
        recovery_page(&mut state, &mut ids, "get_messages-1", &["message-1"], None);
        assert!(
            state
                .transcript
                .entries()
                .iter()
                .any(|entry| entry.content == "message-1")
        );
        assert_eq!(state.history.oldest_cursor.as_deref(), Some("prefix-0"));
        reduce(&mut state, UiAction::RecoverLiveHistory, &mut ids).unwrap();
        recovery_page(
            &mut state,
            &mut ids,
            "get_messages-2",
            &["message-0"],
            Some("message-0"),
        );
        assert!(state.transcript.live_history_gap().is_none());
        assert_eq!(state.history.oldest_cursor.as_deref(), Some("prefix-0"));
        assert!(
            state
                .transcript
                .entries()
                .iter()
                .any(|entry| entry.content == "message-0")
        );
        assert_eq!(
            &state.history.represented_durable_entry_order[TUI_TRANSCRIPT_RETAINED_ENTRY_LIMIT..],
            ["message-0", "message-1"]
        );
    }

    #[test]
    fn recovery_inserts_a_later_interior_gap_in_durable_order() {
        let mut state = UiState::new("fake".into(), None, None);
        let mut protected = None;
        for index in 0..1_203 {
            let target = state.transcript.append_prompt(format!("message-{index}"));
            state
                .transcript
                .add_live_origin(target, &format!("message-{index}"));
            if index == 1 {
                protected = Some(target);
            }
        }
        state.transcript.enforce_live_retention(protected);
        let mut ids = DeterministicIds::default();
        reduce(&mut state, UiAction::RecoverLiveHistory, &mut ids).unwrap();
        recovery_page(&mut state, &mut ids, "get_messages-1", &["message-3"], None);
        reduce(&mut state, UiAction::RecoverLiveHistory, &mut ids).unwrap();
        recovery_page(
            &mut state,
            &mut ids,
            "get_messages-2",
            &["message-0", "message-1", "message-2"],
            None,
        );
        let target = state.transcript.append_prompt("new".into());
        state.transcript.add_live_origin(target, "new");
        state.transcript.enforce_live_retention(None);
        reduce(&mut state, UiAction::RecoverLiveHistory, &mut ids).unwrap();
        recovery_page(&mut state, &mut ids, "get_messages-3", &["message-1"], None);
        assert!(state.transcript.live_history_gap().is_none());
        assert_eq!(
            state.history.represented_durable_entry_order,
            ["message-0", "message-1", "message-2", "message-3"]
        );
    }

    #[test]
    fn recovery_updates_the_cursor_when_its_page_crosses_a_resumed_prefix() {
        let mut state = UiState::new("fake".into(), None, None);
        state.transcript.append_prompt("prefix".into());
        state.transcript.mark_history_entries(0, "prefix");
        state.history.oldest_cursor = Some("prefix".into());
        state.history.represented_durable_entry_order = vec!["prefix".into()];
        for index in 0..1_202 {
            let target = state.transcript.append_prompt(format!("message-{index}"));
            state
                .transcript
                .add_live_origin(target, &format!("message-{index}"));
        }
        state.transcript.enforce_live_retention(None);
        let mut ids = DeterministicIds::default();
        reduce(&mut state, UiAction::RecoverLiveHistory, &mut ids).unwrap();
        recovery_page(&mut state, &mut ids, "get_messages-1", &["message-1"], None);
        reduce(&mut state, UiAction::RecoverLiveHistory, &mut ids).unwrap();
        recovery_page(
            &mut state,
            &mut ids,
            "get_messages-2",
            &["before-prefix", "prefix", "message-0"],
            Some("before-prefix"),
        );
        assert!(state.transcript.live_history_gap().is_none());
        assert_eq!(
            state.history.oldest_cursor.as_deref(),
            Some("before-prefix")
        );
        let effects = reduce(&mut state, UiAction::LoadOlderHistory, &mut ids).unwrap();
        assert_eq!(
            effects.iter().find_map(command_value).unwrap()["before_entry_id"],
            "before-prefix"
        );
    }

    #[test]
    fn evicted_live_history_can_load_without_an_older_cursor() {
        let mut state = UiState::new("fake".into(), None, None);
        let selected = session("active");
        state.selected_session = Some(selected.clone());
        state.history.session = Some(selected);
        for index in 0..1_202 {
            let target = state.transcript.append_prompt("same text".into());
            state
                .transcript
                .add_live_origin(target, &format!("message-{index}"));
        }
        assert!(state.transcript.enforce_live_retention(None));
        assert!(state.history.oldest_cursor.is_none());
        let effects = reduce(
            &mut state,
            UiAction::RecoverLiveHistory,
            &mut DeterministicIds::default(),
        )
        .unwrap();
        let request = effects
            .iter()
            .find_map(command_value)
            .expect("upward navigation must recover live eviction");
        assert_eq!(request["entry_ids"], serde_json::json!(["message-1"]));
        assert_eq!(request["full_content"], false);
    }

    #[test]
    fn older_history_waits_for_both_events_and_allows_the_active_leaf_to_advance() {
        let selected = session("active");
        let mut state = UiState::new("fake".into(), None, None);
        state.selected_session = Some(selected.clone());
        state.history.session = Some(selected.clone());
        state.history.active_leaf_id = Some("old-leaf".into());
        state.history.oldest_cursor = Some("current-entry".into());
        state
            .history
            .represented_durable_entry_ids
            .insert("current-entry".into());
        state.transcript.append_prompt("current".into());
        state.transcript.mark_history_entries(0, "current-entry");
        let current_id = state.transcript.entries()[0].id;
        state.current_command = Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        });
        let mut ids = DeterministicIds::default();

        let effects = reduce(&mut state, UiAction::LoadOlderHistory, &mut ids).unwrap();
        let command = command_value(&effects[0]).unwrap();
        assert_eq!(command["before_entry_id"], "current-entry");
        assert_eq!(command["allow_during_prompt"], true);

        assert!(
            reduce(
                &mut state,
                UiAction::BackendEvent(finished("get_messages-1", "get_messages", true)),
                &mut ids,
            )
            .unwrap()
            .is_empty()
        );
        assert!(state.history_request.is_some());

        let mut older = SharedTranscript::default();
        older.append_prompt("older".into());
        older.mark_history_entries(0, "older-entry");
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::MessagesReported {
                command_id: "get_messages-1".into(),
                messages: SessionMessages {
                    source_messages: Default::default(),
                    session: Some(selected),
                    active_leaf_id: Some("new-leaf".into()),
                    truncated: true,
                    stream_before_entry_id: None,
                    next_before_entry_id: Some("older-entry".into()),
                    next_after_entry_id: None,
                    durable_entry_ids: vec!["older-entry".into()],
                    exact_tool_result: None,
                    transcript: older,
                },
            }),
            &mut ids,
        )
        .unwrap();

        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, UiEffect::HistoryWindowChanged { .. }))
        );
        assert!(state.history_request.is_none());
        assert_eq!(state.history.active_leaf_id.as_deref(), Some("new-leaf"));
        assert_eq!(state.history.oldest_cursor.as_deref(), Some("older-entry"));
        assert_eq!(state.transcript.entries().len(), 2);
        assert_eq!(state.transcript.entries()[0].content, "older");
        assert_eq!(state.transcript.entries()[1].content, "current");
        assert_eq!(state.transcript.entries()[1].id, current_id);
    }

    #[test]
    fn older_history_allows_leaf_advancement_after_a_completed_live_prompt() {
        let selected = session("active");
        let mut state = UiState::new("fake".into(), None, None);
        state.history.session = Some(selected.clone());
        state.history.active_leaf_id = Some("old-leaf".into());
        state.history.oldest_cursor = Some("current-entry".into());
        state
            .history
            .represented_durable_entry_ids
            .insert("current-entry".into());
        state.transcript.append_prompt("historical".into());
        state.transcript.mark_history_entries(0, "current-entry");
        state
            .transcript
            .append_prompt("completed live prompt".into());
        let mut ids = DeterministicIds::default();

        reduce(&mut state, UiAction::LoadOlderHistory, &mut ids).unwrap();
        assert!(
            state
                .history_request
                .as_ref()
                .is_some_and(|request| request.active_leaf_may_advance)
        );
        let mut older = SharedTranscript::default();
        older.append_prompt("older".into());
        older.mark_history_entries(0, "older-entry");
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::MessagesReported {
                command_id: "get_messages-1".into(),
                messages: SessionMessages {
                    source_messages: Default::default(),
                    session: Some(selected),
                    active_leaf_id: Some("advanced-leaf".into()),
                    truncated: false,
                    stream_before_entry_id: None,
                    next_before_entry_id: None,
                    next_after_entry_id: None,
                    durable_entry_ids: vec!["older-entry".into()],
                    exact_tool_result: None,
                    transcript: older,
                },
            }),
            &mut ids,
        )
        .unwrap();
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(finished("get_messages-1", "get_messages", true)),
            &mut ids,
        )
        .unwrap();

        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, UiEffect::HistoryWindowChanged { .. }))
        );
        assert_eq!(
            state.history.active_leaf_id.as_deref(),
            Some("advanced-leaf")
        );
    }

    #[test]
    fn newer_history_uses_the_retained_tail_cursor_and_clears_eviction_state() {
        let selected = session("active");
        let mut state = UiState::new("fake".into(), None, None);
        state.history.session = Some(selected.clone());
        state.history.active_leaf_id = Some("leaf".into());
        state.history.newest_cursor = Some("current-entry".into());
        state.history.tail_evicted = true;
        state
            .history
            .represented_durable_entry_ids
            .insert("current-entry".into());
        state.transcript.append_prompt("current".into());
        state.transcript.mark_history_entries(0, "current-entry");
        let mut ids = DeterministicIds::default();

        let effects = reduce(&mut state, UiAction::LoadNewerHistory, &mut ids).unwrap();
        let command = command_value(&effects[0]).unwrap();
        assert_eq!(command["after_entry_id"], "current-entry");
        let mut newer = SharedTranscript::default();
        newer.append_prompt("newer".into());
        newer.mark_history_entries(0, "newer-entry");
        assert!(
            reduce(
                &mut state,
                UiAction::BackendEvent(BackendEvent::MessagesReported {
                    command_id: "get_messages-1".into(),
                    messages: SessionMessages {
                        source_messages: Default::default(),
                        session: Some(selected),
                        active_leaf_id: Some("leaf".into()),
                        truncated: false,
                        stream_before_entry_id: None,
                        next_before_entry_id: None,
                        next_after_entry_id: None,
                        durable_entry_ids: vec!["newer-entry".into()],
                        exact_tool_result: None,
                        transcript: newer,
                    },
                }),
                &mut ids,
            )
            .unwrap()
            .is_empty()
        );
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(finished("get_messages-1", "get_messages", true)),
            &mut ids,
        )
        .unwrap();

        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, UiEffect::HistoryWindowChanged { .. }))
        );
        assert!(!state.history.tail_evicted);
        assert!(state.history.newest_cursor.is_none());
        assert_eq!(state.transcript.entries()[0].content, "current");
        assert_eq!(state.transcript.entries()[1].content, "newer");
    }

    #[test]
    fn loading_history_keeps_the_tail_and_parallel_tool_result_origins() {
        let selected = session("active");
        let mut state = UiState::new("fake".into(), None, None);
        state.history.session = Some(selected.clone());
        state.history.active_leaf_id = Some("leaf".into());
        let mut order = Vec::new();
        for index in 0..1_197 {
            let start = state.transcript.entries().len();
            let entry_id = format!("entry-{index}");
            state.transcript.append_prompt(format!("message-{index}"));
            state.transcript.mark_history_entries(start, &entry_id);
            order.push(entry_id);
        }
        let start = state.transcript.entries().len();
        let first = state.transcript.observe_tool_call(ToolCallInput {
            call_id: "first".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "first.txt"}),
            detail_source: ToolDetailSource::None,
        });
        let second = state.transcript.observe_tool_call(ToolCallInput {
            call_id: "second".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "second.txt"}),
            detail_source: ToolDetailSource::None,
        });
        state
            .transcript
            .mark_history_entries(start, "assistant-entry");
        state.transcript.add_history_origin(second, "result-second");
        state.transcript.add_history_origin(first, "result-first");
        order.extend([
            "assistant-entry".into(),
            "result-second".into(),
            "result-first".into(),
        ]);
        let start = state.transcript.entries().len();
        state.transcript.append_prompt("tail".into());
        state.transcript.mark_history_entries(start, "tail-entry");
        order.push("tail-entry".into());
        state.history.represented_durable_entry_ids =
            state.transcript.represented_durable_entry_ids();
        state.history.represented_durable_entry_order = order;
        state.history.oldest_cursor = Some("entry-0".into());
        let mut ids = DeterministicIds::default();

        reduce(&mut state, UiAction::LoadOlderHistory, &mut ids).unwrap();
        let mut older = SharedTranscript::default();
        older.append_prompt("older".into());
        older.mark_history_entries(0, "older-entry");
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::MessagesReported {
                command_id: "get_messages-1".into(),
                messages: SessionMessages {
                    source_messages: Default::default(),
                    session: Some(selected),
                    active_leaf_id: Some("leaf".into()),
                    truncated: false,
                    stream_before_entry_id: None,
                    next_before_entry_id: None,
                    next_after_entry_id: None,
                    durable_entry_ids: vec!["older-entry".into()],
                    exact_tool_result: None,
                    transcript: older,
                },
            }),
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(finished("get_messages-1", "get_messages", true)),
            &mut ids,
        )
        .unwrap();

        assert!(!state.history.tail_evicted);
        assert!(state.history.newest_cursor.is_none());
        assert_eq!(state.transcript.entries().len(), 1_201);
        assert_eq!(state.history.represented_durable_entry_ids.len(), 1_202);
        assert_eq!(state.transcript.entries().last().unwrap().content, "tail");
    }

    #[test]
    fn evicted_history_with_a_live_suffix_reloads_latest_instead_of_duplicating_rows() {
        let mut state = UiState::new("fake".into(), None, None);
        state.history.session = Some(session("active"));
        state.history.active_leaf_id = Some("old-leaf".into());
        state.history.newest_cursor = Some("historical-tail".into());
        state.history.tail_evicted = true;
        state.transcript.append_prompt("live prompt".into());
        let mut ids = DeterministicIds::default();

        let effects = reduce(&mut state, UiAction::LoadNewerHistory, &mut ids).unwrap();
        let command = command_value(&effects[0]).unwrap();
        assert_eq!(command["type"], "get_messages");
        assert!(command.get("after_entry_id").is_none());
        assert!(matches!(
            state.history_request.as_ref().map(|request| &request.kind),
            Some(HistoryRequestKind::Latest)
        ));
        assert!(
            state
                .history_request
                .as_ref()
                .is_some_and(|request| request.active_leaf_may_advance)
        );
    }

    #[test]
    fn stale_history_branch_is_rejected_without_mutating_the_window() {
        let selected = session("active");
        let mut state = UiState::new("fake".into(), None, None);
        state.history.session = Some(selected.clone());
        state.history.active_leaf_id = Some("expected-leaf".into());
        state.history.oldest_cursor = Some("current-entry".into());
        state
            .history
            .represented_durable_entry_ids
            .insert("current-entry".into());
        state.transcript.append_prompt("current".into());
        state.transcript.mark_history_entries(0, "current-entry");
        let before = state.transcript.clone();
        let mut ids = DeterministicIds::default();

        reduce(&mut state, UiAction::LoadOlderHistory, &mut ids).unwrap();
        let mut older = SharedTranscript::default();
        older.append_prompt("wrong branch".into());
        older.mark_history_entries(0, "older-entry");
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::MessagesReported {
                command_id: "get_messages-1".into(),
                messages: SessionMessages {
                    source_messages: Default::default(),
                    session: Some(selected),
                    active_leaf_id: Some("other-leaf".into()),
                    truncated: false,
                    stream_before_entry_id: None,
                    next_before_entry_id: None,
                    next_after_entry_id: None,
                    durable_entry_ids: vec!["older-entry".into()],
                    exact_tool_result: None,
                    transcript: older,
                },
            }),
            &mut ids,
        )
        .unwrap();
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(finished("get_messages-1", "get_messages", true)),
            &mut ids,
        )
        .unwrap();

        assert_eq!(state.transcript, before);
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, UiEffect::Notice(_)))
        );
    }

    /// A window showing `current-entry`, with `get_messages-1` loading older history.
    fn pending_older_history() -> (UiState, DeterministicIds) {
        let mut state = UiState::new("fake".into(), None, None);
        state.history.session = Some(session("active"));
        state.history.active_leaf_id = Some("leaf".into());
        state.history.oldest_cursor = Some("current-entry".into());
        state
            .history
            .represented_durable_entry_ids
            .insert("current-entry".into());
        state.transcript.append_prompt("current".into());
        state.transcript.mark_history_entries(0, "current-entry");
        let mut ids = DeterministicIds::default();
        reduce(&mut state, UiAction::LoadOlderHistory, &mut ids).unwrap();
        (state, ids)
    }

    fn history_page(command: &str, session_id: &str, entries: &[&str]) -> BackendEvent {
        let mut transcript = SharedTranscript::default();
        for entry in entries {
            let start = transcript.entries().len();
            transcript.append_prompt((*entry).into());
            transcript.mark_history_entries(start, entry);
        }
        BackendEvent::MessagesReported {
            command_id: command.into(),
            messages: SessionMessages {
                source_messages: Default::default(),
                session: Some(session(session_id)),
                active_leaf_id: Some("leaf".into()),
                truncated: false,
                stream_before_entry_id: None,
                next_before_entry_id: None,
                next_after_entry_id: None,
                durable_entry_ids: entries.iter().map(|entry| (*entry).into()).collect(),
                exact_tool_result: None,
                transcript,
            },
        }
    }

    #[test]
    fn history_request_answers_only_its_own_command() {
        let (mut state, mut ids) = pending_older_history();
        for event in [
            BackendEvent::MessagesProjectionFailed {
                command_id: "other-1".into(),
                error: "another command's page".into(),
            },
            finished("other-1", "get_messages", true),
            history_page("get_messages-1", "active", &["older-entry"]),
        ] {
            reduce(&mut state, UiAction::BackendEvent(event), &mut ids).unwrap();
        }
        assert!(
            state.history_request.is_some(),
            "still waiting for its own get_messages to finish"
        );

        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::MessagesProjectionFailed {
                command_id: "get_messages-1".into(),
                error: "page did not project".into(),
            }),
            &mut ids,
        )
        .unwrap();
        assert!(state.history_request.is_none());
        assert!(
            history_notice(&effects).is_some_and(|notice| notice.ends_with("page did not project")),
            "{effects:?}"
        );
    }

    #[test]
    fn older_page_repeating_a_shown_entry_is_rejected() {
        for repeated in ["current-entry", "shown-entry"] {
            let (mut state, mut ids) = pending_older_history();
            state
                .history
                .represented_durable_entry_ids
                .insert("shown-entry".into());
            let before = state.transcript.clone();
            reduce(
                &mut state,
                UiAction::BackendEvent(finished("get_messages-1", "get_messages", true)),
                &mut ids,
            )
            .unwrap();
            let page = history_page("get_messages-1", "active", &["older-entry", repeated]);
            let effects = reduce(&mut state, UiAction::BackendEvent(page), &mut ids).unwrap();

            assert_eq!(state.transcript, before, "{repeated}");
            assert!(
                history_notice(&effects).is_some_and(
                    |notice| notice.ends_with("stale, duplicate, or malformed history page")
                ),
                "{repeated}: {effects:?}"
            );
        }
    }

    #[test]
    fn latest_history_installs_only_its_own_session() {
        for (reported, installs) in [("active", true), ("other", false)] {
            let mut state = UiState::new("fake".into(), None, None);
            state.history.session = Some(session("active"));
            state.history.active_leaf_id = Some("leaf".into());
            state.history.newest_cursor = Some("historical-tail".into());
            state.history.tail_evicted = true;
            state.transcript.append_prompt("live prompt".into());
            let mut ids = DeterministicIds::default();
            reduce(&mut state, UiAction::LoadNewerHistory, &mut ids).unwrap();
            reduce(
                &mut state,
                UiAction::BackendEvent(finished("get_messages-1", "get_messages", true)),
                &mut ids,
            )
            .unwrap();
            let page = history_page("get_messages-1", reported, &["latest-entry"]);
            let effects = reduce(&mut state, UiAction::BackendEvent(page), &mut ids).unwrap();

            assert_eq!(
                effects
                    .iter()
                    .any(|effect| matches!(effect, UiEffect::ReplaceTranscript)),
                installs,
                "{reported}: {effects:?}"
            );
            assert_eq!(
                state
                    .transcript
                    .entries()
                    .iter()
                    .any(|entry| entry.content == "latest-entry"),
                installs,
                "{reported}"
            );
        }
    }

    /// A historical read card whose result was projected truncated, so it can
    /// fetch exact detail for `result-entry`.
    fn historical_read_card() -> (UiState, crate::transcript::TranscriptEntryId) {
        let mut state = UiState::new("fake".into(), None, None);
        state.history.session = Some(session("active"));
        state.history.active_leaf_id = Some("leaf".into());
        let BackendEvent::ToolCall(call) =
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.call",
                "call_id": "read-1",
                "name": "read",
                "arguments": {"path": "large.txt"},
            }))
            .unwrap()
        else {
            panic!("tool call expected");
        };
        let target = state.transcript.observe_tool_call(call);
        state.transcript.mark_history_entries(0, "call-entry");
        let BackendEvent::ToolResult(result) =
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.result", "message_entry_id": null,
                "call_id": "read-1",
                "name": "read",
                "output": "partial",
                "is_error": false,
                "truncated": true,
            }))
            .unwrap()
        else {
            panic!("tool result expected");
        };
        state.transcript.observe_tool_result(*result);
        state.transcript.add_history_origin(target, "result-entry");
        state
            .history
            .represented_durable_entry_ids
            .extend(["call-entry".into(), "result-entry".into()]);
        (state, target)
    }

    fn exact_detail_report(session_id: &str, entries: &[&str]) -> BackendEvent {
        let BackendEvent::ToolResult(full_result) =
            BackendEvent::from_projection_value(&serde_json::json!({
                "type": "tool.result", "message_entry_id": null,
                "call_id": "read-1",
                "name": "read",
                "output": "alpha\nbeta\n",
                "is_error": false,
                "summary": "read 2 lines from large.txt",
                "truncated": false,
            }))
            .unwrap()
        else {
            panic!("tool result expected");
        };
        BackendEvent::MessagesReported {
            command_id: "get_messages-1".into(),
            messages: SessionMessages {
                source_messages: Default::default(),
                session: Some(session(session_id)),
                active_leaf_id: Some("advanced-leaf".into()),
                truncated: false,
                stream_before_entry_id: None,
                next_before_entry_id: None,
                next_after_entry_id: None,
                durable_entry_ids: entries.iter().map(|entry| (*entry).into()).collect(),
                exact_tool_result: Some(full_result),
                transcript: SharedTranscript::default(),
            },
        }
    }

    #[test]
    fn exact_history_detail_fetches_only_backend_projected_file_results() {
        let (mut state, target) = historical_read_card();
        let mut ids = DeterministicIds::default();

        assert!(
            reduce(&mut state, UiAction::LoadExactDetail { target }, &mut ids,)
                .unwrap()
                .is_empty()
        );
        state
            .transcript
            .mark_history_result_projection(target, true);
        state.transcript.append_prompt("later live prompt".into());
        let effects = reduce(&mut state, UiAction::LoadExactDetail { target }, &mut ids).unwrap();
        let command = command_value(&effects[0]).unwrap();
        assert_eq!(command["entry_ids"], serde_json::json!(["result-entry"]));
        assert_eq!(command["full_content"], true);

        reduce(
            &mut state,
            UiAction::BackendEvent(finished("get_messages-1", "get_messages", true)),
            &mut ids,
        )
        .unwrap();
        let report = exact_detail_report("active", &["result-entry"]);
        let effects = reduce(&mut state, UiAction::BackendEvent(report), &mut ids).unwrap();

        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, UiEffect::OpenExactDetail(id) if *id == target)),
            "{effects:?}"
        );
        assert_eq!(
            state
                .history
                .active_exact_detail
                .as_ref()
                .map(|detail| detail.target),
            Some(target)
        );
        assert_eq!(
            state.history.active_leaf_id.as_deref(),
            Some("advanced-leaf")
        );
    }

    #[test]
    fn exact_detail_for_another_row_is_rejected() {
        for (case, session_id, entries, still_truncated) in [
            ("other session", "other", &["result-entry"][..], true),
            (
                "extra entry",
                "active",
                &["result-entry", "call-entry"],
                true,
            ),
            ("other entry", "active", &["call-entry"], true),
            ("no longer truncated", "active", &["result-entry"], false),
        ] {
            let (mut state, target) = historical_read_card();
            state
                .transcript
                .mark_history_result_projection(target, true);
            // A later live prompt lets the reported active leaf advance, so only
            // the case's own mismatch can reject the detail.
            state.transcript.append_prompt("later live prompt".into());
            let mut ids = DeterministicIds::default();
            reduce(&mut state, UiAction::LoadExactDetail { target }, &mut ids).unwrap();
            state
                .transcript
                .mark_history_result_projection(target, still_truncated);
            reduce(
                &mut state,
                UiAction::BackendEvent(finished("get_messages-1", "get_messages", true)),
                &mut ids,
            )
            .unwrap();
            let report = exact_detail_report(session_id, entries);
            let effects = reduce(&mut state, UiAction::BackendEvent(report), &mut ids).unwrap();

            assert!(
                history_notice(&effects).is_some_and(
                    |notice| notice.ends_with("exact detail did not match the selected row")
                ),
                "{case}: {effects:?}"
            );
            assert!(state.history.active_exact_detail.is_none(), "{case}");
        }
    }

    fn answer_session_operation(
        action: UiAction,
        events: Vec<BackendEvent>,
    ) -> (UiState, Vec<UiEffect>) {
        let mut state = UiState::unconfigured();
        state.selected_session = Some(session("source"));
        state.history.session = Some(session("source"));
        state.history.active_leaf_id = Some("leaf-1".into());
        let mut ids = DeterministicIds::default();
        reduce(&mut state, action, &mut ids).unwrap();
        let mut effects = Vec::new();
        for event in events {
            effects = reduce(&mut state, UiAction::BackendEvent(event), &mut ids).unwrap();
        }
        (state, effects)
    }

    fn derived(source: &str, leaf: &str, entry: Option<&str>) -> SessionDerivation {
        SessionDerivation {
            source_active_leaf_id: Some(leaf.into()),
            selected_entry_id: entry.map(Into::into),
            ..derivation(source, "target")
        }
    }

    fn navigated(session_id: &str, entry: &str, leaf: &str, changed: bool) -> BackendEvent {
        BackendEvent::SessionTreeNavigated {
            command_id: "navigate_session_tree-1".into(),
            navigation: SessionTreeNavigation {
                session: session(session_id),
                selected_entry_id: entry.into(),
                previous_active_leaf_id: Some(leaf.into()),
                active_leaf_id: Some("leaf-2".into()),
                editor_text: Some("draft".into()),
                changed,
                entry_count: 3,
                editor_images: Default::default(),
            },
        }
    }

    fn tree_reported(
        session_id: &str,
        leaf: &str,
        nodes: &[&str],
        next_after: Option<&str>,
    ) -> BackendEvent {
        BackendEvent::SessionTreeReported {
            command_id: "get_session_tree-1".into(),
            page: SessionTreePage {
                session: Some(session(session_id)),
                active_leaf_id: Some(leaf.into()),
                total_node_count: 3,
                nodes: nodes
                    .iter()
                    .map(|entry_id| SessionTreeNode {
                        entry_id: (*entry_id).into(),
                        parent_id: None,
                        created_at: "2026-01-02T03:04:05Z".into(),
                        kind: SessionTreeNodeKind::Message,
                        role: Some("user".into()),
                        preview: "hello".into(),
                        preview_truncated: false,
                    })
                    .collect(),
                truncated: next_after.is_some(),
                next_after_entry_id: next_after.map(Into::into),
            },
        }
    }

    #[test]
    fn mismatched_session_results_are_rejected() {
        let clone = |derived| BackendEvent::SessionCloned {
            command_id: "clone_session-1".into(),
            derived,
        };
        let fork_action = || UiAction::ForkSession {
            expected_active_leaf_id: None,
            entry_id: "user-2".into(),
        };
        let fork = |derived| BackendEvent::SessionForked {
            command_id: "fork_session-1".into(),
            derived,
        };
        let navigate = || UiAction::NavigateSessionTree {
            entry_id: "user-2".into(),
        };
        let unrevert = |session_id: &str, leaf: &str| BackendEvent::SessionTreeUnreverted {
            command_id: "unrevert_session_tree-1".into(),
            unreverted: SessionTreeUnrevert {
                session: session(session_id),
                source_transition_id: "transition-1".into(),
                previous_active_leaf_id: Some(leaf.into()),
                active_leaf_id: Some("leaf-2".into()),
                entry_count: 4,
            },
        };
        let tree = || UiAction::LoadSessionTree {
            view: SessionTreeView::Tree,
            after_entry_id: Some("cursor".into()),
        };
        let cases = [
            (
                "clone source",
                UiAction::CloneSession,
                clone(derived("other", "leaf-1", None)),
                "session clone failed",
            ),
            (
                "clone leaf",
                UiAction::CloneSession,
                clone(derived("source", "stale", None)),
                "session clone failed",
            ),
            (
                "fork source",
                fork_action(),
                fork(derived("other", "leaf-1", Some("user-2"))),
                "session fork failed",
            ),
            (
                "fork leaf",
                fork_action(),
                fork(derived("source", "stale", Some("user-2"))),
                "session fork failed",
            ),
            (
                "fork entry",
                fork_action(),
                fork(derived("source", "leaf-1", Some("user-3"))),
                "session fork failed",
            ),
            (
                "navigation session",
                navigate(),
                navigated("other", "user-2", "leaf-1", true),
                "session tree navigation failed",
            ),
            (
                "navigation leaf",
                navigate(),
                navigated("source", "user-2", "stale", true),
                "session tree navigation failed",
            ),
            (
                "unrevert session",
                UiAction::UnrevertSessionTree,
                unrevert("other", "leaf-1"),
                "session tree unrevert failed",
            ),
            (
                "unrevert leaf",
                UiAction::UnrevertSessionTree,
                unrevert("source", "stale"),
                "session tree unrevert failed",
            ),
            (
                "tree session",
                tree(),
                tree_reported("other", "leaf-1", &["user-3"], None),
                "session tree failed",
            ),
            (
                "tree leaf",
                tree(),
                tree_reported("source", "stale", &["user-3"], None),
                "session tree failed",
            ),
            (
                "tree repeats cursor",
                tree(),
                tree_reported("source", "leaf-1", &["cursor"], None),
                "session tree failed",
            ),
            (
                "tree loops to cursor",
                tree(),
                tree_reported("source", "leaf-1", &["user-3"], Some("cursor")),
                "session tree failed",
            ),
        ];
        for (name, action, result, failure) in cases {
            let (state, effects) = answer_session_operation(action, vec![result]);
            assert!(state.session_operation.is_none(), "{name}");
            assert!(state.input_ready, "{name}");
            assert!(
                effects.iter().any(
                    |effect| matches!(effect, UiEffect::Notice(text) if text.starts_with(failure))
                ),
                "{name}: {effects:?}"
            );
        }
    }

    #[test]
    fn next_tree_page_appends() {
        let (state, effects) = answer_session_operation(
            UiAction::LoadSessionTree {
                view: SessionTreeView::Tree,
                after_entry_id: Some("cursor".into()),
            },
            vec![
                finished("get_session_tree-1", "get_session_tree", true),
                tree_reported("source", "leaf-1", &["user-3"], None),
            ],
        );
        assert!(state.input_ready);
        assert!(matches!(
            effects.as_slice(),
            [
                UiEffect::ShowSessionTreePage { append: true, .. },
                UiEffect::RequestRender
            ]
        ));
    }

    #[test]
    fn unchanged_navigation_restores_draft() {
        let (state, effects) = answer_session_operation(
            UiAction::NavigateSessionTree {
                entry_id: "user-2".into(),
            },
            vec![
                finished("navigate_session_tree-1", "navigate_session_tree", true),
                navigated("source", "user-2", "leaf-1", false),
            ],
        );
        assert!(state.input_ready);
        assert!(state.session_operation.is_none());
        assert!(matches!(
            effects.as_slice(),
            [UiEffect::RestoreSessionDraft(RestoredDraft { text, .. }), UiEffect::RequestRender] if text == "draft"
        ));
    }

    #[test]
    fn failed_clone_hydration_offers_resume() {
        let (_, effects) = answer_session_operation(
            UiAction::CloneSession,
            vec![
                BackendEvent::SessionCloned {
                    command_id: "clone_session-1".into(),
                    derived: derived("source", "leaf-1", None),
                },
                finished("clone_session-1", "clone_session", true),
                BackendEvent::MessagesProjectionFailed {
                    command_id: "get_messages-1".into(),
                    error: "bad page".into(),
                },
            ],
        );
        assert!(effects.iter().any(|effect| matches!(
            effect,
            UiEffect::Notice(text) if text.contains("bad page. Use /resume target to retry")
        )));
    }

    #[test]
    fn agent_start_marks_the_prompt() {
        let mut state = UiState::unconfigured();
        state.transcript.append_prompt("hello".into());
        let mut expected = state.transcript.clone();
        let prompt = expected.latest_user_entry().unwrap();
        expected.add_live_origin(prompt, "origin-1");
        let mut ids = DeterministicIds::default();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::MessageOrigin {
                entry_id: "origin-1".into(),
                tool_call_ids: Vec::new(),
                event: Box::new(BackendEvent::Other {
                    event_type: "agent.started".into(),
                }),
            }),
            &mut ids,
        )
        .unwrap();
        assert_eq!(state.transcript, expected);
    }

    #[test]
    fn diagnostics_join_a_running_compaction() {
        for (command_type, joins) in [
            (ActiveCommandType::Compact, true),
            (ActiveCommandType::Prompt, false),
        ] {
            let mut state = UiState::unconfigured();
            state.current_command = Some(ActiveCommand {
                id: "command-1".into(),
                command_type,
            });
            let mut ids = DeterministicIds::default();
            let effects = reduce(
                &mut state,
                UiAction::BackendEvent(BackendEvent::Diagnostic("disk low".into())),
                &mut ids,
            )
            .unwrap();
            assert_eq!(
                state.context.compaction_notice.as_deref(),
                joins.then_some("disk low")
            );
            assert_eq!(
                effects
                    .iter()
                    .any(|effect| matches!(effect, UiEffect::Diagnostic(_))),
                !joins
            );
        }
    }

    #[test]
    fn warning_is_diagnostic() {
        let event = BackendEvent::from_projection_value(&serde_json::json!({
            "type": "warning",
            "message": "check this",
        }))
        .unwrap();
        assert!(matches!(event, BackendEvent::Diagnostic(message) if message == "check this"));
    }

    #[test]
    fn model_change_resets_context() {
        for (provider, model, resets) in [
            ("fake", "model", false),
            ("other", "model", true),
            ("fake", "next", true),
        ] {
            let mut state = UiState::new("fake".into(), Some("model".into()), None);
            state.context.error = Some("stale".into());
            let mut ids = DeterministicIds::default();
            reduce(
                &mut state,
                UiAction::BackendEvent(BackendEvent::ProjectConfigApplied {
                    provider: provider.into(),
                    model: Some(model.into()),
                    effort: None,
                }),
                &mut ids,
            )
            .unwrap();
            assert_eq!(state.context.error.is_none(), resets, "{provider} {model}");
        }
    }

    #[test]
    fn command_outcomes_set_notices() {
        use ActiveCommandType::{Compact, Init, Prompt};
        let cancelled = "RPC command cancelled: by user";
        // (command, ok, error, notice before, has session) ->
        // (notice after, prompt error, history sync, init failure)
        let cases = [
            (Compact, true, None, None, true),
            (Compact, true, None, Some("Kept 3 turns."), true),
            (Compact, false, Some("boom"), Some("Compacting"), true),
            (Prompt, true, None, None, true),
            (Prompt, false, Some(cancelled), None, true),
            (Prompt, false, Some("boom"), None, false),
            (Init, false, Some("boom"), None, false),
        ];
        let expected = [
            (Some("Compaction finished."), false, true, false),
            (Some("Kept 3 turns."), false, true, false),
            (Some("boom"), false, true, false),
            (None, false, true, false),
            (None, false, true, false),
            (None, true, true, false),
            (None, false, false, true),
        ];
        for ((command_type, ok, error, notice, has_session), expected) in
            cases.into_iter().zip(expected)
        {
            let mut state = UiState::unconfigured();
            if has_session {
                state.history.session = Some(session("source"));
            }
            state.context.compaction_notice = notice.map(Into::into);
            state.current_command = Some(ActiveCommand {
                id: "command-1".into(),
                command_type,
            });
            let mut ids = DeterministicIds::default();
            let effects = reduce(
                &mut state,
                UiAction::BackendEvent(BackendEvent::CommandFinished {
                    command_id: "command-1".into(),
                    command_type: command_type.as_str().into(),
                    ok,
                    error: error.map(Into::into),
                }),
                &mut ids,
            )
            .unwrap();
            let init_failed = effects.iter().any(|effect| {
                matches!(effect, UiEffect::Notice(text) if text.starts_with("Project initialization failed"))
            });
            let actual = (
                state.context.compaction_notice.as_deref(),
                state.last_command_error.is_some(),
                state.post_prompt_session_sync_pending,
                init_failed,
            );
            assert_eq!(actual, expected, "{command_type:?} ok={ok} {error:?}");
        }
    }

    #[test]
    fn run_progress_tracks_live_and_completed_tokens() {
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();
        reduce(&mut state, UiAction::Submit("hello".into()), &mut ids).unwrap();
        assert_eq!(state.run_progress.unwrap().streamed_tokens(), 0);

        for event in [
            BackendEvent::MessageStarted { turn: 1 },
            BackendEvent::MessageDelta {
                turn: 1,
                delta: "123456".into(),
                content_kind: MessageContentKind::Thinking,
            },
            BackendEvent::MessageDelta {
                turn: 1,
                delta: "abcdef".into(),
                content_kind: MessageContentKind::Text,
            },
        ] {
            reduce(&mut state, UiAction::BackendEvent(event), &mut ids).unwrap();
        }
        assert_eq!(state.run_progress.unwrap().streamed_tokens(), 3);

        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::MessageCompleted {
                turn: 1,
                content: "abcdef".into(),
                cost: None,
                output_tokens: Some(42),
            }),
            &mut ids,
        )
        .unwrap();
        assert_eq!(state.run_progress.unwrap().completed_output_tokens, 42);
        assert_eq!(state.run_progress.unwrap().streaming_bytes, 0);
        assert_eq!(state.run_progress.unwrap().streamed_tokens(), 42);

        // Wrapped message completions reconcile reported usage or fall back to byte ceiling.
        for event in [
            BackendEvent::MessageStarted { turn: 2 },
            BackendEvent::MessageDelta {
                turn: 2,
                delta: "12345".into(),
                content_kind: MessageContentKind::Text,
            },
        ] {
            reduce(&mut state, UiAction::BackendEvent(event), &mut ids).unwrap();
        }
        assert_eq!(state.run_progress.unwrap().streamed_tokens(), 44);

        let wrapped_without_usage = BackendEvent::MessageOrigin {
            entry_id: "origin-2".into(),
            tool_call_ids: Vec::new(),
            event: Box::new(
                BackendEvent::from_projection_value(&serde_json::json!({
                    "type": "message.completed",
                    "turn": 2,
                    "content": "12345"
                }))
                .unwrap(),
            ),
        };
        reduce(
            &mut state,
            UiAction::BackendEvent(wrapped_without_usage),
            &mut ids,
        )
        .unwrap();
        assert_eq!(state.run_progress.unwrap().completed_output_tokens, 44);
        assert_eq!(state.run_progress.unwrap().streamed_tokens(), 44);

        for event in [
            BackendEvent::MessageStarted { turn: 3 },
            BackendEvent::MessageDelta {
                turn: 3,
                delta: "123456789".into(),
                content_kind: MessageContentKind::Text,
            },
        ] {
            reduce(&mut state, UiAction::BackendEvent(event), &mut ids).unwrap();
        }
        assert_eq!(state.run_progress.unwrap().streamed_tokens(), 47);

        let wrapped_with_usage = BackendEvent::MessageOrigin {
            entry_id: "origin-3".into(),
            tool_call_ids: Vec::new(),
            event: Box::new(
                BackendEvent::from_projection_value(&serde_json::json!({
                    "type": "message.completed",
                    "turn": 3,
                    "content": "123456789",
                    "usage": { "output_tokens": 10 }
                }))
                .unwrap(),
            ),
        };
        reduce(
            &mut state,
            UiAction::BackendEvent(wrapped_with_usage),
            &mut ids,
        )
        .unwrap();
        assert_eq!(state.run_progress.unwrap().completed_output_tokens, 54);
        assert_eq!(state.run_progress.unwrap().streamed_tokens(), 54);

        // Mid-stream deltas followed by cancellation/completion reset token counters
        // while keeping `run_progress.prompt` so turn rails stay anchored.
        let prompt = state.run_progress.unwrap().prompt;
        let command_id = state.current_command.as_ref().unwrap().id.clone();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::MessageStarted { turn: 4 }),
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::MessageDelta {
                turn: 4,
                delta: "partial text".into(),
                content_kind: MessageContentKind::Text,
            }),
            &mut ids,
        )
        .unwrap();
        assert_eq!(state.run_progress.unwrap().streamed_tokens(), 57);
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::CommandFinished {
                command_id,
                command_type: "prompt".into(),
                ok: false,
                error: Some("cancelled: user interrupted".into()),
            }),
            &mut ids,
        )
        .unwrap();
        let finished = state.run_progress.unwrap();
        assert_eq!(finished.prompt, prompt);
        assert_eq!(finished.completed_output_tokens, 0);
        assert_eq!(finished.streaming_bytes, 0);
        assert_eq!(finished.streamed_tokens(), 0);
    }

    #[test]
    fn run_shell_streams_completes_attaches_and_composes_prompt() {
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();

        let effects = reduce(
            &mut state,
            UiAction::RunShell("git status".into()),
            &mut ids,
        )
        .unwrap();
        assert_eq!(
            command_value(&effects[0]).unwrap(),
            serde_json::json!({"type": "run_shell", "id": "run_shell-1", "command": "git status"})
        );
        assert!(matches!(
            &effects[1],
            UiEffect::RecordPromptHistory(entry) if entry == "!git status"
        ));
        assert_eq!(
            state.current_command.as_ref().map(|cmd| cmd.command_type),
            Some(ActiveCommandType::RunShell)
        );
        let entry_id = state.active_user_shell.as_ref().unwrap().entry_id;

        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::ShellProgress {
                command_id: "run_shell-1".into(),
                stdout_tail: "On branch main\n".into(),
                stderr_tail: String::new(),
                stdout_bytes: 15,
                stderr_bytes: 0,
            }),
            &mut ids,
        )
        .unwrap();

        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::ShellCompleted {
                command_id: "run_shell-1".into(),
                command: "git status".into(),
                exit_code: Some(0),
                output: "On branch main\nnothing to commit".into(),
                truncated: false,
                timed_out: false,
                cancelled: false,
                duration_ms: 12,
                error: None,
            }),
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(finished("run_shell-1", "run_shell", true)),
            &mut ids,
        )
        .unwrap();
        assert!(state.active_user_shell.is_none());
        assert!(!state.post_prompt_session_sync_pending);
        assert_eq!(state.recent_shell_outputs.len(), 1);

        // Attach the latest shell output; empty prompt submission is allowed and
        // prompt history records only what the user typed without the output prefix.
        assert_eq!(
            state.toggle_shell_output_attachment(Some(entry_id)),
            Ok(true)
        );
        assert_eq!(state.attached_shell_outputs.len(), 1);
        let submit_effects = reduce(&mut state, UiAction::Submit(String::new()), &mut ids).unwrap();
        let prompt_cmd = command_value(&submit_effects[0]).unwrap();
        let sent_prompt = prompt_cmd["prompt"].as_str().unwrap();
        assert!(sent_prompt.contains("[User shell output: !git status (exit 0)]"));
        assert!(sent_prompt.contains("nothing to commit"));
        assert!(state.attached_shell_outputs.is_empty());
        assert!(
            !submit_effects
                .iter()
                .any(|effect| matches!(effect, UiEffect::RecordPromptHistory(_))),
            "empty draft with attached shell output should not push a fake history entry"
        );
        assert_eq!(
            state.transcript.latest_user_text(),
            Some("[User shell output: !git status (exit 0)]\nOn branch main\nnothing to commit")
        );
        assert_eq!(
            state
                .transcript
                .entries()
                .last()
                .map(|entry| entry.display_content()),
            Some("[! git status]")
        );

        // Re-attaching then sending a typed prompt keeps only the typed text in history.
        let finish_id = state.current_command.as_ref().unwrap().id.clone();
        reduce(
            &mut state,
            UiAction::BackendEvent(finished(&finish_id, "prompt", true)),
            &mut ids,
        )
        .unwrap();
        state.post_prompt_session_sync_pending = false;
        state.context = Default::default();
        assert_eq!(state.toggle_shell_output_attachment(None), Ok(true));
        let typed_effects = reduce(
            &mut state,
            UiAction::Submit("explain this".into()),
            &mut ids,
        )
        .unwrap();
        let typed_cmd = command_value(&typed_effects[0]).unwrap();
        let typed_prompt = typed_cmd["prompt"].as_str().unwrap();
        assert!(typed_prompt.contains("[User shell output: !git status (exit 0)]"));
        assert!(typed_prompt.ends_with("explain this"));
        assert!(typed_effects.iter().any(|effect| matches!(
            effect,
            UiEffect::RecordPromptHistory(text) if text == "explain this"
        )));

        // Starting a new session clears attached and recent shell outputs.
        let finish_id2 = state.current_command.as_ref().unwrap().id.clone();
        reduce(
            &mut state,
            UiAction::BackendEvent(finished(&finish_id2, "prompt", true)),
            &mut ids,
        )
        .unwrap();
        state.post_prompt_session_sync_pending = false;
        state.context = Default::default();
        assert_eq!(state.toggle_shell_output_attachment(None), Ok(true));
        let new_session_effects = reduce(&mut state, UiAction::NewSession, &mut ids).unwrap();
        let new_session_id = command_value(&new_session_effects[0]).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        reduce(
            &mut state,
            UiAction::BackendEvent(finished(&new_session_id, "new_session", true)),
            &mut ids,
        )
        .unwrap();
        assert!(state.attached_shell_outputs.is_empty());
        assert!(state.recent_shell_outputs.is_empty());
    }

    #[test]
    fn shell_card_stays_detachable_after_aging_out_of_recent_history() {
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();

        reduce(&mut state, UiAction::RunShell("first".into()), &mut ids).unwrap();
        let first_entry_id = state.active_user_shell.as_ref().unwrap().entry_id;
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::ShellCompleted {
                command_id: "run_shell-1".into(),
                command: "first".into(),
                exit_code: Some(0),
                output: "first output".into(),
                truncated: false,
                timed_out: false,
                cancelled: false,
                duration_ms: 5,
                error: None,
            }),
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(finished("run_shell-1", "run_shell", true)),
            &mut ids,
        )
        .unwrap();
        assert_eq!(
            state.toggle_shell_output_attachment(Some(first_entry_id)),
            Ok(true)
        );

        for n in 2..=18 {
            reduce(&mut state, UiAction::RunShell(format!("cmd-{n}")), &mut ids).unwrap();
            let cid = format!("run_shell-{n}");
            reduce(
                &mut state,
                UiAction::BackendEvent(BackendEvent::ShellCompleted {
                    command_id: cid.clone(),
                    command: format!("cmd-{n}"),
                    exit_code: Some(0),
                    output: "ok".into(),
                    truncated: false,
                    timed_out: false,
                    cancelled: false,
                    duration_ms: 1,
                    error: None,
                }),
                &mut ids,
            )
            .unwrap();
            reduce(
                &mut state,
                UiAction::BackendEvent(finished(&cid, "run_shell", true)),
                &mut ids,
            )
            .unwrap();
        }

        assert!(
            state
                .recent_shell_outputs
                .iter()
                .all(|item| item.entry_id != first_entry_id)
        );
        assert_eq!(
            state.toggle_shell_output_attachment(Some(first_entry_id)),
            Ok(false)
        );
        assert!(state.attached_shell_outputs.is_empty());
    }

    #[test]
    fn run_shell_cancel_command_finished_settles_active_user_shell() {
        let mut state = UiState::new("fake".into(), None, None);
        let mut ids = DeterministicIds::default();
        reduce(&mut state, UiAction::RunShell("sleep 30".into()), &mut ids).unwrap();
        assert!(state.active_user_shell.is_some());

        let cancel_effects = reduce(&mut state, UiAction::Cancel, &mut ids).unwrap();
        assert!(command_value(&cancel_effects[0]).is_some());
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::ShellCompleted {
                command_id: "run_shell-1".into(),
                command: "sleep 30".into(),
                exit_code: None,
                output: String::new(),
                truncated: false,
                timed_out: false,
                cancelled: true,
                duration_ms: 40,
                error: Some("Shell command cancelled.".into()),
            }),
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(finished("run_shell-1", "run_shell", false)),
            &mut ids,
        )
        .unwrap();
        assert!(state.active_user_shell.is_none());
        assert!(state.current_command.is_none());
        assert_eq!(state.recent_shell_outputs.len(), 1);
    }
}
