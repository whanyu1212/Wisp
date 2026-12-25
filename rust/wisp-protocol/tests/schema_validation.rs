use std::collections::{BTreeSet, HashSet};

use serde_json::{Value, json};
use wisp_protocol::{
    commands::{
        self, AgentMode, ApprovalScope, CodemodePresentation, CodemodeSetting, McpToolExposure,
        ModelConfiguration, OpenAICompatibleSettingsInput, PermissionMode, QueueKind, QueueMode,
        RetrySettingsInput, SessionTreeView, TuiImageProtocol, UserSettingKey, UserSettingsUpdate,
        WispTypedClientRpcCommands,
    },
    events::{self, McpHeaderFrom, McpServerLaunch, WispCurrentLiveEventOutput},
    handshake_request::{self, RpcHandshakeRequest},
    handshake_response::{self, RpcHandshakeResponse},
};

fn schema(raw: &str) -> (Value, jsonschema::Validator) {
    let value: Value = serde_json::from_str(raw).expect("schema must be valid JSON");
    let validator =
        jsonschema::draft202012::new(&value).expect("schema must be valid Draft 2020-12");
    (value, validator)
}

#[test]
fn canonical_fixtures_and_builders_pass_draft_2020_12_schema_validation() {
    let (_req_schema, req_validator) = schema(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/live-rpc/client-handshake.schema.json"
    )));
    let request = RpcHandshakeRequest::current("wisp-rust-tui", "0.17.2")
        .unwrap()
        .into_value()
        .unwrap();
    assert!(req_validator.is_valid(&request));

    let (_resp_schema, resp_validator) = schema(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/live-rpc/server-handshake.schema.json"
    )));
    let accepted = serde_json::from_slice::<RpcHandshakeResponse>(include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fuzz/seeds/server_wire/valid/handshake-accepted.json"
    )))
    .unwrap();
    let rejected = serde_json::from_slice::<RpcHandshakeResponse>(include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fuzz/seeds/server_wire/valid/handshake-rejected.json"
    )))
    .unwrap();
    assert!(resp_validator.is_valid(&accepted.into_value().unwrap()));
    assert!(resp_validator.is_valid(&rejected.into_value().unwrap()));

    let (cmd_schema, cmd_validator) = schema(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/live-rpc/commands.schema.json"
    )));
    for (name, fixture) in cmd_schema["x-wisp-conformance-fixtures"]
        .as_object()
        .unwrap()
    {
        assert!(
            cmd_validator.is_valid(fixture),
            "command fixture {name} failed Draft 2020-12"
        );
    }

    let (ev_schema, ev_validator) = schema(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/live-rpc/events.schema.json"
    )));
    for (name, fixture) in ev_schema["x-wisp-conformance-fixtures"]
        .as_object()
        .unwrap()
    {
        assert!(
            ev_validator.is_valid(fixture),
            "event fixture {name} failed Draft 2020-12"
        );
    }

    let launch = McpServerLaunch {
        command: Some("npx".into()),
        args: vec!["-y".into(), "server".into()],
        url: None,
        env_names: vec!["TOKEN".into()],
        env_from: vec!["HOME_DIR".into()],
        header_names: vec![],
        headers_from: vec![McpHeaderFrom {
            header: "Authorization".into(),
            variable: "API_TOKEN".into(),
            scheme: Some("Bearer".into()),
        }],
    };
    let stored_image = json!({
        "media_type": "image/png",
        "sha256": "a".repeat(64),
        "byte_size": 4,
        "width": 1,
        "height": 1,
    });
    let images = vec![json!("aGk="), stored_image];

    let full_session_id = "a".repeat(32);
    let built_commands = [
        WispTypedClientRpcCommands::permissions("p1", None).unwrap(),
        WispTypedClientRpcCommands::permissions("p2", Some(PermissionMode::Auto)).unwrap(),
        WispTypedClientRpcCommands::revoke_command_rule("r1", "cargo test").unwrap(),
        WispTypedClientRpcCommands::codemode("c1", None).unwrap(),
        WispTypedClientRpcCommands::codemode("c2", Some(CodemodeSetting::Automatic)).unwrap(),
        WispTypedClientRpcCommands::codemode_presentation(
            "c3",
            CodemodeSetting::Always,
            CodemodePresentation::CodemodeOnly,
        )
        .unwrap(),
        WispTypedClientRpcCommands::subagents("s1", None).unwrap(),
        WispTypedClientRpcCommands::subagents("s2", Some(true)).unwrap(),
        WispTypedClientRpcCommands::subagent_model("s3", Some("model-a")).unwrap(),
        WispTypedClientRpcCommands::subagent_model("s4", None).unwrap(),
        WispTypedClientRpcCommands::configure_mode("cfg1", AgentMode::Plan).unwrap(),
        WispTypedClientRpcCommands::configure_search("cfg2", true).unwrap(),
        WispTypedClientRpcCommands::configure_auto_compaction("cfg3", false).unwrap(),
        WispTypedClientRpcCommands::configure_model(
            "cfg4",
            &ModelConfiguration {
                provider: Some("anthropic".into()),
                model: Some("claude".into()),
                clear_effort: true,
                persist_model_selection: true,
                ..Default::default()
            },
        )
        .unwrap(),
        WispTypedClientRpcCommands::get_commands("cmd1").unwrap(),
        WispTypedClientRpcCommands::get_git_diff("gd1").unwrap(),
        WispTypedClientRpcCommands::get_project_files("pf1").unwrap(),
        WispTypedClientRpcCommands::get_project_directory("pf2", "src").unwrap(),
        WispTypedClientRpcCommands::get_project_file_index("pf3").unwrap(),
        WispTypedClientRpcCommands::reload("rel1").unwrap(),
        WispTypedClientRpcCommands::get_state("st1").unwrap(),
        WispTypedClientRpcCommands::get_model_catalog("mc1").unwrap(),
        WispTypedClientRpcCommands::get_connection_catalog("cc1").unwrap(),
        WispTypedClientRpcCommands::store_api_key("ak1", "openai", "secret").unwrap(),
        WispTypedClientRpcCommands::disconnect_provider("dp1", "openai").unwrap(),
        WispTypedClientRpcCommands::begin_device_code("dc1", "openai-codex").unwrap(),
        WispTypedClientRpcCommands::prompt("pr1", "hello").unwrap(),
        WispTypedClientRpcCommands::prompt_with_attachments(
            "pr2",
            "",
            &images,
            Some(&full_session_id),
        )
        .unwrap(),
        WispTypedClientRpcCommands::init("in1").unwrap(),
        WispTypedClientRpcCommands::steer_with_images("st2", "adjust", &images).unwrap(),
        WispTypedClientRpcCommands::follow_up_with_images("fu1", "next", &images).unwrap(),
        WispTypedClientRpcCommands::approval(
            "ap1",
            "call-1",
            true,
            None,
            Some(ApprovalScope::CommandPrefixProject),
        )
        .unwrap(),
        WispTypedClientRpcCommands::approval("ap2", "call-2", false, Some("no"), None).unwrap(),
        WispTypedClientRpcCommands::get_session_stats("ss1").unwrap(),
        WispTypedClientRpcCommands::get_skills("sk1").unwrap(),
        WispTypedClientRpcCommands::get_mcp_status("ms1").unwrap(),
        WispTypedClientRpcCommands::add_mcp_server(
            "am1",
            "srv",
            &launch,
            &[("TOKEN".into(), "val".into())],
            &[],
            true,
        )
        .unwrap(),
        WispTypedClientRpcCommands::remove_mcp_server("rm1", "srv").unwrap(),
        WispTypedClientRpcCommands::set_mcp_server_enabled("en1", "srv", true, Some(&launch))
            .unwrap(),
        WispTypedClientRpcCommands::mark_mcp_tools_read_only(
            "ro1",
            "srv",
            &["mcp__srv__read".into()],
        )
        .unwrap(),
        WispTypedClientRpcCommands::login_mcp_server("li1", "srv").unwrap(),
        WispTypedClientRpcCommands::logout_mcp_server("lo1", "srv").unwrap(),
        WispTypedClientRpcCommands::reconnect_mcp("rc1").unwrap(),
        WispTypedClientRpcCommands::preview_mcp_snippet("pv1", "{}").unwrap(),
        WispTypedClientRpcCommands::compact("cp1", Some("focus")).unwrap(),
        WispTypedClientRpcCommands::get_sessions("gs1").unwrap(),
        WispTypedClientRpcCommands::search_saved_sessions("gs2", "find", Some("cur")).unwrap(),
        WispTypedClientRpcCommands::new_session("ns1").unwrap(),
        WispTypedClientRpcCommands::select_session("sl1", "sess-1").unwrap(),
        WispTypedClientRpcCommands::get_messages("gm1", Some("sess-1")).unwrap(),
        WispTypedClientRpcCommands::get_message_snapshot("gm2", None, "e1").unwrap(),
        WispTypedClientRpcCommands::get_messages_older("gm3", None, "e1").unwrap(),
        WispTypedClientRpcCommands::get_messages_hydration_older("gm4", Some("s1"), "e1").unwrap(),
        WispTypedClientRpcCommands::get_messages_newer("gm5", None, "e1").unwrap(),
        WispTypedClientRpcCommands::get_message_detail("gm6", None, "e1").unwrap(),
        WispTypedClientRpcCommands::set_session_name("sn1", "Title").unwrap(),
        WispTypedClientRpcCommands::change_directory("cd1", "src").unwrap(),
        WispTypedClientRpcCommands::clone_session("cl1").unwrap(),
        WispTypedClientRpcCommands::fork_session_at_leaf("fk1", "e1", Some("e2")).unwrap(),
        WispTypedClientRpcCommands::session_tree_page("tr1", Some("e1"), SessionTreeView::Prompts)
            .unwrap(),
        WispTypedClientRpcCommands::navigate_session_tree("nv1", "e1").unwrap(),
        WispTypedClientRpcCommands::unrevert_session_tree("ur1").unwrap(),
        WispTypedClientRpcCommands::cancel("ca1", "pr1").unwrap(),
        WispTypedClientRpcCommands::background_tool_call("bg1", "c1").unwrap(),
        WispTypedClientRpcCommands::cancel_process("cp2", "p1").unwrap(),
        WispTypedClientRpcCommands::get_processes("gp1").unwrap(),
        WispTypedClientRpcCommands::get_process_output("po1", "p1").unwrap(),
        WispTypedClientRpcCommands::get_queue_state("qs1").unwrap(),
        WispTypedClientRpcCommands::guarded_pop_queue("qp1", QueueKind::Steering, "tok").unwrap(),
        WispTypedClientRpcCommands::set_queue_mode("qm1", QueueKind::FollowUp, QueueMode::All, "t")
            .unwrap(),
        WispTypedClientRpcCommands::clear_queue("qc1", None, "tok").unwrap(),
        WispTypedClientRpcCommands::pop_queue("qp2", QueueKind::FollowUp).unwrap(),
        WispTypedClientRpcCommands::trust("tr2", "req1", true, None, Some(false)).unwrap(),
        WispTypedClientRpcCommands::shutdown("sd1").unwrap(),
        WispTypedClientRpcCommands::run_shell("rs1", "git status").unwrap(),
        WispTypedClientRpcCommands::check_update("cu1").unwrap(),
        WispTypedClientRpcCommands::install_update("iu1", Some("0.2.0")).unwrap(),
        WispTypedClientRpcCommands::get_settings("gs3").unwrap(),
        WispTypedClientRpcCommands::update_settings(
            "us1",
            &UserSettingsUpdate {
                provider: Some("openai".into()),
                protected_paths: Some(vec![]),
                retry: Some(RetrySettingsInput {
                    max_retries: Some(3),
                    base_delay_seconds: Some(0.5),
                    max_delay_seconds: Some(10.0),
                }),
                mcp_tool_exposure: Some(McpToolExposure::OnDemand),
                openai_compatible: Some(OpenAICompatibleSettingsInput {
                    provider_name: "local-llm".into(),
                    base_url: "http://127.0.0.1:8080/v1".into(),
                    default_model: "qwen".into(),
                    requires_api_key: false,
                    ca_bundle: None,
                }),
                tui_images: Some(TuiImageProtocol::Kitty),
                tui_keybindings: Some(std::collections::HashMap::new()),
                clear: vec![UserSettingKey::Effort],
                ..Default::default()
            },
        )
        .unwrap(),
    ];

    for built in built_commands {
        let value = built.into_value().unwrap();
        assert!(
            cmd_validator.is_valid(&value),
            "built command failed Draft 2020-12: {value}"
        );
    }
}

