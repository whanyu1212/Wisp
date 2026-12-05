//! Nonblocking plugin marketplace and installation management for the RPC reducer.

use super::*;
use crate::commands::PluginCommand;
use crate::text_sanitize::sanitize_control_text;
use std::sync::Arc;
use wisp_protocol::events::{
    InstalledPluginSummary, McpServerLaunch, PluginMarketplaceSummary, PluginsSnapshot,
};

pub type PluginsReport = Result<Arc<PluginsSnapshot>, String>;

#[derive(Clone, Debug, PartialEq)]
struct PendingPluginOp {
    id: String,
    command_type: &'static str,
    action: PluginCommand,
    report: Option<PluginsReport>,
    mutation: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct PassivePluginRefresh {
    id: String,
    report: Option<PluginsReport>,
    superseded: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PluginState {
    pub snapshot: Option<Arc<PluginsSnapshot>>,
    pub error: Option<String>,
    pending: Option<PendingPluginOp>,
    passive_refresh: Option<PassivePluginRefresh>,
}

impl PluginState {
    pub fn pending(&self) -> bool {
        self.pending.is_some()
    }

    pub fn mutating(&self) -> bool {
        self.pending.as_ref().is_some_and(|op| op.mutation)
    }

    pub(super) fn close(&mut self) {
        self.passive_refresh = None;
        if self.pending.take().is_some() {
            self.error = Some("Connection closed before plugin operation finished.".into());
        }
    }
}

pub(super) fn load_passive(
    state: &mut UiState,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ProtocolDecodeError> {
    if state.plugins.pending() || state.plugins.passive_refresh.is_some() || state.exit_requested {
        return Ok(Vec::new());
    }
    let id = ids.next_id(CommandKind::GetPlugins);
    let command = WispTypedClientRpcCommands::get_plugins(&id)?;
    state.plugins.passive_refresh = Some(PassivePluginRefresh {
        id,
        report: None,
        superseded: false,
    });
    Ok(vec![
        UiEffect::SendCommand(command),
        UiEffect::RequestRender,
    ])
}

pub(super) fn start(
    state: &mut UiState,
    action: PluginCommand,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ProtocolDecodeError> {
    if state.exit_requested {
        return Ok(Vec::new());
    }
    if state.plugins.pending() {
        return Ok(vec![
            UiEffect::Notice("Wait for the current plugin operation to finish.".into()),
            UiEffect::RequestRender,
        ]);
    }
    if let PluginCommand::McpRevoke { spec, server_name } = action {
        return set_mcp_approved(state, spec, server_name, false, None, ids);
    }
    let mutation = !matches!(
        action,
        PluginCommand::Open | PluginCommand::List { .. } | PluginCommand::MarketplaceList
    );
    if mutation && (!state.can_select_model() || super::session_sync_pending(state)) {
        return Ok(vec![
            UiEffect::Notice("Wait for the current operation before managing plugins.".into()),
            UiEffect::RequestRender,
        ]);
    }

    let invalid_arg = || {
        Ok(vec![
            UiEffect::Notice(
                "Invalid /plugin argument: value is empty or exceeds the maximum length.".into(),
            ),
            UiEffect::RequestRender,
        ])
    };
    let (id, command_type, command, progress_notice) = match &action {
        PluginCommand::Open
        | PluginCommand::List { .. }
        | PluginCommand::MarketplaceList
        | PluginCommand::McpApprove { .. } => {
            let id = ids.next_id(CommandKind::GetPlugins);
            let cmd = WispTypedClientRpcCommands::get_plugins(&id)?;
            (id, "get_plugins", cmd, None)
        }
        PluginCommand::McpRevoke { .. } => unreachable!("handled above"),
        PluginCommand::MarketplaceAdd {
            source,
            name,
            git_ref,
        } => {
            let id = ids.next_id(CommandKind::AddPluginMarketplace);
            let Ok(cmd) = WispTypedClientRpcCommands::add_plugin_marketplace(
                &id,
                source,
                name.as_deref(),
                git_ref.as_deref(),
            ) else {
                return invalid_arg();
            };
            (
                id,
                "add_plugin_marketplace",
                cmd,
                Some("Adding plugin marketplace…"),
            )
        }
        PluginCommand::MarketplaceRemove { name, force } => {
            let id = ids.next_id(CommandKind::RemovePluginMarketplace);
            let Ok(cmd) = WispTypedClientRpcCommands::remove_plugin_marketplace(&id, name, *force)
            else {
                return invalid_arg();
            };
            (
                id,
                "remove_plugin_marketplace",
                cmd,
                Some("Removing plugin marketplace…"),
            )
        }
        PluginCommand::MarketplaceUpdate { name } => {
            let id = ids.next_id(CommandKind::UpdatePluginMarketplace);
            let Ok(cmd) =
                WispTypedClientRpcCommands::update_plugin_marketplace(&id, name.as_deref())
            else {
                return invalid_arg();
            };
            (
                id,
                "update_plugin_marketplace",
                cmd,
                Some("Updating plugin marketplace…"),
            )
        }
        PluginCommand::Install { spec } => {
            let id = ids.next_id(CommandKind::InstallPlugin);
            let Ok(cmd) = WispTypedClientRpcCommands::install_plugin(&id, spec) else {
                return invalid_arg();
            };
            (id, "install_plugin", cmd, Some("Installing plugin…"))
        }
        PluginCommand::Uninstall { spec, purge_data } => {
            let id = ids.next_id(CommandKind::UninstallPlugin);
            let Ok(cmd) = WispTypedClientRpcCommands::uninstall_plugin(&id, spec, *purge_data)
            else {
                return invalid_arg();
            };
            (id, "uninstall_plugin", cmd, Some("Uninstalling plugin…"))
        }
        PluginCommand::SetEnabled { spec, enabled } => {
            let id = ids.next_id(CommandKind::SetPluginEnabled);
            let Ok(cmd) = WispTypedClientRpcCommands::set_plugin_enabled(&id, spec, *enabled)
            else {
                return invalid_arg();
            };
            let label = if *enabled {
                "Enabling plugin…"
            } else {
                "Disabling plugin…"
            };
            (id, "set_plugin_enabled", cmd, Some(label))
        }
        PluginCommand::Update { spec } => {
            let id = ids.next_id(CommandKind::UpdatePlugin);
            let Ok(cmd) = WispTypedClientRpcCommands::update_plugin(&id, spec.as_deref()) else {
                return invalid_arg();
            };
            (id, "update_plugin", cmd, Some("Updating plugin…"))
        }
    };

    state.plugins.error = None;
    if let Some(refresh) = &mut state.plugins.passive_refresh {
        refresh.superseded = true;
    }
    state.plugins.pending = Some(PendingPluginOp {
        id,
        command_type,
        action,
        report: None,
        mutation,
    });
    let mut effects = vec![UiEffect::SendCommand(command)];
    if let Some(notice) = progress_notice {
        effects.push(UiEffect::Notice(notice.into()));
    }
    effects.push(UiEffect::RequestRender);
    Ok(effects)
}

pub(super) fn set_mcp_approved(
    state: &mut UiState,
    spec: String,
    server_name: String,
    approved: bool,
    expected: Option<McpServerLaunch>,
    ids: &mut impl CommandIdSource,
) -> Result<Vec<UiEffect>, ProtocolDecodeError> {
    if state.exit_requested {
        return Ok(Vec::new());
    }
    if state.plugins.pending() {
        return Ok(vec![
            UiEffect::Notice("Wait for the current plugin operation to finish.".into()),
            UiEffect::RequestRender,
        ]);
    }
    if !state.can_select_model() || super::session_sync_pending(state) {
        return Ok(vec![
            UiEffect::Notice("Wait for the current operation before managing plugins.".into()),
            UiEffect::RequestRender,
        ]);
    }
    let id = ids.next_id(CommandKind::SetPluginMcpServerApproved);
    let Ok(command) = WispTypedClientRpcCommands::set_plugin_mcp_server_approved(
        &id,
        &spec,
        &server_name,
        approved,
        expected.as_ref(),
    ) else {
        return Ok(vec![
            UiEffect::Notice(
                "Invalid /plugin mcp request: value is empty, exceeds the maximum length, or lacks confirmation."
                    .into(),
            ),
            UiEffect::RequestRender,
        ]);
    };
    let action = if approved {
        PluginCommand::McpApprove {
            spec,
            server_name: Some(server_name),
        }
    } else {
        PluginCommand::McpRevoke { spec, server_name }
    };
    let notice = if approved {
        "Approving plugin MCP server…"
    } else {
        "Revoking plugin MCP approval…"
    };
    state.plugins.error = None;
    if let Some(refresh) = &mut state.plugins.passive_refresh {
        refresh.superseded = true;
    }
    state.plugins.pending = Some(PendingPluginOp {
        id,
        command_type: "set_plugin_mcp_server_approved",
        action,
        report: None,
        mutation: true,
    });
    Ok(vec![
        UiEffect::SendCommand(command),
        UiEffect::Notice(notice.into()),
        UiEffect::RequestRender,
    ])
}

pub(super) fn observe(
    state: &mut UiState,
    event: &BackendEvent,
) -> Result<Option<Vec<UiEffect>>, ProtocolDecodeError> {
    match event {
        BackendEvent::PluginsReported {
            command_id,
            snapshot,
        } => {
            if let Some(pending) = &mut state.plugins.pending
                && pending.id == *command_id
            {
                pending.report = Some(if pending.report.is_some() {
                    Err("Plugin command returned duplicate reports.".into())
                } else {
                    snapshot.clone()
                });
                return Ok(Some(Vec::new()));
            }
            if let Some(refresh) = &mut state.plugins.passive_refresh
                && refresh.id == *command_id
            {
                if !refresh.superseded {
                    refresh.report = Some(if refresh.report.is_some() {
                        Err("Plugin command returned duplicate reports.".into())
                    } else {
                        snapshot.clone()
                    });
                }
                return Ok(Some(Vec::new()));
            }
            Ok(None)
        }
        BackendEvent::CommandFinished {
            command_id,
            command_type,
            ok,
            error,
        } if state
            .plugins
            .pending
            .as_ref()
            .is_some_and(|op| op.id == *command_id && op.command_type == command_type) =>
        {
            let pending = state.plugins.pending.take().expect("matched plugin op");
            if !*ok {
                let mut effects = Vec::new();
                if let Some(Ok(snapshot)) = pending.report {
                    state.plugins.snapshot = Some(snapshot);
                    effects.push(UiEffect::PluginsSnapshotChanged);
                }
                let message = bounded_session_text(
                    error.as_deref().unwrap_or("Plugin operation failed."),
                    SESSION_NOTICE_MAX_BYTES,
                );
                state.plugins.error = Some(message.clone());
                effects.push(UiEffect::Notice(message));
                effects.push(UiEffect::RequestRender);
                return Ok(Some(effects));
            }
            let report = pending
                .report
                .unwrap_or_else(|| Err("Plugin command returned no report.".into()));
            match report {
                Ok(snapshot) => {
                    state.plugins.snapshot = Some(Arc::clone(&snapshot));
                    state.plugins.error = None;
                    if pending.command_type == "get_plugins" {
                        if matches!(pending.action, PluginCommand::Open) {
                            return Ok(Some(vec![
                                UiEffect::PluginsSnapshotChanged,
                                UiEffect::RequestRender,
                            ]));
                        }
                        if let PluginCommand::McpApprove { spec, server_name } = &pending.action {
                            let mut effects = vec![UiEffect::PluginsSnapshotChanged];
                            effects.extend(plugin_mcp_approve_effects(
                                &snapshot,
                                spec,
                                server_name.as_deref(),
                            ));
                            return Ok(Some(effects));
                        }
                    }
                    let notice = bounded_session_text(
                        &format_plugin_notice(&pending.action, &snapshot),
                        SESSION_NOTICE_MAX_BYTES,
                    );
                    let mut effects =
                        vec![UiEffect::PluginsSnapshotChanged, UiEffect::Notice(notice)];
                    if let PluginCommand::Install { spec }
                    | PluginCommand::Update { spec: Some(spec) } = &pending.action
                    {
                        if let Some((plugin_id, server_name, launch)) =
                            first_unapproved_plugin_mcp(&snapshot, spec)
                        {
                            effects.push(UiEffect::ConfirmPluginMcp {
                                plugin_id,
                                server_name,
                                launch,
                            });
                        }
                    }
                    effects.push(UiEffect::RequestRender);
                    Ok(Some(effects))
                }
                Err(message) => {
                    let message = bounded_session_text(&message, SESSION_NOTICE_MAX_BYTES);
                    state.plugins.error = Some(message.clone());
                    Ok(Some(vec![
                        UiEffect::Notice(message),
                        UiEffect::RequestRender,
                    ]))
                }
            }
        }
        BackendEvent::CommandFinished {
            command_id,
            command_type,
            ok,
            error,
        } if command_type == "get_plugins"
            && state
                .plugins
                .passive_refresh
                .as_ref()
                .is_some_and(|refresh| refresh.id == *command_id) =>
        {
            let refresh = state
                .plugins
                .passive_refresh
                .take()
                .expect("matched passive plugin refresh");
            if refresh.superseded {
                return Ok(Some(Vec::new()));
            }
            let mut effects = Vec::new();
            match (*ok, refresh.report) {
                (true, Some(Ok(snapshot))) => {
                    state.plugins.snapshot = Some(snapshot);
                    state.plugins.error = None;
                    effects.push(UiEffect::PluginsSnapshotChanged);
                }
                (false, Some(Ok(snapshot))) => {
                    state.plugins.snapshot = Some(snapshot);
                    effects.push(UiEffect::PluginsSnapshotChanged);
                }
                (_, Some(Err(msg))) => {
                    if state.plugins.snapshot.is_none() {
                        state.plugins.error =
                            Some(bounded_session_text(&msg, SESSION_NOTICE_MAX_BYTES));
                    }
                }
                (_, None) => {
                    if state.plugins.snapshot.is_none() {
                        let raw_message = if !*ok {
                            error.as_deref().unwrap_or("Plugin operation failed.")
                        } else {
                            "Plugin command returned no report."
                        };
                        state.plugins.error =
                            Some(bounded_session_text(raw_message, SESSION_NOTICE_MAX_BYTES));
                    }
                }
            }
            effects.push(UiEffect::RequestRender);
            Ok(Some(effects))
        }
        BackendEvent::PluginsCatalogUpdated(snapshot) => {
            if let Some(refresh) = &mut state.plugins.passive_refresh {
                refresh.superseded = true;
            }
            match snapshot {
                Ok(snapshot) => {
                    state.plugins.snapshot = Some(Arc::clone(snapshot));
                    state.plugins.error = None;
                    Ok(Some(vec![
                        UiEffect::PluginsSnapshotChanged,
                        UiEffect::RequestRender,
                    ]))
                }
                Err(message) => {
                    let message = bounded_session_text(message, SESSION_NOTICE_MAX_BYTES);
                    state.plugins.error = Some(message.clone());
                    Ok(Some(vec![
                        UiEffect::Notice(message),
                        UiEffect::RequestRender,
                    ]))
                }
            }
        }
        _ => Ok(None),
    }
}

fn short_rev(commit_sha: Option<&str>) -> String {
    match commit_sha {
        Some(sha) => {
            let clean = sanitize_control_text(sha);
            clean.chars().take(12).collect()
        }
        None => "local".into(),
    }
}

enum PluginLookup<'a> {
    Found(&'a InstalledPluginSummary),
    Ambiguous(Vec<&'a str>),
    NotFound,
}

fn lookup_plugin<'a>(snapshot: &'a PluginsSnapshot, spec: &str) -> PluginLookup<'a> {
    let clean = spec.trim();
    if let Some(exact) = snapshot
        .plugins
        .iter()
        .find(|p| p.plugin_id.eq_ignore_ascii_case(clean))
    {
        return PluginLookup::Found(exact);
    }
    let matches: Vec<&InstalledPluginSummary> = snapshot
        .plugins
        .iter()
        .filter(|p| p.name.eq_ignore_ascii_case(clean))
        .collect();
    match matches.as_slice() {
        [] => PluginLookup::NotFound,
        [only] => PluginLookup::Found(only),
        many => PluginLookup::Ambiguous(many.iter().map(|p| p.plugin_id.as_str()).collect()),
    }
}

fn find_plugin<'a>(
    snapshot: &'a PluginsSnapshot,
    spec: &str,
) -> Option<&'a InstalledPluginSummary> {
    match lookup_plugin(snapshot, spec) {
        PluginLookup::Found(plugin) => Some(plugin),
        PluginLookup::Ambiguous(_) | PluginLookup::NotFound => None,
    }
}

fn pending_valid_mcp_names(plugin: &InstalledPluginSummary) -> Vec<String> {
    plugin
        .mcp_servers
        .iter()
        .filter(|s| !s.approved && s.error.is_none() && s.launch.is_some())
        .map(|s| sanitize_control_text(&s.name))
        .collect()
}

fn find_marketplace<'a>(
    snapshot: &'a PluginsSnapshot,
    name: Option<&str>,
    source: Option<&str>,
) -> Option<&'a PluginMarketplaceSummary> {
    if let Some(name) = name {
        if let Some(found) = snapshot
            .marketplaces
            .iter()
            .find(|m| m.name.eq_ignore_ascii_case(name))
        {
            return Some(found);
        }
    }
    if let Some(source) = source {
        return snapshot.marketplaces.iter().find(|m| m.source == source);
    }
    None
}

