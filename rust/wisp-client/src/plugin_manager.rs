//! Frontend-neutral `/plugin` overlay state machine and detail formatting.

use crate::commands::PluginCommand;
use crate::mcp_manager::launch_rows;
use crate::reducer::{UiAction, UiState};
use crate::text_sanitize::sanitize_control_text;
use std::collections::HashMap;
use wisp_protocol::events::{
    InstalledPluginSummary, PluginDiagnostic, PluginMarketplaceSummary, PluginsSnapshot,
};

/// Upper byte bound for marketplace source inputs (matching RPC validation).
pub const PLUGIN_SOURCE_MAX_BYTES: usize = 2048;
/// Upper byte bound for plugin install spec inputs (matching RPC validation).
pub const PLUGIN_SPEC_MAX_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PluginTab {
    #[default]
    Installed,
    Discover,
    Marketplaces,
}

impl PluginTab {
    pub const ALL: [Self; 3] = [Self::Installed, Self::Discover, Self::Marketplaces];

    pub fn index(self) -> usize {
        match self {
            Self::Installed => 0,
            Self::Discover => 1,
            Self::Marketplaces => 2,
        }
    }

    pub fn from_index(index: usize) -> Option<Self> {
        Self::ALL.get(index).copied()
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Installed => "Installed",
            Self::Discover => "Discover",
            Self::Marketplaces => "Marketplaces",
        }
    }

    pub fn next(self) -> Self {
        Self::ALL[(self.index() + 1) % Self::ALL.len()]
    }

    pub fn prev(self) -> Self {
        Self::ALL[(self.index() + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

// Consumed immediately per key/paste event; boxing UiAction only adds allocation noise.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum PluginAction {
    None,
    Close,
    Dispatch(UiAction),
}

/// Paint-guarded choice selector with no implicit default until rendered.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PluginPick {
    selected: Option<usize>,
    painted: bool,
    rendered: Option<usize>,
}

impl PluginPick {
    pub fn selected(&self) -> Option<usize> {
        self.selected
    }

    pub fn step(&mut self, forward: bool, count: usize) {
        if count == 0 {
            self.selected = None;
            return;
        }
        self.selected = Some(match (self.selected, forward) {
            (None, true) => 0,
            (None, false) => count - 1,
            (Some(index), true) => (index + 1) % count,
            (Some(index), false) => (index + count - 1) % count,
        });
    }

    pub fn chosen_selected(&self) -> Option<usize> {
        if !self.painted {
            return None;
        }
        self.selected.filter(|index| self.rendered == Some(*index))
    }

    pub fn chosen_index(&self, index: usize, count: usize) -> Option<usize> {
        if !self.painted || index >= count {
            return None;
        }
        Some(index)
    }

    pub fn invalidate(&mut self) {
        self.painted = false;
        self.rendered = None;
    }

    pub fn mark_painted(&mut self, visible: bool) {
        self.painted = visible;
        self.rendered = if visible { self.selected } else { None };
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PluginInputKind {
    AddMarketplace,
    InstallSpec,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PluginTextInput {
    pub kind: PluginInputKind,
    pub value: String,
}

impl PluginTextInput {
    pub fn new(kind: PluginInputKind) -> Self {
        Self {
            kind,
            value: String::new(),
        }
    }

    pub fn title(&self) -> &'static str {
        match self.kind {
            PluginInputKind::AddMarketplace => "Add marketplace",
            PluginInputKind::InstallSpec => "Install plugin",
        }
    }

    pub fn prompt(&self) -> &'static str {
        match self.kind {
            PluginInputKind::AddMarketplace => "GitHub owner/repo, git URL, or local path:",
            PluginInputKind::InstallSpec => "Plugin spec (name or name@marketplace):",
        }
    }

    pub fn max_bytes(&self) -> usize {
        match self.kind {
            PluginInputKind::AddMarketplace => PLUGIN_SOURCE_MAX_BYTES,
            PluginInputKind::InstallSpec => PLUGIN_SPEC_MAX_BYTES,
        }
    }

    pub fn push_char(&mut self, ch: char) {
        if ch.is_control() {
            return;
        }
        if self.value.len() + ch.len_utf8() <= self.max_bytes() {
            self.value.push(ch);
        }
    }

    pub fn push_str(&mut self, text: &str) {
        for ch in text.chars().filter(|ch| !ch.is_control()) {
            if self.value.len() + ch.len_utf8() > self.max_bytes() {
                break;
            }
            self.value.push(ch);
        }
    }

    pub fn backspace(&mut self) {
        self.value.pop();
    }

    pub fn into_command(&self) -> Option<PluginCommand> {
        let trimmed = self.value.trim();
        if trimmed.is_empty() {
            return None;
        }
        Some(match self.kind {
            PluginInputKind::AddMarketplace => PluginCommand::MarketplaceAdd {
                source: trimmed.to_owned(),
                name: None,
                git_ref: None,
            },
            PluginInputKind::InstallSpec => PluginCommand::Install {
                spec: trimmed.to_owned(),
            },
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PluginConfirmKind {
    Uninstall {
        plugin_id: String,
    },
    RemoveMarketplace {
        name: String,
        installed_count: usize,
    },
    RevokeMcp {
        plugin_id: String,
        server_name: String,
    },
    SelectMcp {
        plugin_id: String,
        /// `(server_name, approved)` pairs capped to fit single-digit choices (`1..=8`).
        servers: Vec<(String, bool)>,
    },
}

impl PluginConfirmKind {
    pub fn title(&self) -> String {
        match self {
            Self::Uninstall { plugin_id } => {
                format!("Uninstall {}", sanitize_control_text(plugin_id))
            }
            Self::RemoveMarketplace { name, .. } => {
                format!("Remove marketplace {}", sanitize_control_text(name))
            }
            Self::RevokeMcp {
                plugin_id,
                server_name,
            } => format!(
                "Revoke MCP {} on {}",
                sanitize_control_text(server_name),
                sanitize_control_text(plugin_id)
            ),
            Self::SelectMcp { plugin_id, .. } => {
                format!("Manage MCP on {}", sanitize_control_text(plugin_id))
            }
        }
    }

    pub fn choices(&self) -> Vec<String> {
        match self {
            Self::Uninstall { .. } => vec![
                "Uninstall (keep persistent data)".into(),
                "Uninstall and purge data".into(),
                "Cancel".into(),
            ],
            Self::RemoveMarketplace {
                installed_count, ..
            } => {
                if *installed_count > 0 {
                    vec![
                        "Force remove marketplace (keep installed plugins)".into(),
                        "Cancel".into(),
                    ]
                } else {
                    vec!["Remove marketplace".into(), "Cancel".into()]
                }
            }
            Self::RevokeMcp { .. } => vec!["Revoke MCP server approval".into(), "Cancel".into()],
            Self::SelectMcp { servers, .. } => {
                let mut rows: Vec<String> = servers
                    .iter()
                    .take(8)
                    .map(|(name, approved)| {
                        let clean = sanitize_control_text(name);
                        if *approved {
                            format!("Revoke {clean}")
                        } else {
                            format!("Approve {clean}")
                        }
                    })
                    .collect();
                rows.push("Cancel".into());
                rows
            }
        }
    }

    pub fn details(&self) -> Vec<String> {
        match self {
            Self::Uninstall { plugin_id } => {
                vec![format!("Plugin: {}", sanitize_control_text(plugin_id))]
            }
            Self::RemoveMarketplace {
                name,
                installed_count,
            } => {
                let mut rows = vec![format!("Marketplace: {}", sanitize_control_text(name))];
                if *installed_count > 0 {
                    rows.push(format!(
                        "{installed_count} installed plugin{} will remain installed.",
                        if *installed_count == 1 { "" } else { "s" }
                    ));
                    rows.push(
                        "Uninstall them separately to remove plugins or MCP approvals.".into(),
                    );
                }
                rows
            }
            Self::RevokeMcp {
                plugin_id,
                server_name,
            } => vec![
                format!("Plugin: {}", sanitize_control_text(plugin_id)),
                format!("MCP server: {}", sanitize_control_text(server_name)),
                "Disables this server until explicitly approved again.".into(),
            ],
            Self::SelectMcp { plugin_id, .. } => vec![
                format!("Plugin: {}", sanitize_control_text(plugin_id)),
                "Choose a bundled MCP server to approve or revoke.".into(),
            ],
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PluginConfirm {
    pub kind: PluginConfirmKind,
    pub pick: PluginPick,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PluginFlow {
    Input(PluginTextInput),
    Confirm(PluginConfirm),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiscoverEntry {
    pub plugin_id: String,
    pub name: String,
    pub marketplace: String,
    pub version: Option<String>,
    pub description: String,
    pub installed: bool,
    pub enabled: Option<bool>,
}

pub fn snapshot_of(state: &UiState) -> Option<&PluginsSnapshot> {
    state.plugins.snapshot.as_deref()
}

pub fn discover_entries(snapshot: &PluginsSnapshot) -> Vec<DiscoverEntry> {
    let installed_by_id: HashMap<&str, &InstalledPluginSummary> = snapshot
        .plugins
        .iter()
        .map(|p| (p.plugin_id.as_str(), p))
        .collect();
    let mut entries = Vec::new();
    for marketplace in &snapshot.marketplaces {
        for plugin in &marketplace.plugins {
            let plugin_id = format!("{}@{}", plugin.name, marketplace.name);
            let installed = installed_by_id.get(plugin_id.as_str()).copied();
            entries.push(DiscoverEntry {
                plugin_id,
                name: plugin.name.clone(),
                marketplace: marketplace.name.clone(),
                version: plugin.version.clone(),
                description: plugin.description.clone(),
                installed: installed.is_some(),
                enabled: installed.map(|item| item.enabled),
            });
        }
    }
    entries.sort_by(|left, right| {
        left.name
            .to_ascii_lowercase()
            .cmp(&right.name.to_ascii_lowercase())
            .then_with(|| {
                left.marketplace
                    .to_ascii_lowercase()
                    .cmp(&right.marketplace.to_ascii_lowercase())
            })
            .then_with(|| left.plugin_id.cmp(&right.plugin_id))
    });
    entries
}

pub fn short_rev(commit_sha: Option<&str>) -> String {
    match commit_sha {
        Some(sha) => sanitize_control_text(sha).chars().take(12).collect(),
        None => "local".into(),
    }
}

fn push_diagnostics(lines: &mut Vec<String>, diagnostics: &[PluginDiagnostic]) {
    if diagnostics.is_empty() {
        return;
    }
    lines.push(String::new());
    lines.push("Diagnostics:".into());
    for diagnostic in diagnostics {
        let loc = diagnostic
            .path
            .as_deref()
            .map(|p| format!(" ({})", sanitize_control_text(p)))
            .unwrap_or_default();
        lines.push(format!(
            "  - {} {}{loc}: {}",
            diagnostic.severity.as_str(),
            sanitize_control_text(&diagnostic.code),
            sanitize_control_text(&diagnostic.message),
        ));
    }
}

pub fn installed_detail(plugin: &InstalledPluginSummary) -> Vec<String> {
    let version = plugin
        .version
        .as_deref()
        .map(sanitize_control_text)
        .filter(|v| !v.is_empty())
        .map(|v| format!(" v{v}"))
        .unwrap_or_default();
    let mut lines = vec![
        format!(
            "{}{version}  [{}]",
            sanitize_control_text(&plugin.plugin_id),
            if plugin.enabled {
                "enabled"
            } else {
                "disabled"
            }
        ),
        format!(
            "marketplace: {}   commit: {}",
            sanitize_control_text(&plugin.marketplace),
            short_rev(Some(&plugin.commit_sha)),
        ),
    ];
    if !plugin.description.is_empty() {
        lines.push(sanitize_control_text(&plugin.description));
    }

    lines.push(String::new());
    if plugin.skill_names.is_empty() {
        lines.push("Skills: none".into());
    } else {
        let joined = plugin
            .skill_names
            .iter()
            .map(|s| sanitize_control_text(s))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("Skills ({}): {joined}", plugin.skill_names.len()));
    }

    if plugin.command_names.is_empty() {
        lines.push("Commands: none".into());
    } else {
        let joined = plugin
            .command_names
            .iter()
            .map(|s| sanitize_control_text(s))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!(
            "Commands ({}): {joined}",
            plugin.command_names.len()
        ));
    }

    lines.push(String::new());
    if !plugin.mcp_servers.is_empty() {
        lines.push(format!("MCP servers ({}):", plugin.mcp_servers.len()));
        for server in &plugin.mcp_servers {
            let state = if server.error.is_some() {
                "invalid config"
            } else if server.approved {
                "approved"
            } else {
                "pending confirmation"
            };
            lines.push(format!(
                "  • {}  [{state}]",
                sanitize_control_text(&server.name)
            ));
            if let Some(error) = &server.error {
                lines.push(format!("    error: {}", sanitize_control_text(error)));
            }
            if let Some(launch) = &server.launch {
                for row in launch_rows(launch) {
                    lines.push(format!("    {}", sanitize_control_text(&row)));
                }
            }
        }
    } else if !plugin.mcp_server_names.is_empty() {
        let joined = plugin
            .mcp_server_names
            .iter()
            .map(|s| sanitize_control_text(s))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!(
            "MCP servers ({}, pending confirmation): {joined}",
            plugin.mcp_server_names.len()
        ));
    } else {
        lines.push("MCP servers: none".into());
    }

    let mut unsupported = Vec::new();
    if !plugin.unsupported_hooks.is_empty() {
        unsupported.push(format!(
            "hooks ({}): {}",
            plugin.unsupported_hooks.len(),
            plugin
                .unsupported_hooks
                .iter()
                .map(|p| sanitize_control_text(p))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !plugin.unsupported_agents.is_empty() {
        unsupported.push(format!(
            "agents ({}): {}",
            plugin.unsupported_agents.len(),
            plugin
                .unsupported_agents
                .iter()
                .map(|p| sanitize_control_text(p))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !plugin.unsupported_lsp.is_empty() {
        unsupported.push(format!(
            "lsp ({}): {}",
            plugin.unsupported_lsp.len(),
            plugin
                .unsupported_lsp
                .iter()
                .map(|p| sanitize_control_text(p))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !unsupported.is_empty() {
        lines.push(String::new());
        lines.push("Skipped components:".into());
        for row in unsupported {
            lines.push(format!("  - {row}"));
        }
    }

    push_diagnostics(&mut lines, &plugin.diagnostics);
    lines
}

pub fn discover_detail(entry: &DiscoverEntry) -> Vec<String> {
    let version = entry
        .version
        .as_deref()
        .map(sanitize_control_text)
        .filter(|v| !v.is_empty())
        .map(|v| format!(" v{v}"))
        .unwrap_or_default();
    let status = match entry.enabled {
        Some(true) => "installed (enabled)",
        Some(false) => "installed (disabled)",
        None => "available",
    };
    let mut lines = vec![
        format!(
            "{}{version}  [{status}]",
            sanitize_control_text(&entry.plugin_id)
        ),
        format!("marketplace: {}", sanitize_control_text(&entry.marketplace)),
    ];
    if !entry.description.is_empty() {
        lines.push(String::new());
        lines.push(sanitize_control_text(&entry.description));
    }
    lines.push(String::new());
    if entry.installed {
        lines.push("Switch to Installed tab to enable/disable, update, or configure MCP.".into());
    } else {
        lines.push(format!(
            "Press Enter or i to install {}.",
            sanitize_control_text(&entry.plugin_id)
        ));
    }
    lines
}

pub fn marketplace_detail(
    marketplace: &PluginMarketplaceSummary,
    installed_plugins: &[InstalledPluginSummary],
) -> Vec<String> {
    let installed_count = installed_plugins
        .iter()
        .filter(|p| p.marketplace == marketplace.name)
        .count();
    let mut lines = vec![
        format!(
            "{}  [{}]",
            sanitize_control_text(&marketplace.name),
            marketplace.source_kind.as_str()
        ),
        format!("source: {}", sanitize_control_text(&marketplace.source)),
        format!(
            "ref: {}   commit: {}",
            marketplace
                .git_ref
                .as_deref()
                .map(sanitize_control_text)
                .unwrap_or_else(|| "default".into()),
            short_rev(marketplace.commit_sha.as_deref()),
        ),
        format!(
            "plugins listed: {}   installed from here: {installed_count}",
            marketplace.plugin_count
        ),
        format!(
            "updated: {}",
            sanitize_control_text(&marketplace.updated_at)
        ),
    ];
    if !marketplace.plugins.is_empty() {
        lines.push(String::new());
        lines.push("Catalog:".into());
        for entry in &marketplace.plugins {
            let version = entry
                .version
                .as_deref()
                .map(sanitize_control_text)
                .filter(|v| !v.is_empty())
                .map(|v| format!(" v{v}"))
                .unwrap_or_default();
            lines.push(format!(
                "  • {}{version}",
                sanitize_control_text(&entry.name)
            ));
        }
    }
    push_diagnostics(&mut lines, &marketplace.diagnostics);
    lines
}

#[derive(Default)]
pub struct PluginManager {
    tab: PluginTab,
    selected_installed: Option<String>,
    selected_discover: Option<String>,
    selected_marketplace: Option<String>,
    rendered: Option<String>,
    flow: Option<PluginFlow>,
    notice: Option<String>,
}

impl PluginManager {
    pub fn tab(&self) -> PluginTab {
        self.tab
    }

    pub fn flow(&self) -> Option<&PluginFlow> {
        self.flow.as_ref()
    }

    pub fn is_flow_active(&self) -> bool {
        self.flow.is_some()
    }

    pub fn is_typing_input(&self) -> bool {
        matches!(self.flow, Some(PluginFlow::Input(_)))
    }

    pub fn is_awaiting_choice(&self) -> bool {
        matches!(self.flow, Some(PluginFlow::Confirm(_)))
    }

    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    pub fn set_tab(&mut self, tab: PluginTab) {
        if self.flow.is_some() || self.tab == tab {
            return;
        }
        self.tab = tab;
        self.notice = None;
        self.rendered = None;
    }

    pub fn step_tab(&mut self, forward: bool) {
        let next = if forward {
            self.tab.next()
        } else {
            self.tab.prev()
        };
        self.set_tab(next);
    }

    pub fn invalidate(&mut self) {
        self.rendered = None;
        if let Some(PluginFlow::Confirm(confirm)) = &mut self.flow {
            confirm.pick.invalidate();
        }
    }

    pub fn mark_browse_rendered(&mut self, key: Option<String>) {
        self.rendered = key;
    }

    pub fn mark_confirm_painted(&mut self, visible: bool) {
        if let Some(PluginFlow::Confirm(confirm)) = &mut self.flow {
            confirm.pick.mark_painted(visible);
        }
    }

    fn selected_slot_mut(&mut self) -> &mut Option<String> {
        match self.tab {
            PluginTab::Installed => &mut self.selected_installed,
            PluginTab::Discover => &mut self.selected_discover,
            PluginTab::Marketplaces => &mut self.selected_marketplace,
        }
    }

    pub fn current_keys(&self, state: &UiState) -> Vec<String> {
        let Some(snapshot) = snapshot_of(state) else {
            return Vec::new();
        };
        match self.tab {
            PluginTab::Installed => snapshot
                .plugins
                .iter()
                .map(|p| p.plugin_id.clone())
                .collect(),
            PluginTab::Discover => discover_entries(snapshot)
                .into_iter()
                .map(|e| e.plugin_id)
                .collect(),
            PluginTab::Marketplaces => snapshot
                .marketplaces
                .iter()
                .map(|m| m.name.clone())
                .collect(),
        }
    }

    pub fn selected_key(&self, state: &UiState) -> Option<String> {
        let keys = self.current_keys(state);
        if keys.is_empty() {
            return None;
        }
        let stored = match self.tab {
            PluginTab::Installed => self.selected_installed.as_deref(),
            PluginTab::Discover => self.selected_discover.as_deref(),
            PluginTab::Marketplaces => self.selected_marketplace.as_deref(),
        };
        if let Some(key) = stored.filter(|key| keys.iter().any(|known| known == key)) {
            return Some(key.to_owned());
        }
        Some(keys[0].clone())
    }

    pub fn move_selection(&mut self, forward: bool, state: &UiState) -> bool {
        if self.flow.is_some() {
            return false;
        }
        let keys = self.current_keys(state);
        if keys.is_empty() {
            return false;
        }
        let current_key = self.selected_key(state);
        let current_idx = current_key
            .as_deref()
            .and_then(|key| keys.iter().position(|known| known == key))
            .unwrap_or(0);
        let next = if forward {
            (current_idx + 1).min(keys.len() - 1)
        } else {
            current_idx.saturating_sub(1)
        };
        *self.selected_slot_mut() = Some(keys[next].clone());
        self.rendered = None;
        true
    }

    fn rendered_key(&self, state: &UiState) -> Option<String> {
        let selected = self.selected_key(state)?;
        (self.rendered.as_deref() == Some(selected.as_str())).then_some(selected)
    }

    pub fn rendered_selection(&self) -> Option<&str> {
        self.rendered.as_deref()
    }

    fn ready_for_change(&mut self, state: &UiState) -> bool {
        let reason = if state.plugins.pending() {
            "Wait for the current plugin operation to finish."
        } else if !state.can_select_model() {
            "Wait for the current operation before managing plugins."
        } else {
            return true;
        };
        self.notice = Some(reason.into());
        false
    }

    pub fn escape(&mut self) -> PluginAction {
        match self.flow.take() {
            Some(_) => {
                self.notice = None;
                PluginAction::None
            }
            None => PluginAction::Close,
        }
    }

    pub fn refresh(&mut self, state: &UiState) -> PluginAction {
        if self.flow.is_some() {
            return PluginAction::None;
        }
        if state.plugins.pending() {
            self.notice = Some("Wait for the current plugin operation to finish.".into());
            return PluginAction::None;
        }
        self.notice = None;
        PluginAction::Dispatch(UiAction::Plugin(PluginCommand::Open))
    }

    pub fn begin_add_marketplace(&mut self, state: &UiState) {
        if self.flow.is_some() || !self.ready_for_change(state) {
            return;
        }
        self.notice = None;
        self.flow = Some(PluginFlow::Input(PluginTextInput::new(
            PluginInputKind::AddMarketplace,
        )));
    }

    pub fn begin_install(&mut self, state: &UiState) -> PluginAction {
        if self.flow.is_some() {
            return PluginAction::None;
        }
        if self.tab == PluginTab::Discover {
            let Some(key) = self.rendered_key(state) else {
                return PluginAction::None;
            };
            let Some(snapshot) = snapshot_of(state) else {
                return PluginAction::None;
            };
            let entries = discover_entries(snapshot);
            let Some(entry) = entries.into_iter().find(|item| item.plugin_id == key) else {
                return PluginAction::None;
            };
            if entry.installed {
                self.notice = Some(format!(
                    "{} is already installed.",
                    sanitize_control_text(&entry.plugin_id)
                ));
                return PluginAction::None;
            }
            if !self.ready_for_change(state) {
                return PluginAction::None;
            }
            self.notice = None;
            return PluginAction::Dispatch(UiAction::Plugin(PluginCommand::Install {
                spec: entry.plugin_id,
            }));
        }
        if !self.ready_for_change(state) {
            return PluginAction::None;
        }
        self.notice = None;
        self.flow = Some(PluginFlow::Input(PluginTextInput::new(
            PluginInputKind::InstallSpec,
        )));
        PluginAction::None
    }

    pub fn toggle_enabled(&mut self, state: &UiState) -> PluginAction {
        if self.flow.is_some() || self.tab != PluginTab::Installed {
            return PluginAction::None;
        }
        let Some(key) = self.rendered_key(state) else {
            return PluginAction::None;
        };
        let Some(plugin) =
            snapshot_of(state).and_then(|s| s.plugins.iter().find(|item| item.plugin_id == key))
        else {
            return PluginAction::None;
        };
        if !self.ready_for_change(state) {
            return PluginAction::None;
        }
        self.notice = None;
        PluginAction::Dispatch(UiAction::Plugin(PluginCommand::SetEnabled {
            spec: plugin.plugin_id.clone(),
            enabled: !plugin.enabled,
        }))
    }

    pub fn update_selected(&mut self, all: bool, state: &UiState) -> PluginAction {
        if self.flow.is_some() || self.tab == PluginTab::Discover {
            return PluginAction::None;
        }
        match self.tab {
            PluginTab::Installed => {
                if snapshot_of(state).is_none_or(|s| s.plugins.is_empty()) {
                    self.notice = Some("No plugins installed.".into());
                    return PluginAction::None;
                }
                let Some(key) = self.rendered_key(state) else {
                    return PluginAction::None;
                };
                if !self.ready_for_change(state) {
                    return PluginAction::None;
                }
                let spec = (!all).then_some(key);
                self.notice = None;
                PluginAction::Dispatch(UiAction::Plugin(PluginCommand::Update { spec }))
            }
            PluginTab::Marketplaces => {
                if snapshot_of(state).is_none_or(|s| s.marketplaces.is_empty()) {
                    self.notice = Some("No plugin marketplaces registered.".into());
                    return PluginAction::None;
                }
                let Some(key) = self.rendered_key(state) else {
                    return PluginAction::None;
                };
                if !self.ready_for_change(state) {
                    return PluginAction::None;
                }
                let name = (!all).then_some(key);
                self.notice = None;
                PluginAction::Dispatch(UiAction::Plugin(PluginCommand::MarketplaceUpdate { name }))
            }
            PluginTab::Discover => PluginAction::None,
        }
    }

    pub fn begin_remove(&mut self, state: &UiState) {
        if self.flow.is_some() {
            return;
        }
        match self.tab {
            PluginTab::Installed => {
                let Some(key) = self.rendered_key(state) else {
                    return;
                };
                if !self.ready_for_change(state) {
                    return;
                }
                self.notice = None;
                self.flow = Some(PluginFlow::Confirm(PluginConfirm {
                    kind: PluginConfirmKind::Uninstall { plugin_id: key },
                    pick: PluginPick::default(),
                }));
            }
            PluginTab::Marketplaces => {
                let Some(key) = self.rendered_key(state) else {
                    return;
                };
                let Some(snapshot) = snapshot_of(state) else {
                    return;
                };
                let installed_count = snapshot
                    .plugins
                    .iter()
                    .filter(|p| p.marketplace == key)
                    .count();
                if !self.ready_for_change(state) {
                    return;
                }
                self.notice = None;
                self.flow = Some(PluginFlow::Confirm(PluginConfirm {
                    kind: PluginConfirmKind::RemoveMarketplace {
                        name: key,
                        installed_count,
                    },
                    pick: PluginPick::default(),
                }));
            }
            PluginTab::Discover => {}
        }
    }

    pub fn manage_mcp(&mut self, state: &UiState) -> PluginAction {
        if self.flow.is_some() || self.tab != PluginTab::Installed {
            return PluginAction::None;
        }
        let Some(key) = self.rendered_key(state) else {
            return PluginAction::None;
        };
        let Some(plugin) =
            snapshot_of(state).and_then(|s| s.plugins.iter().find(|item| item.plugin_id == key))
        else {
            return PluginAction::None;
        };
        if !self.ready_for_change(state) {
            return PluginAction::None;
        }
        let actionable: Vec<(String, bool)> = plugin
            .mcp_servers
            .iter()
            .filter(|s| s.approved || (s.error.is_none() && s.launch.is_some()))
            .map(|s| (s.name.clone(), s.approved))
            .collect();
        if actionable.len() > 1 {
            self.notice = None;
            self.flow = Some(PluginFlow::Confirm(PluginConfirm {
                kind: PluginConfirmKind::SelectMcp {
                    plugin_id: plugin.plugin_id.clone(),
                    servers: actionable,
                },
                pick: PluginPick::default(),
            }));
            return PluginAction::None;
        }
        if let Some((server_name, approved)) = actionable.into_iter().next() {
            self.notice = None;
            if !approved {
                return PluginAction::Dispatch(UiAction::Plugin(PluginCommand::McpApprove {
                    spec: plugin.plugin_id.clone(),
                    server_name: Some(server_name),
                }));
            }
            self.flow = Some(PluginFlow::Confirm(PluginConfirm {
                kind: PluginConfirmKind::RevokeMcp {
                    plugin_id: plugin.plugin_id.clone(),
                    server_name,
                },
                pick: PluginPick::default(),
            }));
            return PluginAction::None;
        }
        if let Some(err) = plugin.mcp_servers.iter().find_map(|s| s.error.as_deref()) {
            self.notice = Some(sanitize_control_text(err));
            return PluginAction::None;
        }
        if !plugin.mcp_servers.is_empty() || !plugin.mcp_server_names.is_empty() {
            self.notice = Some(format!(
                "MCP launch settings unavailable for {}; press r to refresh.",
                sanitize_control_text(&plugin.plugin_id)
            ));
            return PluginAction::None;
        }
        self.notice = Some(format!(
            "{} bundles no MCP servers.",
            sanitize_control_text(&plugin.plugin_id)
        ));
        PluginAction::None
    }

    pub fn push_input_char(&mut self, ch: char) {
        if let Some(PluginFlow::Input(input)) = &mut self.flow {
            input.push_char(ch);
        }
    }

    pub fn handle_paste(&mut self, text: &str) {
        if let Some(PluginFlow::Input(input)) = &mut self.flow {
            input.push_str(text);
        }
    }

    pub fn backspace_input(&mut self) {
        if let Some(PluginFlow::Input(input)) = &mut self.flow {
            input.backspace();
        }
    }

    pub fn submit_input(&mut self, state: &UiState) -> PluginAction {
        let Some(PluginFlow::Input(input)) = &self.flow else {
            return PluginAction::None;
        };
        let Some(command) = input.into_command() else {
            self.notice = Some("Enter a value first.".into());
            return PluginAction::None;
        };
        if !self.ready_for_change(state) {
            return PluginAction::None;
        }
        self.flow = None;
        self.notice = None;
        PluginAction::Dispatch(UiAction::Plugin(command))
    }

    pub fn step_choice(&mut self, forward: bool) -> bool {
        let Some(PluginFlow::Confirm(confirm)) = &mut self.flow else {
            return false;
        };
        let count = confirm.kind.choices().len();
        confirm.pick.step(forward, count);
        true
    }

    pub fn choose_selected(&mut self, state: &UiState) -> PluginAction {
        let Some(PluginFlow::Confirm(confirm)) = &self.flow else {
            return PluginAction::None;
        };
        let Some(choice) = confirm.pick.chosen_selected() else {
            return PluginAction::None;
        };
        self.apply_confirm_choice(choice, state)
    }

    pub fn choose_index(&mut self, index: usize, state: &UiState) -> PluginAction {
        let Some(PluginFlow::Confirm(confirm)) = &self.flow else {
            return PluginAction::None;
        };
        let count = confirm.kind.choices().len();
        let Some(choice) = confirm.pick.chosen_index(index, count) else {
            return PluginAction::None;
        };
        self.apply_confirm_choice(choice, state)
    }

    fn apply_confirm_choice(&mut self, choice: usize, state: &UiState) -> PluginAction {
        let Some(PluginFlow::Confirm(confirm)) = self.flow.clone() else {
            return PluginAction::None;
        };
        let action = match confirm.kind {
            PluginConfirmKind::Uninstall { plugin_id } => match choice {
                0 => Some(PluginCommand::Uninstall {
                    spec: plugin_id,
                    purge_data: false,
                }),
                1 => Some(PluginCommand::Uninstall {
                    spec: plugin_id,
                    purge_data: true,
                }),
                _ => None,
            },
            PluginConfirmKind::RemoveMarketplace {
                name,
                installed_count,
            } => match choice {
                0 => Some(PluginCommand::MarketplaceRemove {
                    name,
                    force: installed_count > 0,
                }),
                _ => None,
            },
            PluginConfirmKind::RevokeMcp {
                plugin_id,
                server_name,
            } => match choice {
                0 => Some(PluginCommand::McpRevoke {
                    spec: plugin_id,
                    server_name,
                }),
                _ => None,
            },
            PluginConfirmKind::SelectMcp { plugin_id, servers } => servers
                .into_iter()
                .take(8)
                .nth(choice)
                .map(|(server_name, approved)| {
                    if approved {
                        PluginCommand::McpRevoke {
                            spec: plugin_id,
                            server_name,
                        }
                    } else {
                        PluginCommand::McpApprove {
                            spec: plugin_id,
                            server_name: Some(server_name),
                        }
                    }
                }),
        };
        let Some(command) = action else {
            self.flow = None;
            self.notice = None;
            return PluginAction::None;
        };
        if !self.ready_for_change(state) {
            return PluginAction::None;
        }
        self.flow = None;
        self.notice = None;
        PluginAction::Dispatch(UiAction::Plugin(command))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reducer::{ActiveCommand, ActiveCommandType};
    use std::sync::Arc;
    use wisp_protocol::events::{
        MarketplacePluginEntry, MarketplaceSourceKind, McpServerLaunch, PluginMcpServerSummary,
    };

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
                        description: "Available plugin".into(),
                        version: Some("0.2.0".into()),
                    },
                ],
                updated_at: "2026-12-01T00:00:00Z".into(),
                diagnostics: vec![],
            }],
            plugins: vec![InstalledPluginSummary {
                plugin_id: "demo@market".into(),
                name: "demo".into(),
                marketplace: "market".into(),
                version: Some("1.0.0".into()),
                description: "Installed\x1b[31m plugin\u{202e}".into(),
                enabled: true,
                commit_sha: "0123456789abcdef".into(),
                skill_names: vec!["demo:review".into()],
                command_names: vec!["demo:lint".into()],
                mcp_server_names: vec!["srv-a".into(), "srv-b".into()],
                mcp_servers: vec![
                    PluginMcpServerSummary {
                        name: "srv-a".into(),
                        approved: false,
                        launch: Some(McpServerLaunch {
                            command: Some("npx".into()),
                            args: vec!["-y".into(), "demo-a".into()],
                            ..Default::default()
                        }),
                        error: None,
                    },
                    PluginMcpServerSummary {
                        name: "srv-b".into(),
                        approved: true,
                        launch: Some(McpServerLaunch {
                            url: Some("https://mcp.example/sse".into()),
                            ..Default::default()
                        }),
                        error: None,
                    },
                ],
                unsupported_hooks: vec!["hooks/hooks.json".into()],
                unsupported_agents: vec![],
                unsupported_lsp: vec![],
                diagnostics: vec![],
            }],
        }));
        state
    }

    #[test]
    fn tabs_and_paint_guards_protect_destructive_actions() {
        let state = sample_state();
        let mut manager = PluginManager::default();
        assert_eq!(manager.tab(), PluginTab::Installed);

        // Before paint, actions are ignored.
        assert!(matches!(manager.toggle_enabled(&state), PluginAction::None));
        manager.begin_remove(&state);
        assert!(!manager.is_flow_active());

        // Paint selected item -> toggle and confirm open cleanly, confirm still needs its own paint.
        manager.mark_browse_rendered(manager.selected_key(&state));
        assert!(matches!(
            manager.toggle_enabled(&state),
            PluginAction::Dispatch(UiAction::Plugin(PluginCommand::SetEnabled {
                ref spec,
                enabled: false,
            })) if spec == "demo@market"
        ));
        manager.begin_remove(&state);
        assert!(manager.is_awaiting_choice());
        assert!(matches!(
            manager.choose_index(1, &state),
            PluginAction::None
        ));

        manager.mark_confirm_painted(true);
        assert!(matches!(
            manager.choose_index(1, &state),
            PluginAction::Dispatch(UiAction::Plugin(PluginCommand::Uninstall {
                ref spec,
                purge_data: true,
            })) if spec == "demo@market"
        ));
        assert!(!manager.is_flow_active());
    }

    #[test]
    fn discover_and_marketplace_flows_dispatch_expected_commands() {
        let state = sample_state();
        let mut manager = PluginManager::default();

        manager.set_tab(PluginTab::Discover);
        let entries = discover_entries(snapshot_of(&state).unwrap());
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].plugin_id, "demo@market");
        assert!(entries[0].installed);
        assert_eq!(entries[1].plugin_id, "extra@market");
        assert!(!entries[1].installed);

        // Selecting already-installed entry sets a notice instead of dispatching.
        manager.mark_browse_rendered(manager.selected_key(&state));
        assert!(matches!(manager.begin_install(&state), PluginAction::None));
        assert!(manager.notice().unwrap().contains("already installed"));

        // Moving to available entry and painting installs it.
        assert!(manager.move_selection(true, &state));
        assert!(matches!(manager.begin_install(&state), PluginAction::None));
        manager.mark_browse_rendered(manager.selected_key(&state));
        assert!(matches!(
            manager.begin_install(&state),
            PluginAction::Dispatch(UiAction::Plugin(PluginCommand::Install { ref spec }))
                if spec == "extra@market"
        ));

        // Marketplace tab remove prompts with force=true when plugins are installed from it.
        manager.set_tab(PluginTab::Marketplaces);
        manager.mark_browse_rendered(manager.selected_key(&state));
        manager.begin_remove(&state);
        manager.mark_confirm_painted(true);
        assert!(matches!(
            manager.choose_index(0, &state),
            PluginAction::Dispatch(UiAction::Plugin(PluginCommand::MarketplaceRemove {
                ref name,
                force: true,
            })) if name == "market"
        ));
    }

    #[test]
    fn mcp_management_add_marketplace_and_busy_guard() {
        let mut state = sample_state();
        let mut manager = PluginManager::default();
        manager.mark_browse_rendered(manager.selected_key(&state));

        // Multi-server MCP opens SelectMcp allowing approving `srv-a` OR revoking `srv-b`.
        assert!(matches!(manager.manage_mcp(&state), PluginAction::None));
        assert!(manager.is_awaiting_choice());
        manager.mark_confirm_painted(true);
        assert!(matches!(
            manager.choose_index(1, &state),
            PluginAction::Dispatch(UiAction::Plugin(PluginCommand::McpRevoke {
                ref spec,
                ref server_name,
            })) if spec == "demo@market" && server_name == "srv-b"
        ));

        // 1-server unapproved triggers McpApprove directly; 1-server approved opens RevokeMcp confirm.
        let mut single_unapproved = state.clone();
        let mut single_snap = (**single_unapproved.plugins.snapshot.as_ref().unwrap()).clone();
        single_snap.plugins[0].mcp_servers.truncate(1);
        single_unapproved.plugins.snapshot = Some(Arc::new(single_snap));
        assert!(matches!(
            manager.manage_mcp(&single_unapproved),
            PluginAction::Dispatch(UiAction::Plugin(PluginCommand::McpApprove {
                ref spec,
                server_name: Some(ref srv),
            })) if spec == "demo@market" && srv == "srv-a"
        ));

        let mut single_approved = single_unapproved.clone();
        let mut approved_snap = (**single_approved.plugins.snapshot.as_ref().unwrap()).clone();
        approved_snap.plugins[0].mcp_servers[0].approved = true;
        single_approved.plugins.snapshot = Some(Arc::new(approved_snap));
        assert!(matches!(
            manager.manage_mcp(&single_approved),
            PluginAction::None
        ));
        assert!(manager.is_awaiting_choice());
        manager.mark_confirm_painted(true);
        assert!(matches!(
            manager.choose_index(0, &single_approved),
            PluginAction::Dispatch(UiAction::Plugin(PluginCommand::McpRevoke {
                ref spec,
                ref server_name,
            })) if spec == "demo@market" && server_name == "srv-a"
        ));

        // Missing launch settings report unavailability instead of claiming "bundles no MCP servers".
        let mut missing_launch = single_unapproved.clone();
        let mut missing_snap = (**missing_launch.plugins.snapshot.as_ref().unwrap()).clone();
        missing_snap.plugins[0].mcp_servers[0].launch = None;
        missing_launch.plugins.snapshot = Some(Arc::new(missing_snap));
        assert!(matches!(
            manager.manage_mcp(&missing_launch),
            PluginAction::None
        ));
        assert!(
            manager
                .notice()
                .unwrap()
                .contains("launch settings unavailable")
        );

        // `update_selected(true, ...)` obeys paint guard, and Discover ignores update_selected silently.
        let mut update_mgr = PluginManager::default();
        assert!(matches!(
            update_mgr.update_selected(true, &state),
            PluginAction::None
        ));
        update_mgr.mark_browse_rendered(update_mgr.selected_key(&state));
        assert!(matches!(
            update_mgr.update_selected(true, &state),
            PluginAction::Dispatch(UiAction::Plugin(PluginCommand::Update { spec: None }))
        ));

        // Add marketplace input strips control characters on paste and dispatches.
        manager.begin_add_marketplace(&state);
        manager.handle_paste("owner/\x1brepo\n");
        assert!(matches!(
            manager.submit_input(&state),
            PluginAction::Dispatch(UiAction::Plugin(PluginCommand::MarketplaceAdd {
                ref source,
                name: None,
                git_ref: None,
            })) if source == "owner/repo"
        ));

        // Busy guard refuses mutations with explanatory notice, except Discover ignores u/U silently.
        state.current_command = Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        });
        assert!(matches!(manager.toggle_enabled(&state), PluginAction::None));
        assert!(manager.notice().unwrap().contains("Wait for the current"));
        let mut discover_busy = PluginManager::default();
        discover_busy.set_tab(PluginTab::Discover);
        assert!(matches!(
            discover_busy.update_selected(false, &state),
            PluginAction::None
        ));
        assert!(discover_busy.notice().is_none());

        // Sanitization removes ANSI/bidi sequences and does not prepend `/` to command file paths.
        let mut path_snap = (**sample_state().plugins.snapshot.as_ref().unwrap()).clone();
        path_snap.plugins[0].command_names = vec!["commands/audit.md".into()];
        let detail = installed_detail(&path_snap.plugins[0]).join("\n");
        assert!(!detail.contains('\x1b'));
        assert!(!detail.contains('\u{202e}'));
        assert!(detail.contains("Commands (1): commands/audit.md"));
        assert!(!detail.contains("/commands/audit.md"));
    }

    #[test]
    fn force_remove_marketplace_confirmation_states_retained_plugins() {
        let state = sample_state();
        let mut manager = PluginManager::default();
        manager.set_tab(PluginTab::Marketplaces);
        manager.mark_browse_rendered(manager.selected_key(&state));
        manager.begin_remove(&state);

        let Some(PluginFlow::Confirm(confirm)) = manager.flow() else {
            panic!("confirm flow active");
        };
        let choices = confirm.kind.choices();
        assert_eq!(
            choices[0],
            "Force remove marketplace (keep installed plugins)"
        );
        assert!(!choices[0].contains("uninstall"));

        let details = confirm.kind.details().join("\n");
        assert!(details.contains("1 installed plugin will remain installed."));
        assert!(details.contains("Uninstall them separately"));

        manager.mark_confirm_painted(true);
        assert!(matches!(
            manager.choose_index(0, &state),
            PluginAction::Dispatch(UiAction::Plugin(PluginCommand::MarketplaceRemove {
                ref name,
                force: true,
            })) if name == "market"
        ));
    }
}