#[test]
fn strict_byte_decoder_handles_non_first_type_and_omitted_defaults() {
    let event_non_first =
        br#"{"delta":"hi","turn":1,"timestamp":"2026-01-02T03:04:05Z","type":"message.delta"}"#;
    let decoded_event =
        serde_json::from_slice::<WispCurrentLiveEventOutput>(event_non_first).unwrap();
    assert_eq!(decoded_event.event_type_str(), "message.delta");
    let serialized = serde_json::to_value(&decoded_event).unwrap();
    assert_eq!(serialized["role"], "assistant");
    assert_eq!(serialized["content_index"], 0);
    assert_eq!(serialized["content_kind"], "text");

    let event_first =
        br#"{"type":"message.delta","timestamp":"2026-01-02T03:04:05Z","turn":1,"delta":"hi"}"#;
    let decoded_fast = serde_json::from_slice::<WispCurrentLiveEventOutput>(event_first).unwrap();
    assert_eq!(serde_json::to_value(&decoded_fast).unwrap(), serialized);

    let stats_bytes = br#"{"type":"session.stats","timestamp":"2026-01-02T03:04:05Z","command_id":"s1","stats":{"entry_count":0,"active_message_count":0,"compaction_count":0,"usage_record_count":0,"usage":{"input_tokens":0,"output_tokens":0,"total_tokens":0},"context":{"estimate":{"system_tokens":0,"message_tokens":0,"tool_schema_tokens":0,"total_tokens":0},"effective_tokens":0,"reserve_tokens":0},"cost":{}}}"#;
    let stats_event = serde_json::from_slice::<WispCurrentLiveEventOutput>(stats_bytes).unwrap();
    let stats = stats_event.session_stats("s1").unwrap();
    assert_eq!(stats.cost.known_usd, "0");
    assert_eq!(stats.branch.siblings, 0);
    assert_eq!(stats.branch.branches, 0);

    let cmd_non_first = br#"{"prompt":"hello","id":"p1","type":"prompt"}"#;
    let cmd = serde_json::from_slice::<WispTypedClientRpcCommands>(cmd_non_first).unwrap();
    assert_eq!(cmd.to_value().unwrap()["type"], "prompt");

    let hs_non_first = br#"{"capabilities":[],"limits":{"max_client_frame_bytes":1024,"max_server_frame_bytes":2048},"backend_package_version":"0.17.2","type":"rpc.handshake.accepted"}"#;
    let hs = serde_json::from_slice::<RpcHandshakeResponse>(hs_non_first).unwrap();
    assert_eq!(hs.backend_package_version(), "0.17.2");
    assert_eq!(hs.accepted_contract(), Some((1024, 2048)));
}