fn format_plugin_brief(plugin: &InstalledPluginSummary) -> String {
    let status = if plugin.enabled {
        "enabled"
    } else {
        "disabled"
    };
    let mut parts = vec![format!(
        "{} ({}, {} skill{}, {} command{})",
        sanitize_control_text(&plugin.plugin_id),
        status,
        plugin.skill_names.len(),
        if plugin.skill_names.len() == 1 {
            ""
        } else {
            "s"
        },
        plugin.command_names.len(),
        if plugin.command_names.len() == 1 {
            ""
        } else {
            "s"
        },
    )];
    if !plugin.mcp_servers.is_empty() {
        let approved: Vec<String> = plugin
            .mcp_servers
            .iter()
            .filter(|s| s.approved)
            .map(|s| sanitize_control_text(&s.name))
            .collect();
        let pending: Vec<String> = plugin
            .mcp_servers
            .iter()
            .filter(|s| !s.approved)
            .map(|s| sanitize_control_text(&s.name))
            .collect();
        if !approved.is_empty() {
            parts.push(format!("MCP approved: {}", approved.join(", ")));
        }
        if !pending.is_empty() {
            parts.push(format!("MCP pending confirmation: {}", pending.join(", ")));
        }
    } else if !plugin.mcp_server_names.is_empty() {
        let names = plugin
            .mcp_server_names
            .iter()
            .map(|n| sanitize_control_text(n))
            .collect::<Vec<_>>()
            .join(", ");
        parts.push(format!("MCP pending confirmation: {names}"));
    }
    let mut skipped = Vec::new();
    if !plugin.unsupported_hooks.is_empty() {
        skipped.push(format!("hooks ({})", plugin.unsupported_hooks.len()));
    }
    if !plugin.unsupported_agents.is_empty() {
        skipped.push(format!("agents ({})", plugin.unsupported_agents.len()));
    }
    if !plugin.unsupported_lsp.is_empty() {
        skipped.push(format!("lsp ({})", plugin.unsupported_lsp.len()));
    }
    if !skipped.is_empty() {
        parts.push(format!("unsupported skipped: {}", skipped.join(", ")));
    }
    parts.join("; ")
}

