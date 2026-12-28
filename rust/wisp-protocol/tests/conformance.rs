use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::BTreeMap;
use wisp_protocol::events::CommandFinishedOutcome;
use wisp_protocol::{commands, events, handshake_request, handshake_response};

fn fixtures(schema: &str) -> BTreeMap<String, Value> {
    let schema: Value = serde_json::from_str(schema).expect("schema must be JSON");
    serde_json::from_value(schema["x-wisp-conformance-fixtures"].clone())
        .expect("schema must contain fixture objects")
}

fn assert_round_trips<T>(
    fixtures: BTreeMap<String, Value>,
    deserialize: impl Fn(Value) -> Result<T, wisp_protocol::ProtocolDecodeError>,
) where
    T: DeserializeOwned + Serialize,
{
    assert!(!fixtures.is_empty());
    for (discriminator, fixture) in fixtures {
        assert_eq!(fixture["type"], discriminator);
        let typed: T = deserialize(fixture.clone())
            .unwrap_or_else(|error| panic!("{discriminator} did not deserialize: {error}"));
        let serialized = serde_json::to_value(typed)
            .unwrap_or_else(|error| panic!("{discriminator} did not serialize: {error}"));
        assert_eq!(serialized, fixture, "{discriminator} changed on round trip");
    }
}

#[test]
fn every_python_command_fixture_round_trips_in_rust() {
    assert_round_trips::<commands::WispTypedClientRpcCommands>(
        fixtures(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../schemas/live-rpc/commands.schema.json"
        ))),
        commands::deserialize,
    );
}

#[test]
fn model_configuration_builder_validates_persistence_and_effort_shapes() {
    use commands::{ModelConfiguration, WispTypedClientRpcCommands};
    let configuration = ModelConfiguration {
        provider: Some("custom-provider".into()),
        model: Some("custom-model".into()),
        clear_effort: true,
        persist_model_selection: true,
        ..Default::default()
    };
    let command = WispTypedClientRpcCommands::configure_model("selection", &configuration).unwrap();
    let value = command.to_value().unwrap();
    assert_eq!(value["persist_model_selection"], true);
    assert_eq!(value["clear_effort"], true);
    assert!(value.get("effort").is_none());
    let conflict = ModelConfiguration {
        effort: Some("high".into()),
        ..configuration
    };
    assert!(WispTypedClientRpcCommands::configure_model("selection", &conflict).is_err());
    let no_selection = ModelConfiguration {
        persist_model_selection: true,
        ..Default::default()
    };
    assert!(WispTypedClientRpcCommands::configure_model("selection", &no_selection).is_err());
    assert!(
        WispTypedClientRpcCommands::configure_model(
            "selection",
            &ModelConfiguration {
                provider: Some("alpha".into()),
                ..Default::default()
            }
        )
        .is_ok()
    );
}

#[test]
fn secret_commands_redact_debug_output() {
    let command = commands::WispTypedClientRpcCommands::store_api_key(
        "store-1",
        "anthropic",
        "sentinel-secret",
    )
    .unwrap();
    let debug = format!("{command:?}");

    assert!(!debug.contains("sentinel-secret"));
    assert!(debug.contains("<redacted>"));
}