#[test]
fn strict_byte_decoder_rejects_nested_and_top_level_duplicates() {
    let top_dup_first = br#"{"type":"prompt","type":"prompt","id":"p1","prompt":"hi"}"#;
    assert!(serde_json::from_slice::<WispTypedClientRpcCommands>(top_dup_first).is_err());

    let top_dup_non_first = br#"{"id":"p1","type":"prompt","type":"prompt","prompt":"hi"}"#;
    assert!(serde_json::from_slice::<WispTypedClientRpcCommands>(top_dup_non_first).is_err());

    let nested_map_dup_fast = br#"{"type":"tool.call","timestamp":"2026-01-02T03:04:05Z","call_id":"c1","name":"bash","arguments":{"cmd":"ls","cmd":"pwd"}}"#;
    assert!(serde_json::from_slice::<WispCurrentLiveEventOutput>(nested_map_dup_fast).is_err());

    let nested_map_dup_slow = br#"{"arguments":{"cmd":"ls","cmd":"pwd"},"call_id":"c1","name":"bash","timestamp":"2026-01-02T03:04:05Z","type":"tool.call"}"#;
    assert!(serde_json::from_slice::<WispCurrentLiveEventOutput>(nested_map_dup_slow).is_err());

    let nested_hashmap_dup = br#"{"type":"add_mcp_server","id":"m1","name":"srv","args":[],"env":{"K":"1","K":"2"},"env_from":[],"headers":{},"headers_from":{},"replace":false}"#;
    assert!(serde_json::from_slice::<WispTypedClientRpcCommands>(nested_hashmap_dup).is_err());

    let untagged_item_dup = br#"{"type":"prompt","id":"p1","prompt":"hi","images":[{"media_type":"image/png","media_type":"image/png","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","byte_size":4,"width":1,"height":1}]}"#;
    assert!(serde_json::from_slice::<WispTypedClientRpcCommands>(untagged_item_dup).is_err());

    let empty_obj = br#"{}"#;
    assert!(serde_json::from_slice::<WispCurrentLiveEventOutput>(empty_obj).is_err());
    let non_string_type = br#"{"type":123}"#;
    assert!(serde_json::from_slice::<WispCurrentLiveEventOutput>(non_string_type).is_err());
}

