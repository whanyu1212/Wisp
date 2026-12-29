//! Presentation values for the existing skill and MCP inspection contracts.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
pub enum SkillSource {
    #[serde(rename = "project:wisp")]
    ProjectWisp,
    #[serde(rename = "project:agents")]
    ProjectAgents,
    #[serde(rename = "project:plugin")]
    ProjectPlugin,
    #[serde(rename = "user:wisp")]
    UserWisp,
    #[serde(rename = "user:agents")]
    UserAgents,
    #[serde(rename = "user:plugin")]
    UserPlugin,
    #[serde(rename = "package:wisp")]
    PackageWisp,
}

impl SkillSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ProjectWisp => "project:wisp",
            Self::ProjectAgents => "project:agents",
            Self::ProjectPlugin => "project:plugin",
            Self::UserWisp => "user:wisp",
            Self::UserAgents => "user:agents",
            Self::UserPlugin => "user:plugin",
            Self::PackageWisp => "package:wisp",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct SkillCatalogEntry {
    pub name: String,
    pub description: String,
    pub source: SkillSource,
    #[serde(default)]
    pub prerequisites: Option<SkillPrerequisites>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(default)]
pub struct SkillPrerequisites {
    pub found: Vec<String>,
    pub missing: Vec<String>,
    pub hints_found: Vec<String>,
    pub hints_missing: Vec<String>,
    pub invalid: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct PluginCommandEntry {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub argument_hint: Option<String>,
    pub source: SkillSource,
}

impl PluginCommandEntry {
    /// Only insert intact `<plugin>:<command>` names accepted by Python's command grammar.
    pub fn is_invocable(&self) -> bool {
        is_valid_plugin_command_name(&self.name)
    }
}

/// Returns whether `name` is an intact `<plugin>:<command>` directive accepted by Python.
pub fn is_valid_plugin_command_name(name: &str) -> bool {
    let mut segments = name.split(':');
    let Some(plugin) = segments.next() else {
        return false;
    };
    let Some(command) = segments.next() else {
        return false;
    };
    if segments.next().is_some() || plugin == "skill" {
        return false;
    }
    is_valid_skill_segment(plugin) && is_valid_skill_segment(command)
}

impl SkillCatalogEntry {
    /// Only insert intact names accepted by Python's explicit skill directive grammar.
    pub fn is_invocable(&self) -> bool {
        let mut segments = self.name.split(':');
        let Some(first) = segments.next() else {
            return false;
        };
        let second = segments.next();
        if segments.next().is_some() {
            return false;
        }
        is_valid_skill_segment(first) && second.is_none_or(is_valid_skill_segment)
    }
}

fn is_valid_skill_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= 64
        && segment.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum SkillDiagnosticSeverity {
    Warning,
    Error,
}

impl SkillDiagnosticSeverity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct SkillDiagnostic {
    pub code: String,
    pub severity: SkillDiagnosticSeverity,
    pub message: String,
    pub source: SkillSource,
    pub path: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct SkillCatalogSnapshot {
    pub entries: Vec<SkillCatalogEntry>,
    #[serde(default)]
    pub commands: Vec<PluginCommandEntry>,
    pub diagnostics: Vec<SkillDiagnostic>,
    pub project_trusted: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum McpServerStatus {
    /// Not started yet: the backend connects servers after it begins serving.
    Connecting,
    Connected,
    Disconnected,
    Unavailable,
    Disabled,
}

impl McpServerStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Connected => "connected",
            Self::Disconnected => "disconnected",
            Self::Unavailable => "unavailable",
            Self::Disabled => "disabled",
        }
    }
}

/// What one MCP server runs or connects to, with environment variables named only.
///
/// This is what a user must see before confirming a server, and what
/// `set_mcp_server_enabled` sends back as the confirmed settings.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerLaunch {
    // Commands omit absent optional fields; events send them as null.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    pub args: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub env_names: Vec<String>,
    pub env_from: Vec<String>,
    /// An HTTP server's headers with stored values, by name only.
    #[serde(default)]
    pub header_names: Vec<String>,
    /// An HTTP server's headers built from environment variables: each sends
    /// that variable's value to the server's URL.
    #[serde(default)]
    pub headers_from: Vec<McpHeaderFrom>,
}