#[test]
fn tui_command_builders_preserve_the_canonical_wire_contract() {
    let catalog = commands::WispTypedClientRpcCommands::get_model_catalog("models-1")
        .unwrap()
        .into_value()
        .unwrap();
    assert_eq!(
        catalog,
        serde_json::json!({"type": "get_model_catalog", "id": "models-1"})
    );

    let prompt = commands::WispTypedClientRpcCommands::prompt("prompt-1", "hello")
        .unwrap()
        .into_value()
        .unwrap();
    assert_eq!(
        prompt,
        serde_json::json!({"type": "prompt", "id": "prompt-1", "prompt": "hello"})
    );

    let init = commands::WispTypedClientRpcCommands::init("init-1")
        .unwrap()
        .into_value()
        .unwrap();
    assert_eq!(init, serde_json::json!({"type": "init", "id": "init-1"}));

    let steer = commands::WispTypedClientRpcCommands::steer("steer-1", "change course")
        .unwrap()
        .into_value()
        .unwrap();
    assert_eq!(
        steer,
        serde_json::json!({"type": "steer", "id": "steer-1", "content": "change course"})
    );

    let follow_up = commands::WispTypedClientRpcCommands::follow_up("follow-up-1", "continue")
        .unwrap()
        .into_value()
        .unwrap();
    assert_eq!(
        follow_up,
        serde_json::json!({"type": "follow_up", "id": "follow-up-1", "content": "continue"})
    );

    let queue_state = commands::WispTypedClientRpcCommands::get_queue_state("queue-state-1")
        .unwrap()
        .into_value()
        .unwrap();
    assert_eq!(
        queue_state,
        serde_json::json!({"type": "get_queue_state", "id": "queue-state-1"})
    );

    let pop = commands::WispTypedClientRpcCommands::pop_queue(
        "queue-pop-1",
        commands::QueueKind::FollowUp,
    )
    .unwrap()
    .into_value()
    .unwrap();
    assert_eq!(
        pop,
        serde_json::json!({"type": "pop_queue", "id": "queue-pop-1", "kind": "follow_up"})
    );
    assert_eq!(commands::QueueKind::Steering.as_wire_value(), "steering");

    let approval = commands::WispTypedClientRpcCommands::approval(
        "approval-1",
        "call-1",
        true,
        None,
        Some(commands::ApprovalScope::ToolSession),
    )
    .unwrap()
    .into_value()
    .unwrap();
    assert_eq!(
        approval,
        serde_json::json!({
            "type": "approval",
            "id": "approval-1",
            "call_id": "call-1",
            "approved": true,
            "scope": "tool_session"
        })
    );

    let denial = commands::WispTypedClientRpcCommands::approval(
        "approval-2",
        "call-2",
        false,
        Some("Denied from TUI"),
        None,
    )
    .unwrap()
    .into_value()
    .unwrap();
    assert_eq!(
        denial,
        serde_json::json!({
            "type": "approval",
            "id": "approval-2",
            "call_id": "call-2",
            "approved": false,
            "reason": "Denied from TUI"
        })
    );

    let stats = commands::WispTypedClientRpcCommands::get_session_stats("stats-1")
        .unwrap()
        .into_value()
        .unwrap();
    assert_eq!(
        stats,
        serde_json::json!({"type": "get_session_stats", "id": "stats-1"})
    );

    let sessions = commands::WispTypedClientRpcCommands::get_sessions("sessions-1")
        .unwrap()
        .into_value()
        .unwrap();
    assert_eq!(
        sessions,
        serde_json::json!({"type": "get_sessions", "id": "sessions-1", "limit": 50})
    );

    let new_session = commands::WispTypedClientRpcCommands::new_session("new-1")
        .unwrap()
        .into_value()
        .unwrap();
    assert_eq!(
        new_session,
        serde_json::json!({"type": "new_session", "id": "new-1"})
    );

    let selected = commands::WispTypedClientRpcCommands::select_session("select-1", "session-1")
        .unwrap()
        .into_value()
        .unwrap();
    assert_eq!(
        selected,
        serde_json::json!({"type": "select_session", "id": "select-1", "session_id": "session-1"})
    );

    let current_messages = commands::WispTypedClientRpcCommands::get_messages("messages-1", None)
        .unwrap()
        .into_value()
        .unwrap();
    assert_eq!(
        current_messages,
        serde_json::json!({
            "type": "get_messages", "id": "messages-1", "limit": 200,
            "complete_structure": true, "full_content": false
        })
    );

    let selected_messages =
        commands::WispTypedClientRpcCommands::get_messages("messages-2", Some("session-1"))
            .unwrap()
            .into_value()
            .unwrap();
    assert_eq!(
        selected_messages,
        serde_json::json!({
            "type": "get_messages", "id": "messages-2", "session_id": "session-1",
            "limit": 200, "complete_structure": true, "full_content": false
        })
    );

    let older = commands::WispTypedClientRpcCommands::get_messages_older(
        "messages-3",
        Some("session-1"),
        "entry-75",
    )
    .unwrap()
    .into_value()
    .unwrap();
    assert_eq!(
        older,
        serde_json::json!({
            "type": "get_messages", "id": "messages-3", "session_id": "session-1",
            "limit": 75, "before_entry_id": "entry-75", "complete_structure": true,
            "full_content": false, "allow_during_prompt": true
        })
    );

    let hydration_older = commands::WispTypedClientRpcCommands::get_messages_hydration_older(
        "messages-hydration",
        Some("session-1"),
        "entry-200",
    )
    .unwrap()
    .into_value()
    .unwrap();
    assert_eq!(
        hydration_older,
        serde_json::json!({
            "type": "get_messages", "id": "messages-hydration", "session_id": "session-1",
            "limit": 500, "before_entry_id": "entry-200", "complete_structure": true,
            "stream_older": true,
            "full_content": false, "allow_during_prompt": true
        })
    );

    let newer =
        commands::WispTypedClientRpcCommands::get_messages_newer("messages-4", None, "entry-75")
            .unwrap()
            .into_value()
            .unwrap();
    assert_eq!(
        newer,
        serde_json::json!({
            "type": "get_messages", "id": "messages-4", "limit": 75,
            "after_entry_id": "entry-75", "complete_structure": true,
            "full_content": false, "allow_during_prompt": true
        })
    );

    let detail = commands::WispTypedClientRpcCommands::get_message_detail(
        "messages-5",
        Some("session-1"),
        "entry-76",
    )
    .unwrap()
    .into_value()
    .unwrap();
    assert_eq!(
        detail,
        serde_json::json!({
            "type": "get_messages", "id": "messages-5", "session_id": "session-1",
            "limit": 1, "entry_ids": ["entry-76"], "complete_structure": true,
            "full_content": true, "allow_during_prompt": true
        })
    );

    let named = commands::WispTypedClientRpcCommands::set_session_name("name-1", "release work")
        .unwrap()
        .into_value()
        .unwrap();
    assert_eq!(
        named,
        serde_json::json!({"type": "set_session_name", "id": "name-1", "name": "release work"})
    );
    let cleared = commands::WispTypedClientRpcCommands::set_session_name("name-2", "")
        .unwrap()
        .into_value()
        .unwrap();
    assert_eq!(
        cleared,
        serde_json::json!({"type": "set_session_name", "id": "name-2", "name": ""})
    );

    let moved = commands::WispTypedClientRpcCommands::change_directory("cd-1", "~/work/app")
        .unwrap()
        .into_value()
        .unwrap();
    assert_eq!(
        moved,
        serde_json::json!({"type": "change_directory", "id": "cd-1", "path": "~/work/app"})
    );

    let cloned = commands::WispTypedClientRpcCommands::clone_session("clone-1")
        .unwrap()
        .into_value()
        .unwrap();
    assert_eq!(
        cloned,
        serde_json::json!({"type": "clone_session", "id": "clone-1"})
    );

    let forked = commands::WispTypedClientRpcCommands::fork_session("fork-1", "entry-1")
        .unwrap()
        .into_value()
        .unwrap();
    assert_eq!(
        forked,
        serde_json::json!({"type": "fork_session", "id": "fork-1", "entry_id": "entry-1"})
    );

    let first_tree = commands::WispTypedClientRpcCommands::get_session_tree("tree-1", None)
        .unwrap()
        .into_value()
        .unwrap();
    assert_eq!(
        first_tree,
        serde_json::json!({"type": "get_session_tree", "id": "tree-1", "limit": 200, "view": "tree"})
    );
    let next_tree =
        commands::WispTypedClientRpcCommands::get_session_tree("tree-2", Some("entry-200"))
            .unwrap()
            .into_value()
            .unwrap();
    assert_eq!(
        next_tree,
        serde_json::json!({
            "type": "get_session_tree", "id": "tree-2", "limit": 200, "view": "tree",
            "after_entry_id": "entry-200"
        })
    );

    let navigated =
        commands::WispTypedClientRpcCommands::navigate_session_tree("navigate-1", "entry-2")
            .unwrap()
            .into_value()
            .unwrap();
    assert_eq!(
        navigated,
        serde_json::json!({
            "type": "navigate_session_tree", "id": "navigate-1", "entry_id": "entry-2"
        })
    );

    let unreverted = commands::WispTypedClientRpcCommands::unrevert_session_tree("unrevert-1")
        .unwrap()
        .into_value()
        .unwrap();
    assert_eq!(
        unreverted,
        serde_json::json!({"type": "unrevert_session_tree", "id": "unrevert-1"})
    );

    assert!(commands::WispTypedClientRpcCommands::set_session_name("", "name").is_err());
    assert!(commands::WispTypedClientRpcCommands::clone_session(&"x".repeat(257)).is_err());
    assert!(commands::WispTypedClientRpcCommands::fork_session("fork-empty", "").is_err());
    assert!(
        commands::WispTypedClientRpcCommands::navigate_session_tree("navigate-empty", "").is_err()
    );
    assert!(
        commands::WispTypedClientRpcCommands::get_session_tree("tree-empty", Some("")).is_err()
    );
    assert!(commands::WispTypedClientRpcCommands::unrevert_session_tree("").is_err());
    let oversized_entry_id = "x".repeat(8 * 1024);
    assert_eq!(
        commands::WispTypedClientRpcCommands::fork_session("fork-long", &oversized_entry_id)
            .unwrap()
            .into_value()
            .unwrap()["entry_id"],
        oversized_entry_id
    );

    let cancel = commands::WispTypedClientRpcCommands::cancel("cancel-1", "prompt-1")
        .unwrap()
        .into_value()
        .unwrap();
    assert_eq!(
        cancel,
        serde_json::json!({"type": "cancel", "id": "cancel-1", "target_id": "prompt-1"})
    );

    let trusted = commands::WispTypedClientRpcCommands::trust(
        "trust-1",
        "trust-req-1",
        true,
        None,
        Some(false),
    )
    .unwrap()
    .into_value()
    .unwrap();
    assert_eq!(
        trusted,
        serde_json::json!({
            "type": "trust",
            "id": "trust-1",
            "request_id": "trust-req-1",
            "trusted": true,
            "transient": false
        })
    );

    let denied = commands::WispTypedClientRpcCommands::trust(
        "trust-2",
        "trust-req-2",
        false,
        Some("Trust prompt cancelled"),
        Some(true),
    )
    .unwrap()
    .into_value()
    .unwrap();
    assert_eq!(
        denied,
        serde_json::json!({
            "type": "trust",
            "id": "trust-2",
            "request_id": "trust-req-2",
            "trusted": false,
            "reason": "Trust prompt cancelled",
            "transient": true
        })
    );
}