fn first_unapproved_plugin_mcp(
    snapshot: &PluginsSnapshot,
    spec: &str,
) -> Option<(String, String, McpServerLaunch)> {
    let plugin = find_plugin(snapshot, spec)?;
    let server = plugin
        .mcp_servers
        .iter()
        .find(|s| !s.approved && s.error.is_none() && s.launch.is_some())?;
    Some((
        plugin.plugin_id.clone(),
        server.name.clone(),
        server.launch.clone()?,
    ))
}

fn plugin_mcp_approve_effects(
    snapshot: &PluginsSnapshot,
    spec: &str,
    target_server: Option<&str>,
) -> Vec<UiEffect> {
    let notice = |msg: String| {
        vec![
            UiEffect::Notice(bounded_session_text(&msg, SESSION_NOTICE_MAX_BYTES)),
            UiEffect::RequestRender,
        ]
    };
    let plugin = match lookup_plugin(snapshot, spec) {
        PluginLookup::Found(plugin) => plugin,
        PluginLookup::Ambiguous(matches) => {
            let candidates = matches
                .into_iter()
                .map(sanitize_control_text)
                .collect::<Vec<_>>()
                .join(", ");
            return notice(format!(
                "Plugin '{}' is ambiguous; specify one of: {candidates}.",
                sanitize_control_text(spec)
            ));
        }
        PluginLookup::NotFound => {
            return notice(format!(
                "Plugin '{}' is not installed.",
                sanitize_control_text(spec)
            ));
        }
    };
    let clean_plugin = sanitize_control_text(&plugin.plugin_id);
    if let Some(target) = target_server {
        let clean_target = sanitize_control_text(target);
        let Some(server) = plugin.mcp_servers.iter().find(|s| s.name == target) else {
            return notice(format!(
                "Plugin {clean_plugin} has no MCP server named {clean_target}."
            ));
        };
        if let Some(error) = &server.error {
            return notice(sanitize_control_text(error));
        }
        if server.approved {
            return notice(format!(
                "MCP server {clean_target} for {clean_plugin} is already approved."
            ));
        }
        let Some(launch) = server.launch.clone() else {
            return notice(format!(
                "MCP server {clean_target} for {clean_plugin} has no launch settings."
            ));
        };
        return vec![
            UiEffect::ConfirmPluginMcp {
                plugin_id: plugin.plugin_id.clone(),
                server_name: server.name.clone(),
                launch,
            },
            UiEffect::RequestRender,
        ];
    }
    if let Some(server) = plugin
        .mcp_servers
        .iter()
        .find(|s| !s.approved && s.error.is_none() && s.launch.is_some())
    {
        return vec![
            UiEffect::ConfirmPluginMcp {
                plugin_id: plugin.plugin_id.clone(),
                server_name: server.name.clone(),
                launch: server.launch.clone().expect("checked above"),
            },
            UiEffect::RequestRender,
        ];
    }
    if let Some(err_server) = plugin.mcp_servers.iter().find(|s| s.error.is_some()) {
        return notice(sanitize_control_text(
            err_server
                .error
                .as_deref()
                .unwrap_or("Invalid plugin MCP configuration."),
        ));
    }
    if plugin.mcp_servers.is_empty() && plugin.mcp_server_names.is_empty() {
        return notice(format!("Plugin {clean_plugin} bundles no MCP servers."));
    }
    notice(format!(
        "All bundled MCP servers for {clean_plugin} are already approved."
    ))
}

