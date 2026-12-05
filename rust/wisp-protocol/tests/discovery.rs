use serde_json::{Value, json};
use wisp_protocol::{
    commands::WispTypedClientRpcCommands,
    events::{self, McpServerLaunch, McpServerStatus},
};

fn fixture(kind: &str) -> Value {
    serde_json::from_str::<Value>(include_str!(
        "../../../tests/fixtures/rust_tui_discovery.json"
    ))
    .unwrap()[kind]
        .clone()
}

#[test]
fn python_discovery_fixtures_preserve_sources_diagnostics_and_status() {
    let skills = events::deserialize(fixture("rpc.skills")).unwrap();
    assert!(skills.skill_catalog("wrong").is_none());
    let skills = skills.skill_catalog("skills-1").unwrap();
    assert!(skills.project_trusted);
    assert_eq!(
        skills
            .entries
            .iter()
            .map(|entry| entry.source.as_str())
            .collect::<Vec<_>>(),
        [
            "project:wisp",
            "project:agents",
            "user:wisp",
            "user:agents",
            "package:wisp"
        ]
    );
    assert_eq!(
        skills.diagnostics[0].path.as_deref(),
        Some("/skills/review/SKILL.md")
    );
    assert_eq!(skills.diagnostics[1].severity.as_str(), "error");
    let updated = events::deserialize(fixture("skill.catalog.updated")).unwrap();
    assert_eq!(updated.updated_skill_catalog(), Some(skills));
    assert!(updated.skill_catalog("skills-1").is_none());
    let mcp = events::deserialize(fixture("rpc.mcp")).unwrap();
    assert!(mcp.mcp_status("wrong").is_none());
    let status = mcp.mcp_status("mcp-1").unwrap();
    assert_eq!(
        status
            .servers
            .iter()
            .map(|server| server.status)
            .collect::<Vec<_>>(),
        [
            McpServerStatus::Connected,
            McpServerStatus::Disconnected,
            McpServerStatus::Unavailable,
            McpServerStatus::Disabled
        ]
    );
    assert_eq!(status.servers[1].tool_names, ["mcp__files__read"]);
    assert_eq!(
        status.servers[2].error.as_deref(),
        Some("Server startup failed")
    );
}

#[test]
fn inspection_builders_use_existing_commands_and_status_validation() {
    assert_eq!(
        WispTypedClientRpcCommands::get_skills("s")
            .unwrap()
            .to_value()
            .unwrap(),
        json!({"type":"get_skills", "id":"s"})
    );
    assert_eq!(
        WispTypedClientRpcCommands::get_mcp_status("m")
            .unwrap()
            .to_value()
            .unwrap(),
        json!({"type":"get_mcp_status", "id":"m"})
    );
    let mut bad = fixture("rpc.mcp");
    bad["status"]["servers"][0]["status"] = json!("unknown");
    assert!(events::deserialize(bad).is_err());
}

#[test]
fn startup_mcp_status_projects_connecting_and_its_update() {
    let mut connecting = fixture("rpc.mcp");
    connecting["status"]["servers"][0]["status"] = json!("connecting");
    let status = events::deserialize(connecting)
        .unwrap()
        .mcp_status("mcp-1")
        .unwrap();
    assert_eq!(status.servers[0].status, McpServerStatus::Connecting);

    let updated = events::deserialize(fixture("mcp.status.updated")).unwrap();
    assert!(updated.mcp_status("mcp-1").is_none());
    let status = updated.updated_mcp_status().unwrap();
    assert_eq!(status.servers.len(), 1);
    assert_eq!(status.servers[0].status, McpServerStatus::Connected);
    // A request's own report is not the unprompted update.
    let reported = events::deserialize(fixture("rpc.mcp")).unwrap();
    assert!(reported.updated_mcp_status().is_none());
}