#[test]
fn approval_builder_rejects_denied_scopes_and_invalid_ids() {
    assert!(
        commands::WispTypedClientRpcCommands::approval(
            "approval-1",
            "call-1",
            false,
            None,
            Some(commands::ApprovalScope::AllSession),
        )
        .is_err()
    );
    assert!(commands::WispTypedClientRpcCommands::prompt("", "hello").is_err());
    assert!(commands::WispTypedClientRpcCommands::init("").is_err());
    assert!(commands::WispTypedClientRpcCommands::steer("", "hello").is_err());
    assert!(commands::WispTypedClientRpcCommands::follow_up(&"x".repeat(257), "hello").is_err());
    assert!(commands::WispTypedClientRpcCommands::get_queue_state("").is_err());
    assert!(
        commands::WispTypedClientRpcCommands::pop_queue("", commands::QueueKind::Steering,)
            .is_err()
    );
    assert!(commands::WispTypedClientRpcCommands::get_sessions(&"x".repeat(257)).is_err());
    assert!(commands::WispTypedClientRpcCommands::select_session("select-1", "").is_err());
    assert!(commands::WispTypedClientRpcCommands::get_messages("messages-1", Some("")).is_err());
    assert!(
        commands::WispTypedClientRpcCommands::get_messages_older("messages-1", None, "").is_err()
    );
    assert!(
        commands::WispTypedClientRpcCommands::get_messages_newer("messages-1", None, "").is_err()
    );
    assert!(
        commands::WispTypedClientRpcCommands::get_message_detail("messages-1", None, "").is_err()
    );
    assert!(
        commands::WispTypedClientRpcCommands::approval(
            "approval-1",
            "",
            true,
            None,
            Some(commands::ApprovalScope::Once),
        )
        .is_err()
    );
}

#[test]
fn approval_builder_serializes_every_approved_scope() {
    for (scope, expected) in [
        (commands::ApprovalScope::Once, "once"),
        (commands::ApprovalScope::ToolSession, "tool_session"),
        (commands::ApprovalScope::AllSession, "all_session"),
    ] {
        let command = commands::WispTypedClientRpcCommands::approval(
            "approval-1",
            "call-1",
            true,
            None,
            Some(scope),
        )
        .unwrap()
        .into_value()
        .unwrap();
        assert_eq!(command["scope"], expected);
    }
}

#[test]
fn every_python_event_fixture_round_trips_in_rust() {
    let fixtures = fixtures(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/live-rpc/events.schema.json"
    )));
    assert_round_trips::<events::WispCurrentLiveEventOutput>(fixtures, events::deserialize);
}