#[test]
fn strict_decoder_rejects_escaped_duplicates_across_key_set_promotion() {
    for count in [27, 32, 33, 64] {
        let fields = (0..count)
            .map(|i| format!(r#""k{i}":{i}"#))
            .collect::<Vec<_>>()
            .join(",");
        let event = |extra: &str| {
            format!(
                r#"{{"type":"tool.call","timestamp":"2026-01-02T03:04:05Z","call_id":"c1","name":"bash","arguments":{{{fields}{extra}}}}}"#
            )
        };
        serde_json::from_str::<WispCurrentLiveEventOutput>(&event("")).unwrap();
        let duplicate = event(r#","k\u0030":0"#);
        let error = serde_json::from_str::<WispCurrentLiveEventOutput>(&duplicate).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("duplicate JSON object field: k0"),
            "{error}"
        );
    }
}

fn assert_rejected_by_schema_and_rust<T: serde::de::DeserializeOwned>(
    label: &str,
    validator: &jsonschema::Validator,
    value: Value,
    from_value: impl Fn(Value) -> Result<T, wisp_protocol::ProtocolDecodeError>,
) {
    assert!(
        !validator.is_valid(&value),
        "{label}: expected Draft 2020-12 schema rejection for {value}"
    );
    let raw = serde_json::to_vec(&value).expect("serialize test payload");
    assert!(
        serde_json::from_slice::<T>(&raw).is_err(),
        "{label}: expected serde_json::from_slice rejection for {value}"
    );
    assert!(
        from_value(value.clone()).is_err(),
        "{label}: expected deserialize(Value) rejection for {value}"
    );
}

#[test]
fn positional_array_structs_are_rejected_across_all_decoders() {
    let (_, req_validator) = schema(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/live-rpc/client-handshake.schema.json"
    )));
    let (_, resp_validator) = schema(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/live-rpc/server-handshake.schema.json"
    )));
    let (_, cmd_validator) = schema(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/live-rpc/commands.schema.json"
    )));
    let (_, ev_validator) = schema(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/live-rpc/events.schema.json"
    )));

    assert_rejected_by_schema_and_rust(
        "top-level handshake request tuple",
        &req_validator,
        json!(["wisp-rust-tui", "0.17.2", [], [], "rpc.handshake.request"]),
        handshake_request::deserialize,
    );

    assert_rejected_by_schema_and_rust(
        "nested handshake response limits tuple",
        &resp_validator,
        json!({
            "type": "rpc.handshake.accepted",
            "backend_package_version": "0.17.2",
            "capabilities": [],
            "limits": [1024, 2048],
        }),
        handshake_response::deserialize,
    );

    assert_rejected_by_schema_and_rust(
        "untagged enum ImagePart tuple",
        &cmd_validator,
        json!({
            "type": "prompt",
            "prompt": "hi",
            "images": [[
                4,
                1,
                "image/png",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                1
            ]],
        }),
        commands::deserialize,
    );

    let budget_tuple = json!([
        "fully_estimated",
        null,
        0,
        null,
        [0, 0, "chars_div_4_v1", 0, 0],
        false,
        null,
        0,
        null
    ]);
    assert_rejected_by_schema_and_rust(
        "nested event budget tuple (type first)",
        &ev_validator,
        json!({
            "type": "context.estimated",
            "timestamp": "2026-01-02T03:04:05Z",
            "turn": 1,
            "provider": "x",
            "budget": budget_tuple,
        }),
        events::deserialize,
    );
    assert_rejected_by_schema_and_rust(
        "nested event budget tuple (type non-first)",
        &ev_validator,
        json!({
            "turn": 1,
            "provider": "x",
            "budget": budget_tuple,
            "timestamp": "2026-01-02T03:04:05Z",
            "type": "context.estimated",
        }),
        events::deserialize,
    );
}

#[test]
fn command_non_nullable_nulls_and_empty_arrays_are_rejected() {
    let (_, cmd_validator) = schema(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/live-rpc/commands.schema.json"
    )));

    let invalid_cases = [
        (
            "prompt id null",
            json!({"type": "prompt", "prompt": "hi", "id": null}),
        ),
        (
            "approval scope null when denied",
            json!({"type": "approval", "call_id": "c1", "approved": false, "scope": null}),
        ),
        (
            "configure effort null when clear_effort",
            json!({"type": "configure", "clear_effort": true, "effort": null}),
        ),
        (
            "get_messages after_entry_id null with before_entry_id",
            json!({"type": "get_messages", "limit": 10, "before_entry_id": "e1", "after_entry_id": null}),
        ),
        (
            "get_project_files directory null when progressive",
            json!({"type": "get_project_files", "progressive": true, "directory": null}),
        ),
        (
            "prompt empty images",
            json!({"type": "prompt", "prompt": "hi", "images": []}),
        ),
        (
            "steer empty images",
            json!({"type": "steer", "content": "steer", "images": []}),
        ),
        (
            "follow_up empty images",
            json!({"type": "follow_up", "content": "follow", "images": []}),
        ),
        (
            "stream without a cursor",
            json!({"type":"get_messages","session_id":"s","limit":500,"stream_older":true,"complete_structure":true}),
        ),
        (
            "stream without a session",
            json!({"type":"get_messages","before_entry_id":"e","limit":500,"stream_older":true,"complete_structure":true}),
        ),
        (
            "stream without full structure",
            json!({"type":"get_messages","session_id":"s","before_entry_id":"e","limit":500,"stream_older":true,"complete_structure":false}),
        ),
        (
            "get_messages empty entry_ids",
            json!({"type": "get_messages", "limit": 10, "entry_ids": []}),
        ),
        (
            "get_messages empty entry_ids with before_entry_id",
            json!({"type": "get_messages", "limit": 10, "entry_ids": [], "before_entry_id": "e1"}),
        ),
    ];

    for (label, payload) in invalid_cases {
        assert_rejected_by_schema_and_rust(label, &cmd_validator, payload, commands::deserialize);
    }

    let nullable_clear = json!({"type": "set_subagent_model", "model": null});
    assert!(cmd_validator.is_valid(&nullable_clear));
    let raw = serde_json::to_vec(&nullable_clear).unwrap();
    assert!(serde_json::from_slice::<WispTypedClientRpcCommands>(&raw).is_ok());
    assert!(commands::deserialize(nullable_clear).is_ok());
}