/// One HTTP header whose value Wisp builds from an environment variable,
/// sent as `"{scheme} {value}"` or the bare value.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct McpHeaderFrom {
    pub header: String,
    pub variable: String,
    // Commands omit an absent scheme; their schema does not accept null.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheme: Option<String>,
}

impl McpHeaderFrom {
    /// The `headers_from` settings value this header is saved as.
    pub fn template(&self) -> String {
        match &self.scheme {
            Some(scheme) => format!("{scheme} ${{{}}}", self.variable),
            None => format!("${{{}}}", self.variable),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct McpServerSnapshot {
    pub name: String,
    pub status: McpServerStatus,
    pub tool_names: Vec<String>,
    /// The tools among `tool_names` that `tool_safety` marks read-only, in the same
    /// order: the only ones a codemode script, a subagent or plan mode can call.
    pub read_only_tool_names: Vec<String>,
    /// The tools among `tool_names` the server itself says are read-only and
    /// `tool_safety` leaves unset. They stay unscriptable until the user marks them
    /// with `mark_mcp_tools_read_only`.
    pub read_only_hint_tool_names: Vec<String>,
    pub error: Option<String>,
    pub launch: Option<McpServerLaunch>,
    /// OAuth sign-in for an HTTP server; None when the server cannot sign in.
    #[serde(default)]
    pub sign_in: Option<McpSignIn>,
}

/// Whether an HTTP MCP server is signed in with OAuth.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum McpSignIn {
    /// The server refused Wisp, or a saved sign-in no longer works.
    Required,
    /// The server started with a saved sign-in.
    SignedIn,
    /// The user could sign in.
    Available,
}

/// One server parsed from a pasted config snippet, not yet saved.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct McpServerPreview {
    pub name: String,
    pub launch: McpServerLaunch,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct McpStatusSnapshot {
    pub servers: Vec<McpServerSnapshot>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum PluginDiagnosticSeverity {
    Info,
    Warning,
    Error,
}

impl PluginDiagnosticSeverity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct PluginDiagnostic {
    pub code: String,
    pub severity: PluginDiagnosticSeverity,
    pub message: String,
    pub path: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum MarketplaceSourceKind {
    Github,
    Git,
    Local,
}

impl MarketplaceSourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Github => "github",
            Self::Git => "git",
            Self::Local => "local",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum PluginScope {
    #[default]
    User,
    Project,
}

impl PluginScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
pub struct MarketplacePluginEntry {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub version: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct PluginMarketplaceSummary {
    pub name: String,
    pub source_kind: MarketplaceSourceKind,
    pub source: String,
    #[serde(rename = "ref", default)]
    pub git_ref: Option<String>,
    #[serde(default)]
    pub commit_sha: Option<String>,
    #[serde(default)]
    pub plugin_count: u64,
    #[serde(default)]
    pub plugins: Vec<MarketplacePluginEntry>,
    pub updated_at: String,
    #[serde(default)]
    pub diagnostics: Vec<PluginDiagnostic>,
    #[serde(default)]
    pub scope: PluginScope,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct PluginMcpServerSummary {
    pub name: String,
    #[serde(default)]
    pub approved: bool,
    #[serde(default)]
    pub launch: Option<McpServerLaunch>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct InstalledPluginSummary {
    pub plugin_id: String,
    pub name: String,
    pub marketplace: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub description: String,
    pub enabled: bool,
    pub commit_sha: String,
    #[serde(default)]
    pub skill_names: Vec<String>,
    #[serde(default)]
    pub command_names: Vec<String>,
    #[serde(default)]
    pub mcp_server_names: Vec<String>,
    #[serde(default)]
    pub mcp_servers: Vec<PluginMcpServerSummary>,
    #[serde(default)]
    pub unsupported_hooks: Vec<String>,
    #[serde(default)]
    pub unsupported_agents: Vec<String>,
    #[serde(default)]
    pub unsupported_lsp: Vec<String>,
    #[serde(default)]
    pub diagnostics: Vec<PluginDiagnostic>,
    #[serde(default)]
    pub scope: PluginScope,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct PendingProjectMarketplace {
    pub name: String,
    pub source_kind: MarketplaceSourceKind,
    pub source: String,
    #[serde(rename = "ref", default)]
    pub git_ref: Option<String>,
    pub source_file: String,
    #[serde(default = "default_true")]
    pub requires_confirmation: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct PendingProjectPlugin {
    pub plugin_id: String,
    pub name: String,
    pub marketplace: String,
    #[serde(default)]
    pub marketplace_registered: bool,
    #[serde(default)]
    pub marketplace_source_kind: Option<MarketplaceSourceKind>,
    #[serde(default)]
    pub marketplace_source: Option<String>,
    #[serde(default)]
    pub marketplace_ref: Option<String>,
    #[serde(default = "default_true")]
    pub requires_confirmation: bool,
    pub source_file: String,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
pub struct PluginsSnapshot {
    #[serde(default)]
    pub marketplaces: Vec<PluginMarketplaceSummary>,
    #[serde(default)]
    pub plugins: Vec<InstalledPluginSummary>,
    #[serde(default)]
    pub project_trusted: bool,
    #[serde(default)]
    pub pending_marketplaces: Vec<PendingProjectMarketplace>,
    #[serde(default)]
    pub pending_plugins: Vec<PendingProjectPlugin>,
    #[serde(default)]
    pub project_diagnostics: Vec<PluginDiagnostic>,
}

impl From<&crate::events::wire::SkillSource> for SkillSource {
    fn from(wire: &crate::events::wire::SkillSource) -> Self {
        match wire {
            crate::events::wire::SkillSource::ProjectWisp => Self::ProjectWisp,
            crate::events::wire::SkillSource::ProjectAgents => Self::ProjectAgents,
            crate::events::wire::SkillSource::ProjectPlugin => Self::ProjectPlugin,
            crate::events::wire::SkillSource::UserWisp => Self::UserWisp,
            crate::events::wire::SkillSource::UserAgents => Self::UserAgents,
            crate::events::wire::SkillSource::UserPlugin => Self::UserPlugin,
            crate::events::wire::SkillSource::PackageWisp => Self::PackageWisp,
        }
    }
}

impl From<&crate::events::wire::RpcSkillCatalogEntry> for SkillCatalogEntry {
    fn from(wire: &crate::events::wire::RpcSkillCatalogEntry) -> Self {
        Self {
            name: wire.name.clone(),
            description: wire.description.clone(),
            source: SkillSource::from(&wire.source),
            prerequisites: wire.prerequisites.as_ref().map(|check| SkillPrerequisites {
                found: check.found.clone(),
                missing: check.missing.clone(),
                hints_found: check.hints_found.clone(),
                hints_missing: check.hints_missing.clone(),
                invalid: check.invalid,
            }),
        }
    }
}

impl From<&crate::events::wire::RpcPluginCommandEntry> for PluginCommandEntry {
    fn from(wire: &crate::events::wire::RpcPluginCommandEntry) -> Self {
        Self {
            name: wire.name.clone(),
            description: wire.description.clone(),
            argument_hint: wire.argument_hint.clone(),
            source: SkillSource::from(&wire.source),
        }
    }
}

impl From<&crate::events::wire::SkillDiagnosticSeverity> for SkillDiagnosticSeverity {
    fn from(wire: &crate::events::wire::SkillDiagnosticSeverity) -> Self {
        match wire {
            crate::events::wire::SkillDiagnosticSeverity::Warning => Self::Warning,
            crate::events::wire::SkillDiagnosticSeverity::Error => Self::Error,
        }
    }
}

impl From<&crate::events::wire::RpcSkillDiagnostic> for SkillDiagnostic {
    fn from(wire: &crate::events::wire::RpcSkillDiagnostic) -> Self {
        Self {
            code: wire.code.to_string(),
            severity: SkillDiagnosticSeverity::from(&wire.severity),
            message: wire.message.clone(),
            source: SkillSource::from(&wire.source),
            path: wire.path.clone(),
        }
    }
}

impl From<&crate::events::wire::RpcSkillCatalogSnapshot> for SkillCatalogSnapshot {
    fn from(wire: &crate::events::wire::RpcSkillCatalogSnapshot) -> Self {
        Self {
            entries: wire.entries.iter().map(SkillCatalogEntry::from).collect(),
            commands: wire.commands.iter().map(PluginCommandEntry::from).collect(),
            diagnostics: wire.diagnostics.iter().map(SkillDiagnostic::from).collect(),
            project_trusted: wire.project_trusted,
        }
    }
}

impl From<&crate::events::wire::RpcMcpServerSnapshotStatus> for McpServerStatus {
    fn from(wire: &crate::events::wire::RpcMcpServerSnapshotStatus) -> Self {
        match wire {
            crate::events::wire::RpcMcpServerSnapshotStatus::Connecting => Self::Connecting,
            crate::events::wire::RpcMcpServerSnapshotStatus::Connected => Self::Connected,
            crate::events::wire::RpcMcpServerSnapshotStatus::Disconnected => Self::Disconnected,
            crate::events::wire::RpcMcpServerSnapshotStatus::Unavailable => Self::Unavailable,
            crate::events::wire::RpcMcpServerSnapshotStatus::Disabled => Self::Disabled,
        }
    }
}

impl From<&crate::events::wire::RpcMcpServerSnapshotSignIn> for McpSignIn {
    fn from(wire: &crate::events::wire::RpcMcpServerSnapshotSignIn) -> Self {
        match wire {
            crate::events::wire::RpcMcpServerSnapshotSignIn::Required => Self::Required,
            crate::events::wire::RpcMcpServerSnapshotSignIn::SignedIn => Self::SignedIn,
            crate::events::wire::RpcMcpServerSnapshotSignIn::Available => Self::Available,
        }
    }
}

impl From<&crate::events::wire::RpcMcpHeaderFrom> for McpHeaderFrom {
    fn from(wire: &crate::events::wire::RpcMcpHeaderFrom) -> Self {
        Self {
            header: wire.header.to_string(),
            variable: wire.variable.to_string(),
            scheme: wire.scheme.clone(),
        }
    }
}

impl From<&crate::events::wire::RpcMcpServerLaunch> for McpServerLaunch {
    fn from(wire: &crate::events::wire::RpcMcpServerLaunch) -> Self {
        Self {
            command: wire.command.clone(),
            args: wire.args.clone(),
            url: wire.url.clone(),
            env_names: wire.env_names.clone(),
            env_from: wire.env_from.clone(),
            header_names: wire.header_names.clone(),
            headers_from: wire.headers_from.iter().map(McpHeaderFrom::from).collect(),
        }
    }
}

impl From<&crate::events::wire::RpcMcpServerSnapshot> for McpServerSnapshot {
    fn from(wire: &crate::events::wire::RpcMcpServerSnapshot) -> Self {
        Self {
            name: wire.name.to_string(),
            status: McpServerStatus::from(&wire.status),
            tool_names: wire.tool_names.clone(),
            read_only_tool_names: wire.read_only_tool_names.clone(),
            read_only_hint_tool_names: wire.read_only_hint_tool_names.clone(),
            error: wire.error.clone(),
            launch: wire.launch.as_ref().map(McpServerLaunch::from),
            sign_in: wire.sign_in.as_ref().map(McpSignIn::from),
        }
    }
}

impl From<&crate::events::wire::RpcMcpServerPreview> for McpServerPreview {
    fn from(wire: &crate::events::wire::RpcMcpServerPreview) -> Self {
        Self {
            name: wire.name.to_string(),
            launch: McpServerLaunch::from(&wire.launch),
        }
    }
}

impl From<&crate::events::wire::RpcMcpStatusSnapshot> for McpStatusSnapshot {
    fn from(wire: &crate::events::wire::RpcMcpStatusSnapshot) -> Self {
        Self {
            servers: wire.servers.iter().map(McpServerSnapshot::from).collect(),
        }
    }
}

fn plugin_diagnostic_code_str(code: &crate::events::wire::PluginDiagnosticCode) -> &'static str {
    use crate::events::wire::PluginDiagnosticCode;
    match code {
        PluginDiagnosticCode::UnsupportedHooks => "unsupported-hooks",
        PluginDiagnosticCode::UnsupportedAgents => "unsupported-agents",
        PluginDiagnosticCode::UnsupportedLsp => "unsupported-lsp",
        PluginDiagnosticCode::McpConfirmationRequired => "mcp-confirmation-required",
        PluginDiagnosticCode::MissingComponentPath => "missing-component-path",
        PluginDiagnosticCode::InvalidMcpConfig => "invalid-mcp-config",
        PluginDiagnosticCode::FallbackManifest => "fallback-manifest",
        PluginDiagnosticCode::InvalidProjectSettings => "invalid-project-settings",
    }
}

impl From<&crate::events::wire::PluginScope> for PluginScope {
    fn from(wire: &crate::events::wire::PluginScope) -> Self {
        match wire {
            crate::events::wire::PluginScope::User => Self::User,
            crate::events::wire::PluginScope::Project => Self::Project,
        }
    }
}

impl From<&crate::events::wire::PluginDiagnosticSeverity> for PluginDiagnosticSeverity {
    fn from(wire: &crate::events::wire::PluginDiagnosticSeverity) -> Self {
        match wire {
            crate::events::wire::PluginDiagnosticSeverity::Info => Self::Info,
            crate::events::wire::PluginDiagnosticSeverity::Warning => Self::Warning,
            crate::events::wire::PluginDiagnosticSeverity::Error => Self::Error,
        }
    }
}

impl From<&crate::events::wire::RpcPluginDiagnostic> for PluginDiagnostic {
    fn from(wire: &crate::events::wire::RpcPluginDiagnostic) -> Self {
        Self {
            code: plugin_diagnostic_code_str(&wire.code).to_owned(),
            severity: PluginDiagnosticSeverity::from(&wire.severity),
            message: wire.message.clone(),
            path: wire.path.clone(),
        }
    }
}

impl From<&crate::events::wire::MarketplaceSourceKind> for MarketplaceSourceKind {
    fn from(wire: &crate::events::wire::MarketplaceSourceKind) -> Self {
        match wire {
            crate::events::wire::MarketplaceSourceKind::Github => Self::Github,
            crate::events::wire::MarketplaceSourceKind::Git => Self::Git,
            crate::events::wire::MarketplaceSourceKind::Local => Self::Local,
        }
    }
}

impl From<&crate::events::wire::RpcMarketplacePluginEntry> for MarketplacePluginEntry {
    fn from(wire: &crate::events::wire::RpcMarketplacePluginEntry) -> Self {
        Self {
            name: wire.name.to_string(),
            description: wire.description.clone(),
            version: wire.version.clone(),
        }
    }
}

impl From<&crate::events::wire::RpcPluginMarketplaceSummary> for PluginMarketplaceSummary {
    fn from(wire: &crate::events::wire::RpcPluginMarketplaceSummary) -> Self {
        Self {
            name: wire.name.to_string(),
            source_kind: MarketplaceSourceKind::from(&wire.source_kind),
            source: wire.source.to_string(),
            git_ref: wire.ref_.clone(),
            commit_sha: wire.commit_sha.clone(),
            plugin_count: wire.plugin_count,
            plugins: wire
                .plugins
                .iter()
                .map(MarketplacePluginEntry::from)
                .collect(),
            updated_at: wire.updated_at.to_string(),
            diagnostics: wire
                .diagnostics
                .iter()
                .map(PluginDiagnostic::from)
                .collect(),
            scope: PluginScope::from(&wire.scope),
        }
    }
}

impl From<&crate::events::wire::RpcPluginMcpServerSummary> for PluginMcpServerSummary {
    fn from(wire: &crate::events::wire::RpcPluginMcpServerSummary) -> Self {
        Self {
            name: wire.name.to_string(),
            approved: wire.approved,
            launch: wire.launch.as_ref().map(McpServerLaunch::from),
            error: wire.error.clone(),
        }
    }
}

impl From<&crate::events::wire::RpcInstalledPluginSummary> for InstalledPluginSummary {
    fn from(wire: &crate::events::wire::RpcInstalledPluginSummary) -> Self {
        Self {
            plugin_id: wire.plugin_id.to_string(),
            name: wire.name.to_string(),
            marketplace: wire.marketplace.to_string(),
            version: wire.version.clone(),
            description: wire.description.clone(),
            enabled: wire.enabled,
            commit_sha: wire.commit_sha.to_string(),
            skill_names: wire.skill_names.clone(),
            command_names: wire.command_names.clone(),
            mcp_server_names: wire.mcp_server_names.clone(),
            mcp_servers: wire
                .mcp_servers
                .iter()
                .map(PluginMcpServerSummary::from)
                .collect(),
            unsupported_hooks: wire.unsupported_hooks.clone(),
            unsupported_agents: wire.unsupported_agents.clone(),
            unsupported_lsp: wire.unsupported_lsp.clone(),
            diagnostics: wire
                .diagnostics
                .iter()
                .map(PluginDiagnostic::from)
                .collect(),
            scope: PluginScope::from(&wire.scope),
        }
    }
}

impl From<&crate::events::wire::RpcPendingProjectMarketplace> for PendingProjectMarketplace {
    fn from(wire: &crate::events::wire::RpcPendingProjectMarketplace) -> Self {
        Self {
            name: wire.name.to_string(),
            source_kind: MarketplaceSourceKind::from(&wire.source_kind),
            source: wire.source.to_string(),
            git_ref: wire.ref_.clone(),
            source_file: wire.source_file.to_string(),
            requires_confirmation: wire.requires_confirmation,
        }
    }
}

impl From<&crate::events::wire::RpcPendingProjectPlugin> for PendingProjectPlugin {
    fn from(wire: &crate::events::wire::RpcPendingProjectPlugin) -> Self {
        Self {
            plugin_id: wire.plugin_id.to_string(),
            name: wire.name.to_string(),
            marketplace: wire.marketplace.to_string(),
            marketplace_registered: wire.marketplace_registered,
            marketplace_source_kind: wire
                .marketplace_source_kind
                .as_ref()
                .map(MarketplaceSourceKind::from),
            marketplace_source: wire.marketplace_source.clone(),
            marketplace_ref: wire.marketplace_ref.clone(),
            requires_confirmation: wire.requires_confirmation,
            source_file: wire.source_file.to_string(),
        }
    }
}

impl From<&crate::events::wire::RpcPluginsSnapshot> for PluginsSnapshot {
    fn from(wire: &crate::events::wire::RpcPluginsSnapshot) -> Self {
        Self {
            marketplaces: wire
                .marketplaces
                .iter()
                .map(PluginMarketplaceSummary::from)
                .collect(),
            plugins: wire
                .plugins
                .iter()
                .map(InstalledPluginSummary::from)
                .collect(),
            project_trusted: wire.project_trusted,
            pending_marketplaces: wire
                .pending_marketplaces
                .iter()
                .map(PendingProjectMarketplace::from)
                .collect(),
            pending_plugins: wire
                .pending_plugins
                .iter()
                .map(PendingProjectPlugin::from)
                .collect(),
            project_diagnostics: wire
                .project_diagnostics
                .iter()
                .map(PluginDiagnostic::from)
                .collect(),
        }
    }
}