#[test]
fn every_python_event_fixture_maps_to_its_exact_wire_variant() {
    use events::wire::WispCurrentLiveEventOutput as Wire;

    let fixtures = fixtures(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/live-rpc/events.schema.json"
    )));
    assert_eq!(fixtures.len(), 82);

    for (discriminator, fixture) in fixtures {
        let event = events::deserialize(fixture)
            .unwrap_or_else(|error| panic!("{discriminator} did not deserialize: {error}"));
        let matched = match event.payload() {
            Wire::AgentCompleted(_) => "agent.completed",
            Wire::AgentStarted(_) => "agent.started",
            Wire::CompactionCompleted(_) => "compaction.completed",
            Wire::CompactionStarted(_) => "compaction.started",
            Wire::ContextEstimated(_) => "context.estimated",
            Wire::ContextOverflow(_) => "context.overflow",
            Wire::ContextPressure(_) => "context.pressure",
            Wire::ErrorEvent(_) => "error",
            Wire::McpStatusUpdated(_) => "mcp.status.updated",
            Wire::MessageCompleted(_) => "message.completed",
            Wire::MessageDelta(_) => "message.delta",
            Wire::MessageStarted(_) => "message.started",
            Wire::ModelProviderAutoSwitched(_) => "model.provider_auto_switched",
            Wire::PluginsCatalogUpdated(_) => "plugins.catalog.updated",
            Wire::ProcessEnded(_) => "process.ended",
            Wire::ProjectConfigApplied(_) => "project.config.applied",
            Wire::ProjectFilesInvalidated(_) => "project_files.invalidated",
            Wire::ProviderRetrying(_) => "provider.retrying",
            Wire::QueueItemsRemoved(_) => "queue.items.removed",
            Wire::QueueMessageInjected(_) => "queue.message.injected",
            Wire::QueueUpdated(_) => "queue.updated",
            Wire::RpcCodemodeReported(_) => "rpc.codemode",
            Wire::RpcCommandFinished(_) => "rpc.command.finished",
            Wire::RpcCommandStarted(_) => "rpc.command.started",
            Wire::RpcCommandsReported(_) => "rpc.commands",
            Wire::RpcConnectionCatalogReported(_) => "rpc.connection_catalog",
            Wire::RpcDeviceCodeReported(_) => "rpc.device_code",
            Wire::RpcDeviceCodeProgressReported(_) => "rpc.device_code.progress",
            Wire::RpcGitDiffReported(_) => "rpc.git_diff",
            Wire::RpcMcpStatusReported(_) => "rpc.mcp",
            Wire::RpcMcpLoginStarted(_) => "rpc.mcp.login",
            Wire::RpcMcpSnippetPreviewed(_) => "rpc.mcp.preview",
            Wire::RpcMessagesReported(_) => "rpc.messages",
            Wire::RpcModelCatalogReported(_) => "rpc.model_catalog",
            Wire::RpcPermissionsReported(_) => "rpc.permissions",
            Wire::RpcPluginsReported(_) => "rpc.plugins",
            Wire::RpcProcessOutputReported(_) => "rpc.process_output",
            Wire::RpcProcessesReported(_) => "rpc.processes",
            Wire::RpcProjectFilesReported(_) => "rpc.project_files",
            Wire::RpcSessionCloned(_) => "rpc.session.cloned",
            Wire::RpcSessionDeleted(_) => "rpc.session.deleted",
            Wire::RpcSessionForked(_) => "rpc.session.forked",
            Wire::RpcSessionNameChanged(_) => "rpc.session.name_changed",
            Wire::RpcSessionTitleGenerated(_) => "rpc.session.title_generated",
            Wire::RpcSessionSelected(_) => "rpc.session.selected",
            Wire::RpcSessionTreeReported(_) => "rpc.session.tree",
            Wire::RpcSessionTreeNavigated(_) => "rpc.session.tree.navigated",
            Wire::RpcSessionTreeUnreverted(_) => "rpc.session.tree.unreverted",
            Wire::RpcSessionsReported(_) => "rpc.sessions",
            Wire::RpcSettingsReloaded(_) => "rpc.settings.reloaded",
            Wire::RpcSettingsReported(_) => "rpc.settings",
            Wire::RpcShellCompleted(_) => "rpc.shell.completed",
            Wire::RpcShellProgress(_) => "rpc.shell.progress",
            Wire::RpcSkillsReported(_) => "rpc.skills",
            Wire::RpcStartupHistoryPreview(_) => "rpc.startup.history_preview",
            Wire::RpcStateReported(_) => "rpc.state",
            Wire::RpcSubagentsReported(_) => "rpc.subagents",
            Wire::RpcTrustReported(_) => "rpc.trust",
            Wire::RpcUpdateInstalled(_) => "rpc.update.installed",
            Wire::RpcUpdateStatusReported(_) => "rpc.update.status",
            Wire::RpcWorkspaceReported(_) => "rpc.workspace",
            Wire::SessionDirectoryChanged(_) => "session.directory_changed",
            Wire::SessionSaved(_) => "session.saved",
            Wire::SessionStatsReported(_) => "session.stats",
            Wire::SkillCatalogUpdated(_) => "skill.catalog.updated",
            Wire::SkillInvoked(_) => "skill.invoked",
            Wire::ToolApprovalRequested(_) => "tool.approval.requested",
            Wire::ToolApprovalResolved(_) => "tool.approval.resolved",
            Wire::ToolApprovalReviewed(_) => "tool.approval.reviewed",
            Wire::ToolCallRequested(_) => "tool.call",
            Wire::ToolExecutionEnded(_) => "tool.execution.ended",
            Wire::ToolExecutionProgress(_) => "tool.execution.progress",
            Wire::ToolExecutionStarted(_) => "tool.execution.started",
            Wire::ToolNestedCallEnded(_) => "tool.nested.ended",
            Wire::ToolNestedCallStarted(_) => "tool.nested.started",
            Wire::ToolResultReady(_) => "tool.result",
            Wire::TrustRequested(_) => "trust.requested",
            Wire::TrustResolved(_) => "trust.resolved",
            Wire::TurnCompleted(_) => "turn.completed",
            Wire::TurnStarted(_) => "turn.started",
            Wire::WarningEvent(_) => "warning",
            Wire::WebSearchPerformed(_) => "web.search",
        };
        assert_eq!(matched, discriminator);
        assert_eq!(event.event_type_str(), discriminator);
        assert_eq!(event.event_type(), discriminator);
    }
}

#[test]
fn ambiguous_event_shapes_preserve_their_typed_variants() {
    use events::wire::WispCurrentLiveEventOutput as Wire;

    let fixtures = fixtures(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/live-rpc/events.schema.json"
    )));

    let tool_ended = events::deserialize(fixtures["tool.execution.ended"].clone()).unwrap();
    assert!(matches!(tool_ended.payload(), Wire::ToolExecutionEnded(_)));

    let tool_result = events::deserialize(fixtures["tool.result"].clone()).unwrap();
    assert!(matches!(tool_result.payload(), Wire::ToolResultReady(_)));

    let error_event = events::deserialize(fixtures["error"].clone()).unwrap();
    assert!(matches!(error_event.payload(), Wire::ErrorEvent(_)));

    let warning_event = events::deserialize(fixtures["warning"].clone()).unwrap();
    assert!(matches!(warning_event.payload(), Wire::WarningEvent(_)));
}

#[test]
fn model_catalog_projection_is_correlated_and_bounded() {
    let fixture = fixtures(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/live-rpc/events.schema.json"
    )))
    .remove("rpc.model_catalog")
    .unwrap();
    let event = events::deserialize(fixture).unwrap();
    let catalog = event.model_catalog("command-1").unwrap();
    assert_eq!(catalog.selection.provider, "fixture");
    assert_eq!(
        catalog.providers[0].models[0].effort_levels,
        ["low", "high"]
    );
    assert!(event.model_catalog("stale-command").is_none());

    let models = (0..512)
        .map(|index| {
            serde_json::json!({
                "id": format!("model-{index}"),
                "lifecycle": null,
                "effort_levels": []
            })
        })
        .collect::<Vec<_>>();
    let providers = (0..9)
        .map(|index| {
            serde_json::json!({
                "name": format!("provider-{index}"),
                "display_name": format!("Provider {index}"),
                "default_model": "model-0",
                "available": true,
                "models": models
            })
        })
        .collect::<Vec<_>>();
    assert!(
        events::deserialize(serde_json::json!({
            "type": "rpc.model_catalog",
            "timestamp": "2025-01-02T03:04:05Z",
            "command_id": "models-oversized",
            "catalog": {
                "selection": {
                    "provider": "provider-0",
                    "model": null,
                    "effective_model": "model-0",
                    "catalog_model": "model-0",
                    "effort": null
                },
                "providers": providers
            }
        }))
        .is_err()
    );
}