#[test]
fn actionable_skill_names_match_the_backend_directive_grammar() {
    let mut entry = events::deserialize(fixture("rpc.skills"))
        .unwrap()
        .skill_catalog("skills-1")
        .unwrap()
        .entries
        .remove(0);
    for name in [
        "review",
        "a-2-b",
        "beautiful-rust:async",
        "a:b",
        &"a".repeat(64),
        &format!("{}:{}", "a".repeat(64), "b".repeat(64)),
    ] {
        entry.name = name.into();
        assert!(entry.is_invocable(), "{name}");
    }
    for name in [
        "",
        "Review",
        "a--b",
        "-a",
        "a-",
        ":a",
        "a:",
        "a:b:c",
        "A:b",
        "a b",
        "a\n/quit",
        "a\u{1b}",
        &"a".repeat(65),
        &format!("{}:b", "a".repeat(65)),
    ] {
        entry.name = name.into();
        assert!(!entry.is_invocable(), "{name}");
    }

    let mut plugin_event = fixture("rpc.skills");
    plugin_event["catalog"]["entries"][0]["source"] = json!("user:plugin");
    plugin_event["catalog"]["entries"][0]["name"] = json!("beautiful-rust:ownership");
    plugin_event["catalog"]["commands"] = json!([
        {
            "name": "commit-commands:commit",
            "description": "Create a commit",
            "argument_hint": "[message]",
            "source": "user:plugin"
        }
    ]);
    let decoded = events::deserialize(plugin_event)
        .unwrap()
        .skill_catalog("skills-1")
        .unwrap()
        .clone();
    assert_eq!(decoded.entries[0].source.as_str(), "user:plugin");
    assert!(decoded.entries[0].is_invocable());
    assert_eq!(decoded.commands.len(), 1);
    assert_eq!(decoded.commands[0].name, "commit-commands:commit");
    assert_eq!(
        decoded.commands[0].argument_hint.as_deref(),
        Some("[message]")
    );
    assert!(decoded.commands[0].is_invocable());

    let mut cmd = decoded.commands[0].clone();
    for bad_cmd in ["single", "skill:demo", "a:b:c", "A:b", "", ":a", "a:"] {
        cmd.name = bad_cmd.into();
        assert!(!cmd.is_invocable(), "{bad_cmd}");
    }
}

#[test]
fn mcp_launch_settings_and_snippet_previews_project_from_python_fixtures() {
    let mcp = events::deserialize(fixture("rpc.mcp")).unwrap();
    let status = mcp.mcp_status("mcp-1").unwrap();
    let archived = status.servers.last().unwrap().launch.clone().unwrap();
    assert_eq!(archived.command.as_deref(), Some("uvx"));
    assert_eq!(archived.env_names, ["ARCHIVE_TOKEN"]);
    assert_eq!(
        status.servers[1].launch.as_ref().unwrap().url.as_deref(),
        Some("https://files.example/mcp")
    );

    let preview = events::deserialize(fixture("rpc.mcp.preview")).unwrap();
    assert!(preview.mcp_snippet_preview("other").is_none());
    let servers = preview.mcp_snippet_preview("preview-1").unwrap();
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0].name, "github");
    assert_eq!(
        servers[0].launch.env_names,
        ["GITHUB_PERSONAL_ACCESS_TOKEN"]
    );
}

#[test]
fn mcp_management_builders_validate_and_redact_secrets() {
    let launch = McpServerLaunch {
        command: Some("npx".into()),
        args: vec!["-y".into(), "server".into()],
        url: None,
        env_names: vec!["TOKEN".into()],
        env_from: vec!["HOME_DIR".into()],
        ..Default::default()
    };
    let add = WispTypedClientRpcCommands::add_mcp_server(
        "add-1",
        "github",
        &launch,
        &[("TOKEN".into(), "sentinel-secret".into())],
        &[],
        false,
    )
    .unwrap();
    assert!(!format!("{add:?}").contains("sentinel-secret"));
    let wire = add.to_value().unwrap();
    assert_eq!(wire["env"]["TOKEN"], "sentinel-secret");
    assert_eq!(wire["command"], "npx");
    assert!(wire.get("url").is_none());

    let preview =
        WispTypedClientRpcCommands::preview_mcp_snippet("p-1", "{\"sentinel-secret\": 1}").unwrap();
    assert!(!format!("{preview:?}").contains("sentinel-secret"));

    let enable =
        WispTypedClientRpcCommands::set_mcp_server_enabled("e-1", "github", true, Some(&launch))
            .unwrap();
    assert_eq!(
        enable.to_value().unwrap()["expected"],
        json!({
            "command": "npx",
            "args": ["-y", "server"],
            "env_names": ["TOKEN"],
            "env_from": ["HOME_DIR"],
            "header_names": [],
            "headers_from": [],
        })
    );
    assert!(
        WispTypedClientRpcCommands::set_mcp_server_enabled("e-2", "github", true, None).is_err()
    );
    assert!(
        WispTypedClientRpcCommands::set_mcp_server_enabled("e-3", "github", false, None).is_ok()
    );
    assert!(WispTypedClientRpcCommands::remove_mcp_server("r-1", "github").is_ok());
    assert!(WispTypedClientRpcCommands::reconnect_mcp("c-1").is_ok());
    assert!(WispTypedClientRpcCommands::remove_mcp_server("r-2", "").is_err());
    let tools = ["mcp__github__search".to_owned()];
    assert!(WispTypedClientRpcCommands::mark_mcp_tools_read_only("m-1", "github", &tools).is_ok());
    // The schema refuses an empty list, so nothing is marked by accident.
    assert!(WispTypedClientRpcCommands::mark_mcp_tools_read_only("m-2", "github", &[]).is_err());
}

