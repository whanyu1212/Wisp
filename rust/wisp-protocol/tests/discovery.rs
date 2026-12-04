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