#[test]
fn future_and_malformed_types_fail_closed() {
    assert!(commands::deserialize(serde_json::json!({"type": "future.command"})).is_err());
    assert!(events::deserialize(serde_json::json!({"type": "future.event"})).is_err());
    assert!(
        serde_json::from_str::<commands::WispTypedClientRpcCommands>(
            r#"{"type":"prompt","type":"prompt","prompt":"duplicate"}"#
        )
        .is_err()
    );
    assert!(serde_json::from_str::<events::WispCurrentLiveEventOutput>(r#"{"#).is_err());
}

#[test]
fn canonical_command_cross_field_constraints_fail_closed() {
    let invalid_commands = [
        serde_json::json!({
            "type": "approval",
            "call_id": "call-1",
            "approved": false,
            "scope": "all_session"
        }),
        serde_json::json!({
            "type": "get_messages",
            "before_entry_id": "before",
            "after_entry_id": "after"
        }),
        serde_json::json!({
            "type": "get_messages",
            "entry_ids": ["entry-1", "entry-1"]
        }),
        serde_json::json!({
            "type": "get_messages",
            "full_content": true
        }),
        serde_json::json!({
            "type": "configure",
            "clear_effort": false
        }),
        serde_json::json!({
            "type": "configure",
            "effort": "high",
            "clear_effort": true
        }),
    ];

    for command in invalid_commands {
        assert!(commands::deserialize(command.clone()).is_err());
        assert!(serde_json::from_value::<commands::WispTypedClientRpcCommands>(command).is_err());
    }
}

#[test]
fn canonical_event_cross_field_constraints_fail_closed() {
    let mut event_fixtures = fixtures(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/live-rpc/events.schema.json"
    )));
    let mut invalid_events = Vec::new();

    let mut commands = event_fixtures.remove("rpc.commands").unwrap();
    commands["commands"] = serde_json::json!([{
        "name": "inspect",
        "title": "Inspect",
        "description": "Inspect state",
        "category": "general",
        "aliases": [],
        "slash_command": "/wrong",
        "slash_aliases": [],
        "arguments": [],
        "accepts_arguments": false,
        "prefill_on_partial_enter": false,
        "order": 1
    }]);
    invalid_events.push(commands);

    let mut cloned = event_fixtures.remove("rpc.session.cloned").unwrap();
    cloned["session_id"] = cloned["source_session_id"].clone();
    invalid_events.push(cloned);

    let mut navigated = event_fixtures.remove("rpc.session.tree.navigated").unwrap();
    navigated["changed"] = serde_json::json!(false);
    invalid_events.push(navigated);

    let mut unreverted = event_fixtures
        .remove("rpc.session.tree.unreverted")
        .unwrap();
    unreverted["active_leaf_id"] = unreverted["previous_active_leaf_id"].clone();
    invalid_events.push(unreverted);

    let tree_node = serde_json::json!({
        "entry_id": "entry-1",
        "parent_id": null,
        "operation_id": null,
        "created_at": "2026-01-02T03:04:05Z",
        "kind": "event",
        "role": null,
        "preview": "fixture",
        "preview_truncated": false
    });
    let tree_fixture = event_fixtures.remove("rpc.session.tree").unwrap();

    let mut oversized_page = tree_fixture.clone();
    oversized_page["session_id"] = serde_json::json!("session-1");
    oversized_page["session_path"] = serde_json::json!("fixture.jsonl");
    oversized_page["nodes"] = serde_json::json!([tree_node.clone()]);
    invalid_events.push(oversized_page);

    let mut duplicate_page = tree_fixture.clone();
    duplicate_page["session_id"] = serde_json::json!("session-1");
    duplicate_page["session_path"] = serde_json::json!("fixture.jsonl");
    duplicate_page["total_node_count"] = serde_json::json!(2);
    duplicate_page["nodes"] = serde_json::json!([tree_node.clone(), tree_node.clone()]);
    invalid_events.push(duplicate_page);

    let mut mismatched_cursor = tree_fixture;
    mismatched_cursor["session_id"] = serde_json::json!("session-1");
    mismatched_cursor["session_path"] = serde_json::json!("fixture.jsonl");
    mismatched_cursor["total_node_count"] = serde_json::json!(2);
    mismatched_cursor["nodes"] = serde_json::json!([tree_node]);
    mismatched_cursor["truncated"] = serde_json::json!(true);
    mismatched_cursor["next_after_entry_id"] = serde_json::json!("wrong-entry");
    invalid_events.push(mismatched_cursor);

    for event in invalid_events {
        assert!(events::deserialize(event).is_err());
    }
}

#[test]
fn generated_handshake_types_preserve_the_current_contract() {
    let request_value = serde_json::json!({
        "type": "rpc.handshake.request",
        "frontend_name": "wisp-rust-tui",
        "frontend_version": "0.1.0",
        "supported_capabilities": [],
        "required_capabilities": []
    });
    let accepted_value = serde_json::json!({
        "type": "rpc.handshake.accepted",
        "backend_package_version": "0.1.0",
        "capabilities": [],
        "limits": {"max_client_frame_bytes": 1024, "max_server_frame_bytes": 2048}
    });

    let request = handshake_request::RpcHandshakeRequest::try_from(request_value.clone())
        .expect("request must deserialize");
    let accepted: handshake_response::RpcHandshakeResponse =
        handshake_response::deserialize(accepted_value.clone()).expect("response must deserialize");
    assert_eq!(request.into_value().unwrap(), request_value);
    assert_eq!(serde_json::to_value(accepted).unwrap(), accepted_value);
}