#[test]
fn adding_an_http_server_sends_its_forwarded_headers_as_saved() {
    let launch = McpServerLaunch {
        url: Some("https://mcp.linear.app/mcp".into()),
        headers_from: vec![wisp_protocol::events::McpHeaderFrom {
            header: "Authorization".into(),
            variable: "LINEAR_API_KEY".into(),
            scheme: Some("Bearer".into()),
        }],
        ..Default::default()
    };

    let wire =
        WispTypedClientRpcCommands::add_mcp_server("add-1", "linear", &launch, &[], &[], false)
            .unwrap()
            .to_value()
            .unwrap();

    assert_eq!(
        wire["headers_from"],
        json!({"Authorization": "Bearer ${LINEAR_API_KEY}"})
    );
    assert_eq!(wire["headers"], json!({}));
}

#[test]
fn enabling_a_server_with_a_bare_header_template_sends_no_null_scheme() {
    let launch = McpServerLaunch {
        url: Some("https://mcp.example.com/mcp".into()),
        headers_from: vec![wisp_protocol::events::McpHeaderFrom {
            header: "X-API-Key".into(),
            variable: "TOKEN".into(),
            scheme: None,
        }],
        ..Default::default()
    };

    let enable =
        WispTypedClientRpcCommands::set_mcp_server_enabled("e-1", "docs", true, Some(&launch))
            .unwrap();

    assert_eq!(
        enable.to_value().unwrap()["expected"]["headers_from"],
        json!([{"header": "X-API-Key", "variable": "TOKEN"}])
    );
}