#[test]
fn event_const_and_float_bounds_are_enforced() {
    let (ev_schema, ev_validator) = schema(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/live-rpc/events.schema.json"
    )));
    let fixtures = ev_schema["x-wisp-conformance-fixtures"]
        .as_object()
        .unwrap();

    let mut invalid_events = Vec::new();

    let mut msg_completed = fixtures["message.completed"].clone();
    msg_completed["cost"] = json!({
        "schema_version": 1,
        "currency": "EUR",
        "estimated_usd": null,
        "billable": null,
        "rates": null,
        "web_searches": null,
        "unavailable_reason": "unpriced",
    });
    invalid_events.push(("UsageCost.currency", msg_completed.clone()));

    let mut bad_cost_ver = fixtures["message.completed"].clone();
    bad_cost_ver["cost"] = json!({
        "schema_version": 2,
        "currency": "USD",
        "estimated_usd": null,
        "billable": null,
        "rates": null,
        "web_searches": null,
        "unavailable_reason": "unpriced",
    });
    invalid_events.push(("UsageCost.schema_version", bad_cost_ver));

    let mut bad_stats_currency = fixtures["session.stats"].clone();
    bad_stats_currency["stats"]["cost"]["currency"] = json!("EUR");
    invalid_events.push(("SessionCostSummary.currency", bad_stats_currency));

    let mut bad_reviewed = fixtures["tool.approval.reviewed"].clone();
    bad_reviewed["rule_id"] = json!("other_rule");
    invalid_events.push(("ToolApprovalReviewed.rule_id", bad_reviewed));

    let mut bad_resolved = fixtures["tool.approval.resolved"].clone();
    bad_resolved["source"] = json!("manual");
    invalid_events.push(("ToolApprovalResolved.source", bad_resolved));

    let mut bad_budget_pct = fixtures["context.estimated"].clone();
    bad_budget_pct["budget"]["estimated_percent"] = json!(-0.1);
    invalid_events.push(("ContextBudget.estimated_percent", bad_budget_pct));

    let mut bad_pressure = fixtures["context.pressure"].clone();
    bad_pressure["pressure_ratio"] = json!(-1.5);
    invalid_events.push(("ContextPressure.pressure_ratio", bad_pressure));

    let mut bad_retry = fixtures["provider.retrying"].clone();
    bad_retry["delay_seconds"] = json!(-0.01);
    invalid_events.push(("ProviderRetrying.delay_seconds", bad_retry));

    for (label, payload) in invalid_events {
        assert_rejected_by_schema_and_rust(label, &ev_validator, payload, events::deserialize);
    }

    let mut resolved_auto = fixtures["tool.approval.resolved"].clone();
    resolved_auto["source"] = json!("auto");
    assert!(ev_validator.is_valid(&resolved_auto));
    let raw = serde_json::to_vec(&resolved_auto).unwrap();
    assert!(serde_json::from_slice::<WispCurrentLiveEventOutput>(&raw).is_ok());
    assert!(events::deserialize(resolved_auto).is_ok());
}

fn schema_allows_null(schema: &Value) -> bool {
    let Some(obj) = schema.as_object() else {
        return false;
    };
    match obj.get("type") {
        Some(Value::String(t)) if t == "null" => return true,
        Some(Value::Array(types)) if types.iter().any(|t| t.as_str() == Some("null")) => {
            return true;
        }
        _ => {}
    }
    ["anyOf", "oneOf"].iter().any(|key| {
        obj.get(*key)
            .and_then(Value::as_array)
            .is_some_and(|branches| {
                branches
                    .iter()
                    .any(|branch| branch.get("type").and_then(Value::as_str) == Some("null"))
            })
    })
}

fn schema_has_non_empty_array(schema: &Value) -> bool {
    let direct = |node: &Value| {
        node.get("type").and_then(Value::as_str) == Some("array")
            && node
                .get("minItems")
                .and_then(Value::as_u64)
                .is_some_and(|min| min >= 1)
    };
    direct(schema)
        || ["anyOf", "oneOf"].iter().any(|key| {
            schema
                .get(*key)
                .and_then(Value::as_array)
                .is_some_and(|branches| branches.iter().any(direct))
        })
}

fn collect_audited_constraints(fname: &str, node: &Value, path: &str, out: &mut BTreeSet<String>) {
    match node {
        Value::Object(map) => {
            if let Some(const_val) = map.get("const") {
                if !path.ends_with(".type") {
                    out.insert(format!(
                        "{fname}:{path}:const={}",
                        serde_json::to_string(const_val).unwrap()
                    ));
                }
            }
            if map.get("type").and_then(Value::as_str) == Some("number") {
                for kw in ["minimum", "maximum"] {
                    if let Some(v) = map.get(kw) {
                        out.insert(format!("{fname}:{path}:number.{kw}={v}"));
                    }
                }
            }
            if map.get("type").and_then(Value::as_str) == Some("array") {
                for kw in ["minItems", "maxItems", "uniqueItems"] {
                    if let Some(v) = map.get(kw) {
                        out.insert(format!(
                            "{fname}:{path}:array.{kw}={}",
                            serde_json::to_string(v).unwrap()
                        ));
                    }
                }
            }
            if map.get("type").and_then(Value::as_str) == Some("integer") {
                if let Some(v) = map.get("maximum") {
                    out.insert(format!("{fname}:{path}:integer.maximum={v}"));
                }
                if let Some(v) = map.get("minimum") {
                    if v.as_i64().is_some_and(|n| n > 1) {
                        out.insert(format!("{fname}:{path}:integer.minimum={v}"));
                    }
                }
            }
            if let Some(all_of) = map.get("allOf").and_then(Value::as_array) {
                out.insert(format!("{fname}:{path}:allOf={}", all_of.len()));
            }
            if let Some(invariants) = map
                .get("x-wisp-cross-field-invariants")
                .and_then(Value::as_array)
            {
                out.insert(format!(
                    "{fname}:{path}:x-wisp-cross-field-invariants={}",
                    invariants.len()
                ));
            }
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for key in keys {
                collect_audited_constraints(fname, &map[key], &format!("{path}.{key}"), out);
            }
        }
        Value::Array(items) => {
            for (idx, item) in items.iter().enumerate() {
                collect_audited_constraints(fname, item, &format!("{path}[{idx}]"), out);
            }
        }
        _ => {}
    }
}