#[test]
fn handshake_cross_field_invariants_fail_closed() {
    let invalid_requests = [serde_json::json!({
        "type": "rpc.handshake.request",
        "frontend_name": "fixture",
        "frontend_version": "0.1.0",
        "supported_capabilities": [],
        "required_capabilities": ["missing"]
    })];
    for request in invalid_requests {
        assert!(handshake_request::deserialize(request).is_err());
    }

    let removed_version_fields = serde_json::json!({
        "type": "rpc.handshake.request",
        "frontend_name": "fixture",
        "frontend_version": "0.1.0",
        "min_protocol_version": 9,
        "max_protocol_version": 9,
        "supported_capabilities": [],
        "required_capabilities": []
    });
    assert!(handshake_request::deserialize(removed_version_fields).is_err());
}

#[test]
fn current_helpers_match_the_embedded_manifest_and_wire_contract() {
    let manifest: Value =
        serde_json::from_str(wisp_protocol::LIVE_RPC_MANIFEST_JSON).expect("manifest is JSON");
    assert!(manifest.get("live_protocol_version").is_none());
    assert!(manifest.get("event_schema_version").is_none());
    assert_eq!(
        manifest["fixed_handshake_frame_bytes"],
        wisp_protocol::HANDSHAKE_FRAME_BYTES
    );
    assert_eq!(
        manifest["maximum_application_frame_bytes"],
        wisp_protocol::MAX_APPLICATION_FRAME_BYTES
    );
    assert_eq!(
        manifest["supported_capabilities"],
        serde_json::json!(wisp_protocol::SUPPORTED_CAPABILITIES)
    );

    let request = handshake_request::RpcHandshakeRequest::current("wisp-rust-tui", "0.1.0")
        .expect("current request is valid")
        .into_value()
        .unwrap();
    assert!(request.get("min_protocol_version").is_none());
    assert!(request.get("max_protocol_version").is_none());

    let shutdown = commands::WispTypedClientRpcCommands::shutdown("shutdown-1")
        .expect("shutdown command is valid")
        .into_value()
        .unwrap();
    assert_eq!(
        shutdown,
        serde_json::json!({"type": "shutdown", "id": "shutdown-1"})
    );
}

#[test]
fn response_and_event_accessors_use_validated_wire_values() {
    let accepted = handshake_response::deserialize(serde_json::json!({
        "type": "rpc.handshake.accepted",
        "backend_package_version": "0.1.0",
        "capabilities": [],
        "limits": {"max_client_frame_bytes": 1024, "max_server_frame_bytes": 2048}
    }))
    .unwrap();
    assert_eq!(accepted.backend_package_version(), "0.1.0");
    assert_eq!(accepted.accepted_contract(), Some((1024, 2048)));
    assert_eq!(accepted.negotiated_capabilities(), Some(Vec::new()));
    assert!(accepted.rejection().is_none());

    let negotiated_request = handshake_request::RpcHandshakeRequest::with_capabilities(
        "wisp-desktop",
        "0.1.0",
        wisp_protocol::SUPPORTED_CAPABILITIES,
        &[wisp_protocol::CAPABILITY_CLIENT_OPENS_URLS],
    )
    .expect("capability handshake request is valid");
    let negotiated_accepted = handshake_response::deserialize(serde_json::json!({
        "type": "rpc.handshake.accepted",
        "backend_package_version": "0.1.0",
        "capabilities": [wisp_protocol::CAPABILITY_CLIENT_OPENS_URLS],
        "limits": {"max_client_frame_bytes": 1024, "max_server_frame_bytes": 2048}
    }))
    .unwrap();
    assert!(
        negotiated_accepted
            .validate_against(&negotiated_request)
            .is_ok()
    );
    assert!(accepted.validate_against(&negotiated_request).is_err());
    assert!(
        negotiated_accepted
            .validate_against(
                &handshake_request::RpcHandshakeRequest::current("wisp-rust-tui", "0.1.0").unwrap()
            )
            .is_err()
    );
    assert!(
        handshake_request::RpcHandshakeRequest::with_capabilities(
            "wisp-desktop",
            "0.1.0",
            &[
                wisp_protocol::CAPABILITY_TUI_SETTINGS,
                wisp_protocol::CAPABILITY_TUI_SETTINGS,
            ],
            &[],
        )
        .is_err()
    );
    assert!(
        handshake_request::RpcHandshakeRequest::with_capabilities(
            "wisp-desktop",
            "0.1.0",
            &[wisp_protocol::CAPABILITY_TUI_SETTINGS],
            &[wisp_protocol::CAPABILITY_CLIENT_OPENS_URLS],
        )
        .is_err()
    );
    assert!(
        handshake_request::RpcHandshakeRequest::with_capabilities(
            "wisp-desktop",
            "0.1.0",
            &["Not Valid!"],
            &[],
        )
        .is_err()
    );

    let event = events::deserialize(serde_json::json!({
        "type": "rpc.command.finished",
        "timestamp": "2026-01-02T03:04:05Z",
        "command_id": "shutdown-1",
        "command_type": "shutdown",
        "ok": true,
        "error": null
    }))
    .unwrap();
    assert_eq!(event.event_type(), "rpc.command.finished");
    assert!(event.successful_command_finished("shutdown-1", "shutdown"));

    let failed = events::deserialize(serde_json::json!({
        "type": "rpc.command.finished",
        "timestamp": "2026-01-02T03:04:05Z",
        "command_id": "shutdown-1",
        "command_type": "shutdown",
        "ok": false,
        "error": "shutdown refused"
    }))
    .unwrap();
    assert_eq!(
        failed.command_finished_outcome("shutdown-1", "shutdown"),
        Some(CommandFinishedOutcome::Failed {
            error: Some("shutdown refused".into())
        })
    );
    assert_eq!(
        failed.command_finished_outcome("another-command", "shutdown"),
        None
    );
}

#[test]
fn command_discovery_and_mode_projections_use_existing_live_contract() {
    use commands::{AgentMode, WispTypedClientRpcCommands};
    for command in [
        WispTypedClientRpcCommands::get_commands("controls").unwrap(),
        WispTypedClientRpcCommands::get_state("controls").unwrap(),
        WispTypedClientRpcCommands::configure_mode("controls", AgentMode::Plan).unwrap(),
    ] {
        let value = serde_json::to_value(command).unwrap();
        assert_eq!(value["id"], "controls");
        assert!(
            value
                .get("persist_model_selection")
                .is_none_or(|value| value == false)
        );
    }
    let mut fixtures = fixtures(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/live-rpc/events.schema.json"
    )));
    let mut command_report = fixtures.remove("rpc.commands").unwrap();
    command_report["commands"] = serde_json::json!([{
        "name": "help", "title": "Help", "description": "Show commands", "category": "general",
        "slash_command": "/help", "aliases": [], "slash_aliases": [], "arguments": [],
        "accepts_arguments": false, "prefill_on_partial_enter": false, "order": 10
    }]);
    let command_event = events::deserialize(command_report).unwrap();
    assert!(
        !command_event
            .command_catalog("command-1")
            .unwrap()
            .is_empty()
    );
    assert!(command_event.command_catalog("stale").is_none());
    let mut state = fixtures.remove("rpc.state").unwrap();
    state["state"]["mode"] = serde_json::json!("plan");
    let event = events::deserialize(state).unwrap();
    assert_eq!(event.agent_mode("command-1"), Some(AgentMode::Plan));
    assert!(event.agent_mode("stale").is_none());
}