#[test]
fn plugin_commands_and_snapshot_round_trip() {
    use wisp_protocol::events::{
        MarketplaceSourceKind, PluginDiagnosticSeverity, is_valid_plugin_command_name,
    };

    assert!(is_valid_plugin_command_name("beautiful-rust:review"));
    assert!(!is_valid_plugin_command_name("skill:review"));
    assert!(!is_valid_plugin_command_name("single"));
    assert!(!is_valid_plugin_command_name("a:b:c"));

    assert_eq!(
        WispTypedClientRpcCommands::get_plugins("p-1")
            .unwrap()
            .to_value()
            .unwrap(),
        json!({"type": "get_plugins", "id": "p-1"})
    );
    assert_eq!(
        WispTypedClientRpcCommands::add_plugin_marketplace(
            "p-2",
            "owner/marketplace",
            Some("market"),
            Some("main")
        )
        .unwrap()
        .to_value()
        .unwrap(),
        json!({
            "type": "add_plugin_marketplace",
            "id": "p-2",
            "source": "owner/marketplace",
            "name": "market",
            "ref": "main"
        })
    );
    assert_eq!(
        WispTypedClientRpcCommands::remove_plugin_marketplace("p-3", "market", true)
            .unwrap()
            .to_value()
            .unwrap(),
        json!({
            "type": "remove_plugin_marketplace",
            "id": "p-3",
            "name": "market",
            "force": true
        })
    );
    assert_eq!(
        WispTypedClientRpcCommands::update_plugin_marketplace("p-4", None)
            .unwrap()
            .to_value()
            .unwrap(),
        json!({"type": "update_plugin_marketplace", "id": "p-4"})
    );
    assert_eq!(
        WispTypedClientRpcCommands::install_plugin("p-5", "plugin@market")
            .unwrap()
            .to_value()
            .unwrap(),
        json!({"type": "install_plugin", "id": "p-5", "spec": "plugin@market"})
    );
    assert_eq!(
        WispTypedClientRpcCommands::uninstall_plugin("p-6", "plugin@market", true)
            .unwrap()
            .to_value()
            .unwrap(),
        json!({"type": "uninstall_plugin", "id": "p-6", "spec": "plugin@market", "purge_data": true})
    );
    assert_eq!(
        WispTypedClientRpcCommands::set_plugin_enabled("p-7", "plugin@market", false)
            .unwrap()
            .to_value()
            .unwrap(),
        json!({"type": "set_plugin_enabled", "id": "p-7", "spec": "plugin@market", "enabled": false})
    );
    assert_eq!(
        WispTypedClientRpcCommands::update_plugin("p-8", Some("plugin@market"))
            .unwrap()
            .to_value()
            .unwrap(),
        json!({"type": "update_plugin", "id": "p-8", "spec": "plugin@market"})
    );
    let launch = McpServerLaunch {
        command: Some("npx".into()),
        args: vec!["-y".into(), "server".into()],
        env_names: vec!["TOKEN".into()],
        env_from: vec!["HOME_DIR".into()],
        ..Default::default()
    };
    assert_eq!(
        WispTypedClientRpcCommands::set_plugin_mcp_server_approved(
            "p-9",
            "plugin@market",
            "demo-mcp",
            true,
            Some(&launch),
        )
        .unwrap()
        .to_value()
        .unwrap(),
        json!({
            "type": "set_plugin_mcp_server_approved",
            "id": "p-9",
            "spec": "plugin@market",
            "server_name": "demo-mcp",
            "approved": true,
            "expected": {
                "command": "npx",
                "args": ["-y", "server"],
                "env_names": ["TOKEN"],
                "env_from": ["HOME_DIR"],
                "header_names": [],
                "headers_from": [],
            },
        })
    );
    assert!(
        WispTypedClientRpcCommands::set_plugin_mcp_server_approved(
            "p-9b",
            "plugin@market",
            "demo-mcp",
            true,
            None,
        )
        .is_err()
    );
    assert_eq!(
        WispTypedClientRpcCommands::set_plugin_mcp_server_approved(
            "p-10",
            "plugin@market",
            "demo-mcp",
            false,
            None,
        )
        .unwrap()
        .to_value()
        .unwrap(),
        json!({
            "type": "set_plugin_mcp_server_approved",
            "id": "p-10",
            "spec": "plugin@market",
            "server_name": "demo-mcp",
            "approved": false,
        })
    );
    assert!(WispTypedClientRpcCommands::install_plugin("p-bad", "").is_err());
    let secret_marketplace = WispTypedClientRpcCommands::add_plugin_marketplace(
        "p-sec",
        "https://oauth2:secret-token@example.com/repo.git",
        None,
        None,
    )
    .unwrap();
    let debug_text = format!("{secret_marketplace:?}");
    assert!(debug_text.contains("<redacted>"));
    assert!(!debug_text.contains("secret-token"));

    let event = events::deserialize(json!({
        "type": "rpc.plugins",
        "command_id": "p-1",
        "timestamp": "2026-12-01T00:00:00Z",
        "snapshot": {
            "marketplaces": [{
                "name": "market",
                "source_kind": "github",
                "source": "owner/market",
                "ref": "main",
                "commit_sha": "abc123",
                "plugin_count": 2,
                "plugins": [{
                    "name": "demo",
                    "description": "Demo plugin",
                    "version": "1.0.0"
                }],
                "updated_at": "2026-12-01T00:00:00Z",
                "diagnostics": [{
                    "code": "fallback-manifest",
                    "severity": "warning",
                    "message": "Using fallback manifest",
                    "path": ".agents/plugins/marketplace.json"
                }]
            }],
            "plugins": [{
                "plugin_id": "demo@market",
                "name": "demo",
                "marketplace": "market",
                "version": "1.0.0",
                "description": "Demo plugin",
                "enabled": true,
                "commit_sha": "abc123",
                "skill_names": ["demo:review"],
                "command_names": ["demo:lint"],
                "mcp_server_names": ["demo-mcp"],
                "mcp_servers": [{
                    "name": "demo-mcp",
                    "approved": false,
                    "launch": {
                        "command": "npx",
                        "args": ["-y", "demo-server"],
                        "env_names": ["TOKEN"],
                        "env_from": [],
                        "header_names": [],
                        "headers_from": []
                    },
                    "error": null
                }],
                "unsupported_hooks": ["hooks/hooks.json"],
                "unsupported_agents": [],
                "unsupported_lsp": [],
                "diagnostics": [{
                    "code": "unsupported-hooks",
                    "severity": "info",
                    "message": "Hooks skipped",
                    "path": "hooks/hooks.json"
                }]
            }]
        }
    }))
    .unwrap();
    assert!(event.plugins_snapshot("other").is_none());
    let snap = event.plugins_snapshot("p-1").unwrap();
    assert_eq!(snap.marketplaces.len(), 1);
    assert_eq!(snap.marketplaces[0].plugins.len(), 1);
    assert_eq!(snap.marketplaces[0].plugins[0].name, "demo");
    assert_eq!(
        snap.marketplaces[0].plugins[0].version.as_deref(),
        Some("1.0.0")
    );
    assert_eq!(
        snap.marketplaces[0].source_kind,
        MarketplaceSourceKind::Github
    );
    assert_eq!(snap.marketplaces[0].git_ref.as_deref(), Some("main"));
    assert_eq!(
        snap.marketplaces[0].diagnostics[0].severity,
        PluginDiagnosticSeverity::Warning
    );
    assert_eq!(snap.plugins.len(), 1);
    assert_eq!(snap.plugins[0].skill_names, ["demo:review"]);
    assert_eq!(snap.plugins[0].command_names, ["demo:lint"]);
    assert_eq!(
        snap.plugins[0].diagnostics[0].severity,
        PluginDiagnosticSeverity::Info
    );
}