fn format_plugin_notice(action: &PluginCommand, snapshot: &PluginsSnapshot) -> String {
    match action {
        PluginCommand::Open => String::new(),
        PluginCommand::List { enabled_only } => {
            let plugins: Vec<_> = snapshot
                .plugins
                .iter()
                .filter(|p| !*enabled_only || p.enabled)
                .collect();
            if plugins.is_empty() {
                if *enabled_only {
                    return "No enabled plugins installed.".into();
                }
                return "No plugins installed.".into();
            }
            let items = plugins
                .iter()
                .map(|p| format_plugin_brief(p))
                .collect::<Vec<_>>()
                .join(" | ");
            format!("Plugins: {items}")
        }
        PluginCommand::MarketplaceList => {
            if snapshot.marketplaces.is_empty() {
                return "No plugin marketplaces registered.".into();
            }
            let items = snapshot
                .marketplaces
                .iter()
                .map(|m| {
                    format!(
                        "{} [{}] ({} plugin{}, rev {}) {}",
                        sanitize_control_text(&m.name),
                        m.source_kind.as_str(),
                        m.plugin_count,
                        if m.plugin_count == 1 { "" } else { "s" },
                        short_rev(m.commit_sha.as_deref()),
                        sanitize_control_text(&m.source),
                    )
                })
                .collect::<Vec<_>>()
                .join(" | ");
            format!("Marketplaces: {items}")
        }
        PluginCommand::MarketplaceAdd { name, source, .. } => {
            if let Some(m) = find_marketplace(snapshot, name.as_deref(), Some(source)) {
                format!(
                    "Added marketplace {} ({} plugin{}, rev {}).",
                    sanitize_control_text(&m.name),
                    m.plugin_count,
                    if m.plugin_count == 1 { "" } else { "s" },
                    short_rev(m.commit_sha.as_deref()),
                )
            } else {
                "Added plugin marketplace.".into()
            }
        }
        PluginCommand::MarketplaceRemove { name, .. } => {
            format!("Removed marketplace {}.", sanitize_control_text(name))
        }
        PluginCommand::MarketplaceUpdate { name } => match name {
            Some(name) => {
                if let Some(m) = find_marketplace(snapshot, Some(name), None) {
                    format!(
                        "Updated marketplace {} (rev {}).",
                        sanitize_control_text(&m.name),
                        short_rev(m.commit_sha.as_deref()),
                    )
                } else {
                    format!("Updated marketplace {}.", sanitize_control_text(name))
                }
            }
            None if snapshot.marketplaces.is_empty() => "No plugin marketplaces registered.".into(),
            None => format!(
                "Updated {} plugin marketplace(s).",
                snapshot.marketplaces.len()
            ),
        },
        PluginCommand::Install { spec } => {
            if let Some(plugin) = find_plugin(snapshot, spec) {
                format!("Installed {}.", format_plugin_brief(plugin))
            } else {
                format!("Installed {}.", sanitize_control_text(spec))
            }
        }
        PluginCommand::Uninstall { spec, purge_data } => {
            let suffix = if *purge_data {
                " and purged persistent data"
            } else {
                ""
            };
            format!("Uninstalled {}{suffix}.", sanitize_control_text(spec))
        }
        PluginCommand::SetEnabled { spec, enabled } => {
            let verb = if *enabled { "Enabled" } else { "Disabled" };
            if let Some(plugin) = find_plugin(snapshot, spec) {
                format!(
                    "{verb} {} (skills & commands updated).",
                    sanitize_control_text(&plugin.plugin_id)
                )
            } else {
                format!("{verb} {}.", sanitize_control_text(spec))
            }
        }
        PluginCommand::Update { spec } => match spec {
            Some(spec) => {
                if let Some(plugin) = find_plugin(snapshot, spec) {
                    format!("Updated {}.", format_plugin_brief(plugin))
                } else {
                    format!("Updated {}.", sanitize_control_text(spec))
                }
            }
            None if snapshot.plugins.is_empty() => "No plugins installed.".into(),
            None => {
                let pending: Vec<String> = snapshot
                    .plugins
                    .iter()
                    .filter_map(|plugin| {
                        let names = pending_valid_mcp_names(plugin);
                        (!names.is_empty()).then(|| {
                            format!(
                                "{} ({})",
                                sanitize_control_text(&plugin.plugin_id),
                                names.join(", ")
                            )
                        })
                    })
                    .collect();
                if pending.is_empty() {
                    format!("Updated {} plugin(s).", snapshot.plugins.len())
                } else {
                    format!(
                        "Updated {} plugin(s). Pending MCP confirmation: {}.",
                        snapshot.plugins.len(),
                        pending.join(", ")
                    )
                }
            }
        },
        PluginCommand::McpApprove { spec, server_name } => {
            let plugin = find_plugin(snapshot, spec);
            let plugin_label = plugin
                .map(|p| sanitize_control_text(&p.plugin_id))
                .unwrap_or_else(|| sanitize_control_text(spec));
            let base = match server_name {
                Some(server) => format!(
                    "Approved MCP server {} for {plugin_label}.",
                    sanitize_control_text(server)
                ),
                None => format!("Approved MCP server for {plugin_label}."),
            };
            let remaining = plugin.map(pending_valid_mcp_names).unwrap_or_default();
            if remaining.is_empty() {
                base
            } else {
                format!("{base} Pending MCP confirmation: {}.", remaining.join(", "))
            }
        }
        PluginCommand::McpRevoke { spec, server_name } => {
            let plugin_label = find_plugin(snapshot, spec)
                .map(|p| sanitize_control_text(&p.plugin_id))
                .unwrap_or_else(|| sanitize_control_text(spec));
            format!(
                "Revoked MCP approval for {} on {plugin_label}.",
                sanitize_control_text(server_name)
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wisp_protocol::events::MarketplaceSourceKind;

    #[derive(Default)]
    struct Ids(usize);
    impl CommandIdSource for Ids {
        fn next_id(&mut self, kind: CommandKind) -> String {
            self.0 += 1;
            format!("{}-{}", kind.prefix(), self.0)
        }
    }

    fn notices(effects: &[UiEffect]) -> Vec<&str> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                UiEffect::Notice(text) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn sample_snapshot() -> PluginsSnapshot {
        PluginsSnapshot {
            marketplaces: vec![PluginMarketplaceSummary {
                name: "market".into(),
                source_kind: MarketplaceSourceKind::Github,
                source: "owner/market".into(),
                git_ref: Some("main".into()),
                commit_sha: Some("0123456789abcdef".into()),
                plugin_count: 1,
                plugins: vec![],
                updated_at: "2026-12-01T00:00:00Z".into(),
                diagnostics: vec![],
                scope: wisp_protocol::events::PluginScope::User,
            }],
            plugins: vec![InstalledPluginSummary {
                plugin_id: "demo@market".into(),
                name: "demo".into(),
                marketplace: "market".into(),
                version: Some("1.0.0".into()),
                description: "Demo".into(),
                enabled: true,
                commit_sha: "0123456789abcdef".into(),
                skill_names: vec!["demo:review".into()],
                command_names: vec!["demo:lint".into()],
                mcp_server_names: vec!["demo-mcp".into()],
                mcp_servers: Vec::new(),
                unsupported_hooks: vec!["hooks/hooks.json".into()],
                unsupported_agents: vec![],
                unsupported_lsp: vec![],
                diagnostics: vec![],
                scope: wisp_protocol::events::PluginScope::User,
            }],
            project_trusted: false,
            pending_marketplaces: Vec::new(),
            pending_plugins: Vec::new(),
            project_diagnostics: Vec::new(),
        }
    }

    #[test]
    fn install_updates_state_marks_configuration_active_and_formats_summary() {
        let mut state = UiState::unconfigured();
        let mut ids = Ids::default();

        let effects = reduce(
            &mut state,
            UiAction::Plugin(PluginCommand::Install {
                spec: "demo@market".into(),
            }),
            &mut ids,
        )
        .unwrap();
        assert!(state.plugins.pending());
        assert!(state.configuration_active());
        assert!(notices(&effects)[0].contains("Installing plugin"));

        let sent = effects
            .iter()
            .find_map(|effect| match effect {
                UiEffect::SendCommand(cmd) => Some(cmd.to_value().unwrap()),
                _ => None,
            })
            .unwrap();
        assert_eq!(sent["type"], "install_plugin");
        assert_eq!(sent["spec"], "demo@market");
        let cmd_id = sent["id"].as_str().unwrap().to_owned();

        // Foreign report is ignored while our command is pending.
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::PluginsReported {
                command_id: "other".into(),
                snapshot: Ok(Arc::new(PluginsSnapshot::default())),
            }),
            &mut ids,
        )
        .unwrap();
        assert!(state.plugins.snapshot.is_none());

        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::PluginsReported {
                command_id: cmd_id.clone(),
                snapshot: Ok(Arc::new(sample_snapshot())),
            }),
            &mut ids,
        )
        .unwrap();
        // Committed only when CommandFinished arrives.
        assert!(state.plugins.snapshot.is_none());

        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::CommandFinished {
                command_id: cmd_id,
                command_type: "install_plugin".into(),
                ok: true,
                error: None,
            }),
            &mut ids,
        )
        .unwrap();
        assert!(!state.plugins.pending());
        assert!(!state.configuration_active());
        assert!(state.plugins.snapshot.is_some());
        let notice = notices(&effects)[0];
        assert!(notice.contains("Installed demo@market"));
        assert!(notice.contains("MCP pending confirmation: demo-mcp"));
        assert!(notice.contains("unsupported skipped: hooks (1)"));
    }

    #[test]
    fn list_and_failed_partial_update_handle_snapshots_cleanly() {
        let mut state = UiState::unconfigured();
        let mut ids = Ids::default();

        // List works even when a prompt run is not started, and leaves configuration_active false.
        reduce(
            &mut state,
            UiAction::Plugin(PluginCommand::MarketplaceList),
            &mut ids,
        )
        .unwrap();
        assert!(state.plugins.pending());
        assert!(!state.plugins.mutating());
        assert!(!state.configuration_active());

        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::PluginsReported {
                command_id: "get_plugins-1".into(),
                snapshot: Ok(Arc::new(sample_snapshot())),
            }),
            &mut ids,
        )
        .unwrap();
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::CommandFinished {
                command_id: "get_plugins-1".into(),
                command_type: "get_plugins".into(),
                ok: true,
                error: None,
            }),
            &mut ids,
        )
        .unwrap();
        assert!(
            notices(&effects)[0].contains(
                "Marketplaces: market [github] (1 plugin, rev 0123456789ab) owner/market"
            )
        );

        // Partial update failure still adopts reported snapshot while surfacing error.
        reduce(
            &mut state,
            UiAction::Plugin(PluginCommand::Update { spec: None }),
            &mut ids,
        )
        .unwrap();
        let mut next = sample_snapshot();
        next.plugins[0].enabled = false;
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::PluginsReported {
                command_id: "update_plugin-2".into(),
                snapshot: Ok(Arc::new(next)),
            }),
            &mut ids,
        )
        .unwrap();
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::CommandFinished {
                command_id: "update_plugin-2".into(),
                command_type: "update_plugin".into(),
                ok: false,
                error: Some("Second plugin failed".into()),
            }),
            &mut ids,
        )
        .unwrap();
        assert!(!state.plugins.snapshot.as_ref().unwrap().plugins[0].enabled);
        assert_eq!(state.plugins.error.as_deref(), Some("Second plugin failed"));
        assert_eq!(notices(&effects), ["Second plugin failed"]);

        // Connection close clears pending op.
        reduce(
            &mut state,
            UiAction::Plugin(PluginCommand::List {
                enabled_only: false,
            }),
            &mut ids,
        )
        .unwrap();
        assert!(state.plugins.pending());
        reduce(
            &mut state,
            UiAction::TransportClosed { error: None },
            &mut ids,
        )
        .unwrap();
        assert!(!state.plugins.pending());
    }

    #[test]
    fn invalid_plugin_arguments_return_notice_without_error() {
        let cases = [
            PluginCommand::MarketplaceAdd {
                source: "x".repeat(2049),
                name: None,
                git_ref: None,
            },
            PluginCommand::MarketplaceAdd {
                source: "owner/repo".into(),
                name: Some("x".repeat(65)),
                git_ref: None,
            },
            PluginCommand::MarketplaceAdd {
                source: "owner/repo".into(),
                name: None,
                git_ref: Some("x".repeat(257)),
            },
            PluginCommand::MarketplaceRemove {
                name: "x".repeat(65),
                force: false,
            },
            PluginCommand::MarketplaceUpdate {
                name: Some("x".repeat(65)),
            },
            PluginCommand::Install {
                spec: "x".repeat(257),
            },
            PluginCommand::Install {
                spec: String::new(),
            },
            PluginCommand::Uninstall {
                spec: String::new(),
                purge_data: false,
            },
            PluginCommand::SetEnabled {
                spec: "x".repeat(257),
                enabled: true,
            },
            PluginCommand::Update {
                spec: Some(String::new()),
            },
            PluginCommand::McpRevoke {
                spec: String::new(),
                server_name: "demo-mcp".into(),
            },
        ];
        for action in cases {
            let mut state = UiState::unconfigured();
            let mut ids = Ids::default();
            let effects = reduce(&mut state, UiAction::Plugin(action), &mut ids).unwrap();
            assert!(!state.plugins.pending());
            assert!(
                effects
                    .iter()
                    .any(|e| matches!(e, UiEffect::Notice(msg) if msg.contains("Invalid /plugin"))),
                "expected invalid argument notice"
            );
            assert!(
                !effects
                    .iter()
                    .any(|e| matches!(e, UiEffect::SendCommand(_)))
            );
        }

        // Direct SetPluginMcpApproved without expected when approved=true also degrades cleanly.
        let mut state = UiState::unconfigured();
        let mut ids = Ids::default();
        let effects = reduce(
            &mut state,
            UiAction::SetPluginMcpApproved {
                spec: "demo@market".into(),
                server_name: "demo-mcp".into(),
                approved: true,
                expected: None,
            },
            &mut ids,
        )
        .unwrap();
        assert!(!state.plugins.pending());
        assert!(effects.iter().any(
            |e| matches!(e, UiEffect::Notice(msg) if msg.contains("Invalid /plugin mcp request"))
        ));
    }

    #[test]
    fn install_and_mcp_approve_emit_confirmation_effect_for_unapproved_server() {
        use wisp_protocol::events::PluginMcpServerSummary;

        let launch = McpServerLaunch {
            command: Some("/cache/bin/server".into()),
            args: vec!["--stdio".into()],
            env_names: vec!["SECRET_ENV".into()],
            ..Default::default()
        };
        let mut snap = sample_snapshot();
        snap.plugins[0].mcp_servers = vec![PluginMcpServerSummary {
            name: "demo-mcp".into(),
            approved: false,
            launch: Some(launch.clone()),
            error: None,
        }];

        let mut state = UiState::unconfigured();
        let mut ids = Ids::default();
        reduce(
            &mut state,
            UiAction::Plugin(PluginCommand::McpApprove {
                spec: "demo@market".into(),
                server_name: None,
            }),
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::PluginsReported {
                command_id: "get_plugins-1".into(),
                snapshot: Ok(Arc::new(snap)),
            }),
            &mut ids,
        )
        .unwrap();
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::CommandFinished {
                command_id: "get_plugins-1".into(),
                command_type: "get_plugins".into(),
                ok: true,
                error: None,
            }),
            &mut ids,
        )
        .unwrap();
        assert!(effects.iter().any(|e| matches!(
            e,
            UiEffect::ConfirmPluginMcp {
                plugin_id,
                server_name,
                launch: emitted_launch,
            } if plugin_id == "demo@market" && server_name == "demo-mcp" && emitted_launch == &launch
        )));
    }

    #[test]
    fn mcp_approve_rejects_ambiguous_bare_name_and_busy_runs() {
        use crate::reducer::{ActiveCommand, ActiveCommandType};
        use wisp_protocol::events::PluginMcpServerSummary;

        // 1. Busy runs reject `/plugin mcp approve` immediately without calling `get_plugins`.
        let mut busy_state = UiState::unconfigured();
        busy_state.current_command = Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        });
        let mut ids = Ids::default();
        let busy_effects = reduce(
            &mut busy_state,
            UiAction::Plugin(PluginCommand::McpApprove {
                spec: "demo@market".into(),
                server_name: None,
            }),
            &mut ids,
        )
        .unwrap();
        assert!(!busy_state.plugins.pending());
        assert!(
            notices(&busy_effects)
                .iter()
                .any(|m| m.contains("Wait for the current operation"))
        );
        assert!(
            !busy_effects
                .iter()
                .any(|e| matches!(e, UiEffect::SendCommand(_)))
        );

        // 2. Ambiguous bare plugin name returns an ambiguity notice rather than picking first match.
        let mut snap = sample_snapshot();
        let mut second = snap.plugins[0].clone();
        second.plugin_id = "demo@other".into();
        second.marketplace = "other".into();
        let launch = McpServerLaunch {
            command: Some("/cache/bin/server".into()),
            ..Default::default()
        };
        snap.plugins[0].mcp_servers = vec![PluginMcpServerSummary {
            name: "s1".into(),
            approved: false,
            launch: Some(launch.clone()),
            error: None,
        }];
        second.mcp_servers = vec![PluginMcpServerSummary {
            name: "s2".into(),
            approved: false,
            launch: Some(launch),
            error: None,
        }];
        snap.plugins.push(second);

        let mut state = UiState::unconfigured();
        let mut ids = Ids::default();
        reduce(
            &mut state,
            UiAction::Plugin(PluginCommand::McpApprove {
                spec: "demo".into(),
                server_name: None,
            }),
            &mut ids,
        )
        .unwrap();
        reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::PluginsReported {
                command_id: "get_plugins-1".into(),
                snapshot: Ok(Arc::new(snap)),
            }),
            &mut ids,
        )
        .unwrap();
        let effects = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::CommandFinished {
                command_id: "get_plugins-1".into(),
                command_type: "get_plugins".into(),
                ok: true,
                error: None,
            }),
            &mut ids,
        )
        .unwrap();
        assert!(notices(&effects).iter().any(|m| {
            m.contains("ambiguous") && m.contains("demo@market") && m.contains("demo@other")
        }));
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, UiEffect::ConfirmPluginMcp { .. }))
        );
    }

    #[test]
    fn mcp_approve_and_bulk_update_notices_report_remaining_pending_servers() {
        use wisp_protocol::events::PluginMcpServerSummary;

        let launch = McpServerLaunch {
            url: Some("https://mcp.example/sse".into()),
            ..Default::default()
        };
        let mut snap = sample_snapshot();
        snap.plugins[0].mcp_servers = vec![
            PluginMcpServerSummary {
                name: "srv-a".into(),
                approved: true,
                launch: Some(launch.clone()),
                error: None,
            },
            PluginMcpServerSummary {
                name: "srv-b".into(),
                approved: false,
                launch: Some(launch),
                error: None,
            },
        ];

        let approve_notice = format_plugin_notice(
            &PluginCommand::McpApprove {
                spec: "demo@market".into(),
                server_name: Some("srv-a".into()),
            },
            &snap,
        );
        assert!(approve_notice.contains("Approved MCP server srv-a for demo@market."));
        assert!(approve_notice.contains("Pending MCP confirmation: srv-b."));

        let bulk_update_notice = format_plugin_notice(&PluginCommand::Update { spec: None }, &snap);
        assert!(bulk_update_notice.contains("Updated 1 plugin(s)."));
        assert!(bulk_update_notice.contains("Pending MCP confirmation: demo@market (srv-b)."));
    }

    #[test]
    fn passive_load_is_nonblocking_silent_and_superseded_by_interactive_commands() {
        let mut state = UiState::unconfigured();
        state.input_ready = true;
        let mut ids = Ids::default();

        // Passive load emits get_plugins without blocking `pending()` or showing notices.
        let effects = load_passive(&mut state, &mut ids).unwrap();
        assert!(notices(&effects).is_empty());
        assert!(!state.plugins.pending());
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, UiEffect::SendCommand(_)))
        );

        // Failure on a passive load records state.plugins.error without a footer notice.
        let failed = reduce(
            &mut state,
            UiAction::BackendEvent(BackendEvent::CommandFinished {
                command_id: "get_plugins-1".into(),
                command_type: "get_plugins".into(),
                ok: false,
                error: Some("backend busy".into()),
            }),
            &mut ids,
        )
        .unwrap();
        assert!(notices(&failed).is_empty());
        assert_eq!(state.plugins.error.as_deref(), Some("backend busy"));

        // While a passive refresh is in flight, opening /plugin, listing, or installing
        // starts immediately without any "Wait..." notice and supersedes the stale passive reply.
        let passive = load_passive(&mut state, &mut ids).unwrap();
        assert!(notices(&passive).is_empty());
        for command in [
            PluginCommand::Open,
            PluginCommand::List {
                enabled_only: false,
            },
            PluginCommand::Install {
                spec: "demo@market".into(),
            },
        ] {
            let mut branch_state = state.clone();
            let mut branch_ids = Ids::default();
            let interactive = reduce(
                &mut branch_state,
                UiAction::Plugin(command),
                &mut branch_ids,
            )
            .unwrap();
            assert!(
                !notices(&interactive)
                    .iter()
                    .any(|n| n.contains("Wait for the current")),
                "{interactive:?}"
            );
            assert!(
                interactive
                    .iter()
                    .any(|e| matches!(e, UiEffect::SendCommand(_)))
            );

            // Stale passive report + finish for get_plugins-2 must not clobber interactive snapshot.
            reduce(
                &mut branch_state,
                UiAction::BackendEvent(BackendEvent::PluginsReported {
                    command_id: "get_plugins-2".into(),
                    snapshot: Ok(Arc::new(PluginsSnapshot::default())),
                }),
                &mut branch_ids,
            )
            .unwrap();
            let stale_finish = reduce(
                &mut branch_state,
                UiAction::BackendEvent(BackendEvent::CommandFinished {
                    command_id: "get_plugins-2".into(),
                    command_type: "get_plugins".into(),
                    ok: true,
                    error: None,
                }),
                &mut branch_ids,
            )
            .unwrap();
            assert!(stale_finish.is_empty());
            assert!(branch_state.plugins.snapshot.is_none());
            assert!(branch_state.plugins.pending());
        }
    }
}