#[test]
fn image_commands_attach_or_omit_images() {
    let stored = serde_json::json!({
        "media_type": "image/png",
        "sha256": "a".repeat(64),
        "byte_size": 4,
        "width": 1,
        "height": 1,
    });
    let images = vec![serde_json::json!("aGk="), stored.clone()];
    let prompt = commands::WispTypedClientRpcCommands::prompt_with_images("prompt-1", "", &images)
        .expect("image-only prompt");
    let value = serde_json::to_value(&prompt).unwrap();
    assert_eq!(value["images"], serde_json::json!(["aGk=", stored]));
    assert_eq!(value["prompt"], "");
    for command in [
        commands::WispTypedClientRpcCommands::steer_with_images("steer-1", "x", &images),
        commands::WispTypedClientRpcCommands::follow_up_with_images("follow-1", "x", &images),
    ] {
        assert_eq!(
            serde_json::to_value(command.unwrap()).unwrap()["images"],
            serde_json::json!(images)
        );
    }

    let text_only = commands::WispTypedClientRpcCommands::prompt_with_images("prompt-2", "hi", &[])
        .expect("text prompt");
    assert!(
        serde_json::to_value(&text_only)
            .unwrap()
            .get("images")
            .is_none()
    );
    let too_many = vec![serde_json::json!("aGk="); 7];
    assert!(
        commands::WispTypedClientRpcCommands::steer_with_images("steer-2", "x", &too_many).is_err()
    );
    let mut bad_reference = images[1].clone();
    bad_reference["sha256"] = serde_json::json!("not-a-digest");
    assert!(
        commands::WispTypedClientRpcCommands::follow_up_with_images(
            "follow-2",
            "x",
            &[bad_reference]
        )
        .is_err()
    );
}

#[test]
fn codemode_presentation_preserves_availability() {
    use commands::{CodemodePresentation, CodemodeSetting, WispTypedClientRpcCommands};
    for setting in [
        CodemodeSetting::Automatic,
        CodemodeSetting::Always,
        CodemodeSetting::Never,
    ] {
        let value = WispTypedClientRpcCommands::codemode("availability", Some(setting))
            .unwrap()
            .into_value()
            .unwrap();
        assert_eq!(value["setting"], serde_json::to_value(setting).unwrap());
        assert!(value.get("presentation").is_none());
        for presentation in [
            CodemodePresentation::DirectAndCodemode,
            CodemodePresentation::CodemodeOnly,
        ] {
            let value = WispTypedClientRpcCommands::codemode_presentation(
                "presentation",
                setting,
                presentation,
            )
            .unwrap()
            .into_value()
            .unwrap();
            assert_eq!(value["setting"], serde_json::to_value(setting).unwrap());
            assert_eq!(
                value["presentation"],
                serde_json::to_value(presentation).unwrap()
            );
        }
    }
}

#[test]
fn startup_preview_projects_lines() {
    let mut lines = vec!["🪶".repeat(4096)];
    lines.extend((1..8).map(|i| i.to_string()));
    let preview = |lines: Value| {
        events::deserialize(serde_json::json!({
            "type": "rpc.startup.history_preview",
            "timestamp": "2026-01-02T03:04:05Z",
            "lines": lines,
        }))
    };
    let event = preview(serde_json::json!(lines)).unwrap();
    assert_eq!(event.startup_history_preview(), Some(lines));
    assert_eq!(
        preview(serde_json::json!([""]))
            .unwrap()
            .startup_history_preview(),
        Some(vec![String::new()])
    );
    for invalid in [
        serde_json::json!([]),
        serde_json::json!(vec![""; 9]),
        serde_json::json!(["🪶".repeat(4097)]),
        serde_json::json!([1]),
        serde_json::json!("one line"),
    ] {
        assert!(preview(invalid).is_err());
    }
}

#[test]
fn upfront_trust_and_session_deletion_round_trip() {
    use commands::WispTypedClientRpcCommands;

    let commands = [
        WispTypedClientRpcCommands::get_trust("trust-get-1").unwrap(),
        WispTypedClientRpcCommands::set_trust("trust-set-1", true, Some(false)).unwrap(),
        WispTypedClientRpcCommands::forget_trust("trust-forget-1").unwrap(),
        WispTypedClientRpcCommands::delete_session("del-1", "session-123").unwrap(),
    ];
    let serialized: Vec<Value> = commands
        .iter()
        .map(|command| serde_json::to_value(command).unwrap())
        .collect();
    assert_eq!(serialized[0]["type"], "get_trust");
    assert_eq!(serialized[1]["type"], "set_trust");
    assert_eq!(serialized[1]["trusted"], true);
    assert_eq!(serialized[1]["transient"], false);
    assert_eq!(serialized[2]["type"], "forget_trust");
    assert_eq!(serialized[3]["type"], "delete_session");
    assert_eq!(serialized[3]["session_id"], "session-123");

    assert!(WispTypedClientRpcCommands::delete_session("del-empty", "").is_err());

    let trust_event = events::deserialize(serde_json::json!({
        "type": "rpc.trust",
        "timestamp": "2026-01-02T03:04:05Z",
        "command_id": "trust-get-1",
        "trust": {
            "project_path": "/repo",
            "trusted": true,
            "decision": true,
            "saved": true,
            "env_override": null,
            "broad_root": false,
            "ignored_saved_trust": false
        }
    }))
    .unwrap();
    let expected_trust = events::TrustState {
        project_path: "/repo".to_owned(),
        trusted: true,
        decision: Some(true),
        saved: Some(true),
        env_override: None,
        broad_root: false,
        ignored_saved_trust: false,
    };
    assert_eq!(trust_event.trust_state("trust-get-1"), Some(expected_trust));
    assert_eq!(trust_event.trust_state("other"), None);

    let deleted_event = events::deserialize(serde_json::json!({
        "type": "rpc.session.deleted",
        "timestamp": "2026-01-02T03:04:05Z",
        "command_id": "del-1",
        "session_id": "session-123",
        "session_path": "/tmp/sessions/session-123.jsonl",
        "scratch_removed": true
    }))
    .unwrap();
    assert_eq!(
        deleted_event.session_deleted("del-1"),
        Some(events::SessionDeletion {
            session_id: "session-123".to_owned(),
            session_path: "/tmp/sessions/session-123.jsonl".to_owned(),
            scratch_removed: true,
        })
    );
    assert_eq!(deleted_event.session_deleted("other"), None);
}

