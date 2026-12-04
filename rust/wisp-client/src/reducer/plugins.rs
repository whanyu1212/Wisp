//! Nonblocking plugin marketplace and installation management for the RPC reducer.

use super::*;
use crate::commands::PluginCommand;
use crate::text_sanitize::sanitize_control_text;
use std::sync::Arc;
use wisp_protocol::events::{InstalledPluginSummary, PluginMarketplaceSummary, PluginsSnapshot};

pub type PluginsReport = Result<Arc<PluginsSnapshot>, String>;

#[derive(Clone, Debug, PartialEq)]
struct PendingPluginOp {
    id: String,
    command_type: &'static str,
    action: PluginCommand,
    report: Option<PluginsReport>,
    mutation: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PluginState {
    pub snapshot: Option<Arc<PluginsSnapshot>>,
    pub error: Option<String>,
    pending: Option<PendingPluginOp>,
}

impl PluginState {
    pub fn pending(&self) -> bool {
        self.pending.is_some()
    }

    pub fn mutating(&self) -> bool {
        self.pending.as_ref().is_some_and(|op| op.mutation)
    }

    pub(super) fn close(&mut self) {
        if self.pending.take().is_some() {
            self.error = Some("Connection closed before plugin operation finished.".into());
        }
    }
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
    let mutation = !matches!(
        action,
        PluginCommand::List { .. } | PluginCommand::MarketplaceList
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
        PluginCommand::List { .. } | PluginCommand::MarketplaceList => {
            let id = ids.next_id(CommandKind::GetPlugins);
            let cmd = WispTypedClientRpcCommands::get_plugins(&id)?;
            (id, "get_plugins", cmd, None)
        }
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

pub(super) fn observe(
    state: &mut UiState,
    event: &BackendEvent,
) -> Result<Option<Vec<UiEffect>>, ProtocolDecodeError> {
    match event {
        BackendEvent::PluginsReported {
            command_id,
            snapshot,
        } => {
            let Some(pending) = &mut state.plugins.pending else {
                return Ok(None);
            };
            if pending.id != *command_id {
                return Ok(None);
            }
            pending.report = Some(if pending.report.is_some() {
                Err("Plugin command returned duplicate reports.".into())
            } else {
                snapshot.clone()
            });
            Ok(Some(Vec::new()))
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
                if let Some(Ok(snapshot)) = pending.report {
                    state.plugins.snapshot = Some(snapshot);
                }
                let message = bounded_session_text(
                    error.as_deref().unwrap_or("Plugin operation failed."),
                    SESSION_NOTICE_MAX_BYTES,
                );
                state.plugins.error = Some(message.clone());
                return Ok(Some(vec![
                    UiEffect::Notice(message),
                    UiEffect::RequestRender,
                ]));
            }
            let report = pending
                .report
                .unwrap_or_else(|| Err("Plugin command returned no report.".into()));
            match report {
                Ok(snapshot) => {
                    let notice = bounded_session_text(
                        &format_plugin_notice(&pending.action, &snapshot),
                        SESSION_NOTICE_MAX_BYTES,
                    );
                    state.plugins.snapshot = Some(snapshot);
                    state.plugins.error = None;
                    Ok(Some(vec![
                        UiEffect::Notice(notice),
                        UiEffect::RequestRender,
                    ]))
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

fn find_plugin<'a>(
    snapshot: &'a PluginsSnapshot,
    spec: &str,
) -> Option<&'a InstalledPluginSummary> {
    let clean = spec.trim();
    snapshot
        .plugins
        .iter()
        .find(|p| p.plugin_id.eq_ignore_ascii_case(clean) || p.name.eq_ignore_ascii_case(clean))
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
    if !plugin.mcp_server_names.is_empty() {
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

fn format_plugin_notice(action: &PluginCommand, snapshot: &PluginsSnapshot) -> String {
    match action {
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
            None => format!("Updated {} plugin(s).", snapshot.plugins.len()),
        },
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
                updated_at: "2026-12-01T00:00:00Z".into(),
                diagnostics: vec![],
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
                unsupported_hooks: vec!["hooks/hooks.json".into()],
                unsupported_agents: vec![],
                unsupported_lsp: vec![],
                diagnostics: vec![],
            }],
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
        ];
        for action in cases {
            let mut state = UiState::unconfigured();
            let mut ids = Ids::default();
            let effects = reduce(&mut state, UiAction::Plugin(action), &mut ids).unwrap();
            assert!(!state.plugins.pending());
            assert!(
                effects.iter().any(|e| matches!(e, UiEffect::Notice(msg) if msg.contains("Invalid /plugin argument"))),
                "expected invalid argument notice"
            );
            assert!(
                !effects
                    .iter()
                    .any(|e| matches!(e, UiEffect::SendCommand(_)))
            );
        }
    }
}