#[test]
fn schema_constraints_stay_in_parity_with_rust_validators() {
    let (cmd_schema, cmd_validator) = schema(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/live-rpc/commands.schema.json"
    )));
    let mapping = cmd_schema["discriminator"]["mapping"].as_object().unwrap();
    let fixtures = cmd_schema["x-wisp-conformance-fixtures"]
        .as_object()
        .unwrap();

    for (cmd_tag, fixture) in fixtures {
        let def_name = mapping[cmd_tag]
            .as_str()
            .and_then(|s| s.strip_prefix("#/$defs/"))
            .unwrap();
        let def_obj = cmd_schema["$defs"][def_name].as_object().unwrap();
        let required: HashSet<&str> = def_obj
            .get("required")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let props = def_obj["properties"].as_object().unwrap();

        for (prop_name, prop_schema) in props {
            if required.contains(prop_name.as_str()) {
                continue;
            }
            if !schema_allows_null(prop_schema) {
                let mut mutated = fixture.clone();
                mutated[prop_name] = Value::Null;
                assert_rejected_by_schema_and_rust(
                    &format!("{def_name}.{prop_name}=null"),
                    &cmd_validator,
                    mutated,
                    commands::deserialize,
                );
            }
            if schema_has_non_empty_array(prop_schema) {
                let mut mutated = fixture.clone();
                mutated[prop_name] = json!([]);
                assert_rejected_by_schema_and_rust(
                    &format!("{def_name}.{prop_name}=[]"),
                    &cmd_validator,
                    mutated,
                    commands::deserialize,
                );
            }
        }
    }

    let schemas = [
        (
            "client-handshake.schema.json",
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../schemas/live-rpc/client-handshake.schema.json"
            )),
        ),
        (
            "server-handshake.schema.json",
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../schemas/live-rpc/server-handshake.schema.json"
            )),
        ),
        (
            "commands.schema.json",
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../schemas/live-rpc/commands.schema.json"
            )),
        ),
        (
            "events.schema.json",
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../schemas/live-rpc/events.schema.json"
            )),
        ),
    ];

    let mut observed = BTreeSet::new();
    for (fname, raw) in schemas {
        let value: Value = serde_json::from_str(raw).unwrap();
        collect_audited_constraints(fname, &value, "$", &mut observed);
    }

    let expected: BTreeSet<String> = [
        "client-handshake.schema.json:$.properties.required_capabilities:array.maxItems=128",
        "client-handshake.schema.json:$.properties.required_capabilities:array.uniqueItems=true",
        "client-handshake.schema.json:$.properties.supported_capabilities:array.maxItems=128",
        "client-handshake.schema.json:$.properties.supported_capabilities:array.uniqueItems=true",
        "client-handshake.schema.json:$:x-wisp-cross-field-invariants=1",
        "commands.schema.json:$.$defs.ApprovalCommand.allOf[0].if.properties.approved:const=false",
        "commands.schema.json:$.$defs.ApprovalCommand:allOf=1",
        "commands.schema.json:$.$defs.ConfigureCommand.allOf[0].if.properties.persist_model_selection:const=true",
        "commands.schema.json:$.$defs.ConfigureCommand.allOf[0].then.anyOf[3].properties.clear_effort:const=true",
        "commands.schema.json:$.$defs.ConfigureCommand.allOf[1].anyOf[6].properties.clear_effort:const=true",
        "commands.schema.json:$.$defs.ConfigureCommand.allOf[2].not.properties.clear_effort:const=true",
        "commands.schema.json:$.$defs.ConfigureCommand:allOf=3",
        "commands.schema.json:$.$defs.FollowUpCommand.properties.images.anyOf[0]:array.maxItems=6",
        "commands.schema.json:$.$defs.FollowUpCommand.properties.images.anyOf[0]:array.minItems=1",
        "commands.schema.json:$.$defs.GetMessagesCommand.allOf[1].if.properties.stream_older:const=true",
        "commands.schema.json:$.$defs.GetMessagesCommand.allOf[1].then.properties.complete_structure:const=true",
        "commands.schema.json:$.$defs.GetMessagesCommand.allOf[3].if.properties.full_content:const=true",
        "commands.schema.json:$.$defs.GetMessagesCommand.properties.entry_ids.anyOf[0]:array.maxItems=16",
        "commands.schema.json:$.$defs.GetMessagesCommand.properties.entry_ids.anyOf[0]:array.minItems=1",
        "commands.schema.json:$.$defs.GetMessagesCommand.properties.entry_ids.anyOf[0]:array.uniqueItems=true",
        "commands.schema.json:$.$defs.GetMessagesCommand.properties.limit:integer.maximum=500",
        "commands.schema.json:$.$defs.GetMessagesCommand:allOf=4",
        "commands.schema.json:$.$defs.GetProjectFilesCommand.allOf[0].if.properties.progressive:const=true",
        "commands.schema.json:$.$defs.GetProjectFilesCommand:allOf=1",
        "commands.schema.json:$.$defs.GetSessionTreeCommand.properties.limit:integer.maximum=500",
        "commands.schema.json:$.$defs.GetSessionsCommand.properties.limit:integer.maximum=200",
        "commands.schema.json:$.$defs.MarkMcpToolsReadOnlyCommand.properties.tool_names:array.maxItems=256",
        "commands.schema.json:$.$defs.MarkMcpToolsReadOnlyCommand.properties.tool_names:array.minItems=1",
        "commands.schema.json:$.$defs.PromptCommand.properties.images.anyOf[0]:array.maxItems=6",
        "commands.schema.json:$.$defs.PromptCommand.properties.images.anyOf[0]:array.minItems=1",
        "commands.schema.json:$.$defs.RpcRetrySettingsInput.properties.base_delay_seconds.anyOf[0]:number.maximum=300",
        "commands.schema.json:$.$defs.RpcRetrySettingsInput.properties.max_delay_seconds.anyOf[0]:number.maximum=300",
        "commands.schema.json:$.$defs.RpcRetrySettingsInput.properties.max_retries.anyOf[0]:integer.maximum=10",
        "commands.schema.json:$.$defs.RpcRetrySettingsInput:allOf=1",
        "commands.schema.json:$.$defs.RunShellCommand.properties.timeout.anyOf[0]:integer.maximum=3600",
        "commands.schema.json:$.$defs.SteerCommand.properties.images.anyOf[0]:array.maxItems=6",
        "commands.schema.json:$.$defs.SteerCommand.properties.images.anyOf[0]:array.minItems=1",
        "commands.schema.json:$.$defs.UpdateSettingsCommand.properties.clear.anyOf[0]:array.maxItems=18",
        "commands.schema.json:$.$defs.UpdateSettingsCommand.properties.clear.anyOf[0]:array.minItems=1",
        "commands.schema.json:$.$defs.UpdateSettingsCommand.properties.clear.anyOf[0]:array.uniqueItems=true",
        "commands.schema.json:$.$defs.UpdateSettingsCommand.properties.protected_paths.anyOf[0]:array.maxItems=256",
        "commands.schema.json:$.$defs.UpdateSettingsCommand:allOf=1",
        "events.schema.json:$.$defs.CompactionCompleted.allOf[0].else.properties.will_retry:const=false",
        "events.schema.json:$.$defs.CompactionCompleted.allOf[0].if.properties.reason:const=\"overflow\"",
        "events.schema.json:$.$defs.CompactionCompleted.allOf[0].then.else.properties.will_retry:const=false",
        "events.schema.json:$.$defs.CompactionCompleted.allOf[0].then.if.properties.outcome:const=\"completed\"",
        "events.schema.json:$.$defs.CompactionCompleted.allOf[0].then.then.if.properties.will_retry:const=false",
        "events.schema.json:$.$defs.CompactionCompleted:allOf=1",
        "events.schema.json:$.$defs.CompactionStarted.allOf[0].if.properties.reason:const=\"manual\"",
        "events.schema.json:$.$defs.CompactionStarted:allOf=1",
        "events.schema.json:$.$defs.ContextBudget.allOf[0].not.properties.accounting_method:const=\"fully_estimated\"",
        "events.schema.json:$.$defs.ContextBudget.allOf[0].not.properties.observed_is_current:const=true",
        "events.schema.json:$.$defs.ContextBudget.properties.estimated_percent.anyOf[0]:number.minimum=0",
        "events.schema.json:$.$defs.ContextBudget:allOf=1",
        "events.schema.json:$.$defs.ContextPressure.properties.pressure_ratio:number.minimum=0",
        "events.schema.json:$.$defs.EditLocation.properties.new_line:integer.maximum=9223372036854775807",
        "events.schema.json:$.$defs.EditLocation.properties.old_line:integer.maximum=9223372036854775807",
        "events.schema.json:$.$defs.ProjectFilesInvalidated.properties.generation:integer.maximum=9007199254740991",
        "events.schema.json:$.$defs.ProviderRetrying.properties.delay_seconds:number.minimum=0",
        "events.schema.json:$.$defs.QueueItemsRemoved.allOf[0].if.properties.operation:const=\"pop\"",
        "events.schema.json:$.$defs.QueueItemsRemoved.allOf[1].if.properties.kind:const=\"steering\"",
        "events.schema.json:$.$defs.QueueItemsRemoved.allOf[2].if.properties.kind:const=\"follow_up\"",
        "events.schema.json:$.$defs.QueueItemsRemoved:allOf=3",
        "events.schema.json:$.$defs.RpcCommandDescriptor:x-wisp-cross-field-invariants=1",
        "events.schema.json:$.$defs.RpcConnectionCatalogSnapshot.properties.providers:array.maxItems=32",
        "events.schema.json:$.$defs.RpcConnectionProviderSnapshot.properties.methods:array.maxItems=8",
        "events.schema.json:$.$defs.RpcConnectionProviderSnapshot.properties.methods:array.minItems=1",
        "events.schema.json:$.$defs.RpcDeviceCodeProgressReported.properties.attempt:integer.maximum=10000",
        "events.schema.json:$.$defs.RpcGitDiffFile.properties.edits:array.maxItems=16",
        "events.schema.json:$.$defs.RpcGitDiffReported.properties.files:array.maxItems=256",
        "events.schema.json:$.$defs.RpcGitDiffReported.properties.generation:integer.maximum=9007199254740991",
        "events.schema.json:$.$defs.RpcMcpServerSnapshot.allOf[0].if.properties.status:const=\"unavailable\"",
        "events.schema.json:$.$defs.RpcMcpServerSnapshot:allOf=1",
        "events.schema.json:$.$defs.RpcMessageSnapshot.allOf[0].if.properties.role.not:const=\"tool\"",
        "events.schema.json:$.$defs.RpcMessageSnapshot:allOf=1",
        "events.schema.json:$.$defs.RpcMessageToolResultSnapshot.properties.edit_locations.anyOf[0]:array.maxItems=256",
        "events.schema.json:$.$defs.RpcMessageToolResultSnapshot.properties.nested_calls.anyOf[0]:array.maxItems=200",
        "events.schema.json:$.$defs.RpcMessagesReported.allOf[0].if.properties.truncated:const=false",
        "events.schema.json:$.$defs.RpcMessagesReported:allOf=2",
        "events.schema.json:$.$defs.RpcModelCatalogEntry.properties.effort_levels:array.maxItems=16",
        "events.schema.json:$.$defs.RpcModelCatalogSnapshot.properties.providers:array.maxItems=128",
        "events.schema.json:$.$defs.RpcModelProviderSnapshot.properties.models:array.maxItems=512",
        "events.schema.json:$.$defs.RpcProjectFilesReported.allOf[0].if.properties.in_progress:const=true",
        "events.schema.json:$.$defs.RpcProjectFilesReported.properties.entries:array.maxItems=10000",
        "events.schema.json:$.$defs.RpcProjectFilesReported.properties.generation:integer.maximum=9007199254740991",
        "events.schema.json:$.$defs.RpcProjectFilesReported:allOf=1",
        "events.schema.json:$.$defs.RpcRetrySettingsSnapshot.properties.base_delay_seconds.anyOf[0]:number.maximum=300",
        "events.schema.json:$.$defs.RpcRetrySettingsSnapshot.properties.max_delay_seconds.anyOf[0]:number.maximum=300",
        "events.schema.json:$.$defs.RpcRetrySettingsSnapshot.properties.max_retries.anyOf[0]:integer.maximum=10",
        "events.schema.json:$.$defs.RpcSessionCloned:allOf=1",
        "events.schema.json:$.$defs.RpcSessionCloned:x-wisp-cross-field-invariants=1",
        "events.schema.json:$.$defs.RpcSessionForked:x-wisp-cross-field-invariants=1",
        "events.schema.json:$.$defs.RpcSessionTreeNavigated:x-wisp-cross-field-invariants=1",
        "events.schema.json:$.$defs.RpcSessionTreeNode.allOf[0].if.properties.kind:const=\"message\"",
        "events.schema.json:$.$defs.RpcSessionTreeNode:allOf=1",
        "events.schema.json:$.$defs.RpcSessionTreeReported.allOf[0].then.properties.total_node_count:const=0",
        "events.schema.json:$.$defs.RpcSessionTreeReported.allOf[0].then.properties.truncated:const=false",
        "events.schema.json:$.$defs.RpcSessionTreeReported.allOf[1].if.properties.truncated:const=true",
        "events.schema.json:$.$defs.RpcSessionTreeReported:allOf=2",
        "events.schema.json:$.$defs.RpcSessionTreeReported:x-wisp-cross-field-invariants=3",
        "events.schema.json:$.$defs.RpcSessionTreeUnreverted:x-wisp-cross-field-invariants=1",
        "events.schema.json:$.$defs.RpcSessionsReported:allOf=1",
        "events.schema.json:$.$defs.RpcSettingsReloaded.properties.applied:array.maxItems=32",
        "events.schema.json:$.$defs.RpcSettingsReloaded.properties.overridden:array.maxItems=32",
        "events.schema.json:$.$defs.RpcSettingsReloaded.properties.restart_required:array.maxItems=32",
        "events.schema.json:$.$defs.RpcSettingsReloaded.properties.unchanged:array.maxItems=32",
        "events.schema.json:$.$defs.RpcSettingsSnapshot.properties.applied:array.maxItems=32",
        "events.schema.json:$.$defs.RpcSettingsSnapshot.properties.overrides:array.maxItems=32",
        "events.schema.json:$.$defs.RpcSettingsSnapshot.properties.restart_required:array.maxItems=32",
        "events.schema.json:$.$defs.RpcSettingsSnapshot.properties.user_only_fields:array.maxItems=32",
        "events.schema.json:$.$defs.RpcStartupHistoryPreview.properties.lines:array.maxItems=8",
        "events.schema.json:$.$defs.RpcStartupHistoryPreview.properties.lines:array.minItems=1",
        "events.schema.json:$.$defs.RunSetup.properties.tool_names:array.maxItems=4096",
        "events.schema.json:$.$defs.SessionCostSummary.properties.currency:const=\"USD\"",
        "events.schema.json:$.$defs.ToolApprovalResolved.properties.source.anyOf[0]:const=\"auto\"",
        "events.schema.json:$.$defs.ToolApprovalReviewed.properties.rule_id:const=\"command_review_v1\"",
        "events.schema.json:$.$defs.ToolExecutionEnded.allOf[0].if.properties.is_error:const=false",
        "events.schema.json:$.$defs.ToolExecutionEnded.allOf[0].then.properties.retryable:const=false",
        "events.schema.json:$.$defs.ToolExecutionEnded.allOf[1].then.properties.retryable:const=false",
        "events.schema.json:$.$defs.ToolExecutionEnded.properties.edit_locations:array.maxItems=256",
        "events.schema.json:$.$defs.ToolExecutionEnded.properties.images:array.maxItems=6",
        "events.schema.json:$.$defs.ToolExecutionEnded.properties.model_usage:array.maxItems=512",
        "events.schema.json:$.$defs.ToolExecutionEnded.properties.nested_calls:array.maxItems=200",
        "events.schema.json:$.$defs.ToolExecutionEnded:allOf=2",
        "events.schema.json:$.$defs.ToolResultReady.allOf[0].if.properties.is_error:const=false",
        "events.schema.json:$.$defs.ToolResultReady.allOf[0].then.properties.retryable:const=false",
        "events.schema.json:$.$defs.ToolResultReady.allOf[1].then.properties.retryable:const=false",
        "events.schema.json:$.$defs.ToolResultReady.properties.edit_locations:array.maxItems=256",
        "events.schema.json:$.$defs.ToolResultReady.properties.images:array.maxItems=6",
        "events.schema.json:$.$defs.ToolResultReady.properties.model_usage:array.maxItems=512",
        "events.schema.json:$.$defs.ToolResultReady.properties.nested_calls:array.maxItems=200",
        "events.schema.json:$.$defs.ToolResultReady:allOf=2",
        "events.schema.json:$.$defs.UsageCost.properties.currency:const=\"USD\"",
        "events.schema.json:$.$defs.UsageCost.properties.schema_version:const=1",
        "events.schema.json:$.$defs.UsageCost:allOf=1",
        "server-handshake.schema.json:$.$defs.RpcHandshakeAccepted.properties.capabilities:array.maxItems=128",
        "server-handshake.schema.json:$.$defs.RpcHandshakeAccepted.properties.capabilities:array.uniqueItems=true",
        "server-handshake.schema.json:$.$defs.RpcTransportLimits.properties.max_client_frame_bytes:integer.maximum=67108864",
        "server-handshake.schema.json:$.$defs.RpcTransportLimits.properties.max_server_frame_bytes:integer.maximum=67108864",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();

    if observed != expected {
        let missing: Vec<&String> = expected.difference(&observed).collect();
        let added: Vec<&String> = observed.difference(&expected).collect();
        panic!(
            "Schema constraint inventory drifted from validate.rs/build.rs audit!\nAdded: {added:#?}\nRemoved: {missing:#?}"
        );
    }
}