#[test]
fn settings_and_update_commands_and_events_round_trip() {
    use commands::{
        McpToolExposure, RetrySettingsInput, TuiImageProtocol, UserSettingKey, UserSettingsUpdate,
        WispTypedClientRpcCommands,
    };
    use std::collections::HashMap;

    let commands = [
        WispTypedClientRpcCommands::check_update("upd-check-1").unwrap(),
        WispTypedClientRpcCommands::install_update("upd-inst-1", Some("0.2.0")).unwrap(),
        WispTypedClientRpcCommands::get_settings("set-get-1").unwrap(),
        WispTypedClientRpcCommands::update_settings(
            "set-upd-1",
            &UserSettingsUpdate {
                protected_paths: Some(vec![]),
                auto_session_title: Some(false),
                tui_keybindings: Some(HashMap::new()),
                retry: Some(RetrySettingsInput {
                    max_retries: Some(3),
                    base_delay_seconds: Some(0.5),
                    max_delay_seconds: Some(15.0),
                }),
                mcp_tool_exposure: Some(McpToolExposure::OnDemand),
                tui_images: Some(TuiImageProtocol::KittyUnicode),
                clear: vec![UserSettingKey::Model],
                ..Default::default()
            },
        )
        .unwrap(),
    ];
    let serialized: Vec<Value> = commands
        .iter()
        .map(|command| serde_json::to_value(command).unwrap())
        .collect();
    assert_eq!(serialized[0]["type"], "check_update");
    assert_eq!(serialized[1]["type"], "install_update");
    assert_eq!(serialized[1]["target_version"], "0.2.0");
    assert_eq!(serialized[2]["type"], "get_settings");
    assert_eq!(serialized[3]["type"], "update_settings");
    assert_eq!(serialized[3]["auto_session_title"], false);
    assert_eq!(serialized[3]["protected_paths"], serde_json::json!([]));
    assert_eq!(serialized[3]["tui_keybindings"], serde_json::json!({}));
    assert_eq!(serialized[3]["clear"], serde_json::json!(["model"]));

    // Presence-based empty collections deserialize cleanly, while null or empty update_settings fails.
    assert!(
        commands::deserialize(serde_json::json!({
            "type": "update_settings",
            "protected_paths": []
        }))
        .is_ok()
    );
    assert!(
        commands::deserialize(serde_json::json!({
            "type": "update_settings",
            "tui_keybindings": {}
        }))
        .is_ok()
    );
    for invalid in [
        serde_json::json!({"type": "update_settings"}),
        serde_json::json!({"type": "update_settings", "protected_paths": null}),
        serde_json::json!({"type": "update_settings", "tui_keybindings": null}),
        serde_json::json!({"type": "update_settings", "clear": []}),
        serde_json::json!({"type": "update_settings", "clear": ["model", "model"]}),
        serde_json::json!({"type": "update_settings", "model": "gpt-5", "clear": ["model"]}),
        serde_json::json!({"type": "update_settings", "retry": {"base_delay_seconds": 10.0, "max_delay_seconds": 1.0}}),
    ] {
        assert!(
            commands::deserialize(invalid.clone()).is_err(),
            "expected rejection for {invalid}"
        );
    }

    let status_event = events::deserialize(serde_json::json!({
        "type": "rpc.update.status",
        "timestamp": "2026-01-02T03:04:05Z",
        "command_id": "upd-check-1",
        "update": {
            "current_version": "0.1.0",
            "latest_version": "0.2.0",
            "update_available": true,
            "can_install": true,
            "update_command": "wisp update"
        }
    }))
    .unwrap();
    assert_eq!(
        status_event.update_status("upd-check-1"),
        Some(events::UpdateStatusSnapshot {
            current_version: "0.1.0".to_owned(),
            latest_version: "0.2.0".to_owned(),
            update_available: true,
            can_install: true,
            update_command: Some("wisp update".to_owned()),
        })
    );
    assert_eq!(status_event.update_status("other"), None);

    let installed_event = events::deserialize(serde_json::json!({
        "type": "rpc.update.installed",
        "timestamp": "2026-01-02T03:04:05Z",
        "command_id": "upd-inst-1",
        "previous_version": "0.1.0",
        "installed_version": "0.2.0",
        "restart_required": true
    }))
    .unwrap();
    assert_eq!(
        installed_event.update_installed("upd-inst-1"),
        Some(events::UpdateInstalled {
            previous_version: "0.1.0".to_owned(),
            installed_version: "0.2.0".to_owned(),
            restart_required: true,
        })
    );

    let settings_event = events::deserialize(serde_json::json!({
        "type": "rpc.settings",
        "timestamp": "2026-01-02T03:04:05Z",
        "command_id": "set-get-1",
        "settings": {
            "settings_path": "/home/user/.wisp/settings.json",
            "user_only_fields": ["protected_paths"],
            "user": {
                "provider": "openai",
                "tui_keybindings": {"submit": ["enter"]}
            },
            "effective": {
                "provider": "openai",
                "session_dir": "/home/user/.wisp/sessions",
                "auth_path": "/home/user/.wisp/auth.json",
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
                "tui_keybindings": {"submit": ["enter"]}
            },
            "overrides": [{"field": "provider", "source": "env"}],
            "applied": ["web_search"],
            "restart_required": []
        }
    }))
    .unwrap();
    let projected = settings_event.settings_snapshot("set-get-1").unwrap();
    assert_eq!(projected.effective.provider, "openai");
    assert_eq!(projected.overrides.len(), 1);
    assert_eq!(projected.applied, vec!["web_search".to_owned()]);
    assert_eq!(settings_event.settings_snapshot("other"), None);
}