#[test]
fn project_plugins_and_catalog_updates_decode_with_scope_and_pending_fields() {
    use wisp_protocol::events::{PluginScope, SkillSource};

    let mut skill_event = fixture("rpc.skills");
    skill_event["catalog"]["entries"][0]["source"] = json!("project:plugin");
    let decoded_skills = events::deserialize(skill_event)
        .unwrap()
        .skill_catalog("skills-1")
        .unwrap()
        .clone();
    assert_eq!(decoded_skills.entries[0].source, SkillSource::ProjectPlugin);
    assert_eq!(decoded_skills.entries[0].source.as_str(), "project:plugin");

    let update_event = events::deserialize(json!({
        "type": "plugins.catalog.updated",
        "timestamp": "2026-12-01T00:00:00Z",
        "snapshot": {
            "project_trusted": true,
            "marketplaces": [{
                "name": "repo-local",
                "scope": "project",
                "source_kind": "local",
                "source": ".wisp-marketplace",
                "ref": null,
                "commit_sha": null,
                "plugin_count": 1,
                "plugins": [{
                    "name": "helper",
                    "description": "Project helper",
                    "version": "0.1.0"
                }],
                "updated_at": "2026-12-01T00:00:00Z",
                "diagnostics": []
            }],
            "plugins": [{
                "plugin_id": "helper@repo-local",
                "name": "helper",
                "marketplace": "repo-local",
                "scope": "project",
                "version": "0.1.0",
                "description": "Project helper",
                "enabled": true,
                "commit_sha": "local",
                "skill_names": ["helper:check"],
                "command_names": [],
                "mcp_server_names": [],
                "mcp_servers": [],
                "unsupported_hooks": [],
                "unsupported_agents": [],
                "unsupported_lsp": [],
                "diagnostics": []
            }],
            "pending_marketplaces": [{
                "name": "remote-team",
                "source_kind": "github",
                "source": "acme/team-plugins",
                "ref": "main",
                "source_file": "/repo/.wisp/settings.json",
                "requires_confirmation": true
            }],
            "pending_plugins": [{
                "plugin_id": "lint@remote-team",
                "name": "lint",
                "marketplace": "remote-team",
                "marketplace_registered": false,
                "marketplace_source_kind": "github",
                "marketplace_source": "acme/team-plugins",
                "marketplace_ref": "main",
                "requires_confirmation": true,
                "source_file": "/repo/.wisp/settings.json"
            }],
            "project_diagnostics": []
        }
    }))
    .unwrap();
    let snap = update_event.updated_plugins_snapshot().unwrap();
    assert!(snap.project_trusted);
    assert_eq!(snap.marketplaces[0].scope, PluginScope::Project);
    assert_eq!(snap.plugins[0].scope, PluginScope::Project);
    assert_eq!(snap.pending_marketplaces.len(), 1);
    assert_eq!(snap.pending_marketplaces[0].name, "remote-team");
    assert_eq!(snap.pending_plugins.len(), 1);
    assert_eq!(snap.pending_plugins[0].plugin_id, "lint@remote-team");
}
