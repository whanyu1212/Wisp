//! Live input routing regressions: commands never become queued prompt text.
use super::*;
use ratatui::backend::TestBackend;
use reducer::{ActiveCommand, ActiveCommandType, AgentMode, InteractionStatus};

fn ui(draft: &str, active: bool) -> LiveUi {
    let mut ui = LiveUi::default();
    ui.state.command_catalog = Some(commands::tests::catalog().into());
    ui.editor.insert_paste(draft);
    if active {
        ui.state.current_command = Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        });
        ui.state.view_status = ViewStatus::Running;
        ui.state.interaction_status = InteractionStatus::Running;
    }
    ui
}
fn draw(ui: &mut LiveUi, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    ui.draw(
        &mut terminal,
        &ConnectionInfo {
            backend_version: "test".into(),
        },
    )
    .unwrap();
    terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect()
}
fn key(code: KeyCode) -> Input {
    Input::Key(KeyEvent::new(code, KeyModifiers::NONE))
}
fn frame(receiver: &mut mpsc::Receiver<WriterMessage>) -> serde_json::Value {
    let WriterMessage::Frame { payload, .. } = receiver.try_recv().unwrap() else {
        panic!("expected frame")
    };
    serde_json::from_slice(&payload).unwrap()
}

#[tokio::test]
async fn auto_permissions_command_selects_edit_only_mode() {
    let (writer, mut receiver) = mpsc::channel(16);
    let mut ui = ui("/permissions auto", false);
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    let command = frame(&mut receiver);
    assert_eq!(command["type"], "set_permissions");
    assert_eq!(command["mode"], "auto");
}

#[tokio::test]
async fn reviewed_commands_require_the_separate_explicit_mode() {
    let (writer, mut receiver) = mpsc::channel(16);
    let mut ui = ui("/permissions auto-commands", false);
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    let command = frame(&mut receiver);
    assert_eq!(command["type"], "set_permissions");
    assert_eq!(command["mode"], "auto_commands");
}

#[tokio::test]
async fn command_assessments_are_not_grants_and_do_not_change_human_overlays() {
    for approved in [true, false] {
        for human_pending in [true, false] {
            let (writer, _receiver) = mpsc::channel(16);
            let mut ui = ui("", true);
            let entry = ui
                .state
                .transcript
                .observe_tool_call(crate::tool_cards::ToolCallInput {
                    call_id: crate::tool_cards::bounded_identity("review-command"),
                    name: "bash".into(),
                    arguments: serde_json::json!({"command":"pytest tests -q"}),
                    detail_source: crate::tool_detail::ToolDetailSource::None,
                });
            if human_pending {
                let human = BackendEvent::from_projection_value(&serde_json::json!({
                    "type":"tool.approval.requested", "call_id":"human", "name":"write",
                    "arguments":{"path":"file.txt","content":"new"}, "safety":"mutating",
                    "grants_allowed":true, "session_only_yolo":false,
                }))
                .unwrap();
                ui.dispatch(UiAction::BackendEvent(human), &writer, 8192)
                    .await
                    .unwrap();
            }
            let before = ui
                .state
                .pending_approval
                .as_ref()
                .map(|approval| approval.call_id.clone());
            let review = BackendEvent::from_projection_value(&serde_json::json!({
                "type":"tool.approval.reviewed", "call_id":"review-command", "name":"bash",
                "verdict": if approved {"allow"} else {"deny"},
                "reason":"Requested tests\u{001b}]52;c;untrusted\u{202e}",
            }))
            .unwrap();
            ui.dispatch(UiAction::BackendEvent(review), &writer, 8192)
                .await
                .unwrap();
            let card = ui
                .state
                .transcript
                .entry(entry)
                .unwrap()
                .tool_card()
                .unwrap();
            assert!(!card.auto_approved);
            assert!(
                !card
                    .approval_note
                    .as_ref()
                    .unwrap()
                    .chars()
                    .any(|c| c.is_control() || crate::is_bidi_control(c))
            );
            let resolution = BackendEvent::from_projection_value(&serde_json::json!({
                "type":"tool.approval.resolved", "call_id":"review-command", "name":"bash",
                "approved":approved, "source":"auto", "rule_id":"command_review_v1",
                "reason": if approved {"Auto-approved: command review — Requested tests"} else {"Command review denied"},
            })).unwrap();
            ui.dispatch(UiAction::BackendEvent(resolution), &writer, 8192)
                .await
                .unwrap();
            assert_eq!(
                before,
                ui.state
                    .pending_approval
                    .as_ref()
                    .map(|approval| approval.call_id.clone())
            );
            let card = ui
                .state
                .transcript
                .entry(entry)
                .unwrap()
                .tool_card()
                .unwrap();
            assert_eq!(card.auto_approved, approved);
            if approved && !human_pending {
                let painted = draw(&mut ui, 100, 24);
                assert!(
                    painted.contains("Auto-approved: command review"),
                    "{painted}"
                );
                assert!(!painted.contains("Allow once"), "{painted}");
            }
        }
    }
}

#[tokio::test]
async fn automatic_grant_is_visible_without_opening_an_approval_overlay() {
    let (writer, _receiver) = mpsc::channel(16);
    let mut ui = ui("", true);
    let entry = ui
        .state
        .transcript
        .observe_tool_call(crate::tool_cards::ToolCallInput {
            call_id: crate::tool_cards::bounded_identity("auto-edit"),
            name: "write".into(),
            arguments: serde_json::json!({"path": "file.txt", "content": "new"}),
            detail_source: crate::tool_detail::ToolDetailSource::None,
        });
    let automatic = BackendEvent::from_projection_value(&serde_json::json!({
        "type": "tool.approval.resolved", "call_id": "auto-edit", "name": "write",
        "approved": true, "source": "auto", "rule_id": "workspace_edit_v1",
        "reason": "Auto-approved: workspace edit",
    }))
    .unwrap();
    assert!(matches!(automatic, BackendEvent::ToolAutoApproved { .. }));
    ui.dispatch(UiAction::BackendEvent(automatic), &writer, 8192)
        .await
        .unwrap();
    assert!(ui.state.pending_approval.is_none());
    assert_eq!(ui.state.view_status, ViewStatus::Running);
    assert!(
        ui.state
            .transcript
            .entry(entry)
            .unwrap()
            .tool_card()
            .unwrap()
            .auto_approved
    );
    let painted = draw(&mut ui, 100, 24);
    assert!(
        painted.contains("Auto-approved: workspace edit"),
        "{painted}"
    );
    assert!(!painted.contains("Allow once"), "{painted}");
}

#[tokio::test]
async fn permissions_dock_above_the_composer_and_apply_only_a_painted_highlight() {
    use wisp_protocol::{commands::PermissionMode, events::PermissionState};
    let (writer, mut receiver) = mpsc::channel(16);
    let mut ui = ui("/permissions", false);
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    let request = frame(&mut receiver);
    let id = request["id"].as_str().unwrap().to_string();
    ui.dispatch(
        UiAction::BackendEvent(BackendEvent::PermissionsReported {
            command_id: id.clone(),
            permissions: Ok(Arc::new(PermissionState {
                mode: PermissionMode::Yolo,
                saved_mode: Some(PermissionMode::Yolo),
                project_path: Some("/project".into()),
                session_only_yolo: false,
                command_allow_rules: Vec::new(),
            })),
        }),
        &writer,
        8192,
    )
    .await
    .unwrap();
    ui.dispatch(
        UiAction::BackendEvent(BackendEvent::CommandFinished {
            command_id: id,
            command_type: "get_permissions".into(),
            ok: true,
            error: None,
        }),
        &writer,
        8192,
    )
    .await
    .unwrap();
    let painted = draw(&mut ui, 80, 24);
    let cells: Vec<char> = painted.chars().collect();
    let rows: Vec<String> = cells.chunks(80).map(|row| row.iter().collect()).collect();
    let yolo = rows
        .iter()
        .find(|row| row.contains("4  YOLO"))
        .expect("YOLO choice");
    assert!(yolo.contains("current"), "{painted}");
    // Docked: the panel's bottom border sits just above the composer (with its blank
    // row at 24 rows) and footer.
    let bottom = rows
        .iter()
        .position(|row| row.contains("Enter apply"))
        .expect("panel hint");
    assert!(bottom >= rows.len() - 7, "{painted}");

    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert!(receiver.try_recv().is_err(), "no default choice");
    ui.handle_input(key(KeyCode::Down), &writer, 8192)
        .await
        .unwrap();
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert!(receiver.try_recv().is_err(), "highlight not painted yet");
    draw(&mut ui, 80, 24);
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    let change = frame(&mut receiver);
    assert_eq!(change["type"], "set_permissions");
    assert_eq!(change["mode"], "ask");
}

#[tokio::test]
async fn subagents_panel_docks_and_toggles() {
    use wisp_protocol::events::SubagentsState;
    let (writer, mut receiver) = mpsc::channel(16);
    let mut ui = ui("/subagents", false);
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    let request = frame(&mut receiver);
    assert_eq!(request["type"], "get_subagents");
    assert!(ui.editor.text().is_empty());
    let id = request["id"].as_str().unwrap().to_string();
    ui.dispatch(
        UiAction::BackendEvent(BackendEvent::SubagentsReported {
            command_id: id.clone(),
            subagents: Ok(Arc::new(SubagentsState {
                enabled: false,
                offered: false,
                env_enabled: None,
                model: Some("small-model".into()),
                model_in_use: Some("small-model".into()),
                ..Default::default()
            })),
        }),
        &writer,
        8192,
    )
    .await
    .unwrap();
    ui.dispatch(
        UiAction::BackendEvent(BackendEvent::CommandFinished {
            command_id: id,
            command_type: "get_subagents".into(),
            ok: true,
            error: None,
        }),
        &writer,
        8192,
    )
    .await
    .unwrap();
    let painted = draw(&mut ui, 80, 24);
    let cells: Vec<char> = painted.chars().collect();
    let rows: Vec<String> = cells.chunks(80).map(|row| row.iter().collect()).collect();
    let setting = rows
        .iter()
        .find(|row| row.contains("Subagents  "))
        .expect("the on/off row");
    assert!(setting.contains("Off"), "{painted}");
    let model = rows
        .iter()
        .find(|row| row.contains("Model  "))
        .expect("the model row");
    assert!(model.contains("small-model"), "{painted}");
    // Docked: the panel's bottom border sits just above the composer and footer.
    let bottom = rows
        .iter()
        .position(|row| row.contains("Enter change"))
        .expect("panel hint");
    assert!(bottom >= rows.len() - 7, "{painted}");

    // Enter toggles the highlighted setting once the highlight is painted.
    ui.handle_input(key(KeyCode::Down), &writer, 8192)
        .await
        .unwrap();
    draw(&mut ui, 80, 24);
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    let change = frame(&mut receiver);
    assert_eq!(change["type"], "set_subagents");
    assert_eq!(change["enabled"], true);
}

#[tokio::test]
async fn permissions_in_the_home_folder_say_yolo_is_not_saved() {
    use wisp_protocol::{commands::PermissionMode, events::PermissionState};
    let (writer, mut receiver) = mpsc::channel(16);
    let mut ui = ui("/permissions", false);
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    let id = frame(&mut receiver)["id"].as_str().unwrap().to_string();
    ui.dispatch(
        UiAction::BackendEvent(BackendEvent::PermissionsReported {
            command_id: id.clone(),
            permissions: Ok(Arc::new(PermissionState {
                mode: PermissionMode::Yolo,
                saved_mode: None,
                project_path: Some("/Users/me".into()),
                session_only_yolo: true,
                command_allow_rules: Vec::new(),
            })),
        }),
        &writer,
        8192,
    )
    .await
    .unwrap();
    ui.dispatch(
        UiAction::BackendEvent(BackendEvent::CommandFinished {
            command_id: id,
            command_type: "get_permissions".into(),
            ok: true,
            error: None,
        }),
        &writer,
        8192,
    )
    .await
    .unwrap();
    let painted = draw(&mut ui, 80, 24);
    assert!(
        painted.contains("This mode lasts for this session; it is not saved here."),
        "{painted}"
    );
    assert!(
        painted.contains("Elevated modes are not saved here. Changing mode clears grants."),
        "{painted}"
    );
    assert!(!painted.contains("choose one to save it"), "{painted}");
    assert!(!painted.contains("Saved for this project"), "{painted}");
}

#[tokio::test]
async fn permissions_require_a_confirmed_snapshot_and_painted_choice() {
    use wisp_protocol::{commands::PermissionMode, events::PermissionState};
    let (writer, mut receiver) = mpsc::channel(16);
    let mut ui = ui("/permissions", false);
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    let request = frame(&mut receiver);
    assert_eq!(request["type"], "get_permissions");
    ui.handle_input(key(KeyCode::Char('2')), &writer, 8192)
        .await
        .unwrap();
    assert!(receiver.try_recv().is_err());
    let id = request["id"].as_str().unwrap().to_string();
    ui.dispatch(
        UiAction::BackendEvent(BackendEvent::PermissionsReported {
            command_id: id.clone(),
            permissions: Ok(Arc::new(PermissionState {
                mode: PermissionMode::Ask,
                saved_mode: None,
                project_path: Some("/project".into()),
                session_only_yolo: false,
                command_allow_rules: Vec::new(),
            })),
        }),
        &writer,
        8192,
    )
    .await
    .unwrap();
    ui.dispatch(
        UiAction::BackendEvent(BackendEvent::CommandFinished {
            command_id: id,
            command_type: "get_permissions".into(),
            ok: true,
            error: None,
        }),
        &writer,
        8192,
    )
    .await
    .unwrap();
    ui.handle_input(key(KeyCode::Char('2')), &writer, 8192)
        .await
        .unwrap();
    assert!(receiver.try_recv().is_err());
    let painted = draw(&mut ui, 80, 24);
    assert!(painted.contains("Project permissions"));
    assert!(painted.contains("1  Ask before changes"));
    assert!(painted.contains("2  Auto edits"));
    assert!(painted.contains("3  Auto commands"));
    assert!(painted.contains("4  YOLO"));
    for width in [30, 60] {
        let compact = draw(&mut ui, width, 9);
        for label in ["1  Ask", "2  Auto edits", "3  Auto commands", "4  YOLO"] {
            assert!(compact.contains(label), "{compact}");
        }
    }
    ui.handle_input(key(KeyCode::Char('4')), &writer, 8192)
        .await
        .unwrap();
    let change = frame(&mut receiver);
    assert_eq!(change["type"], "set_permissions");
    assert_eq!(change["mode"], "yolo");
    assert_eq!(
        ui.state.permissions.snapshot.as_ref().unwrap().mode,
        PermissionMode::Ask
    );
    ui.dispatch(
        UiAction::BackendEvent(BackendEvent::CommandFinished {
            command_id: change["id"].as_str().unwrap().into(),
            command_type: "set_permissions".into(),
            ok: false,
            error: Some("Could not save".into()),
        }),
        &writer,
        8192,
    )
    .await
    .unwrap();
    assert_eq!(
        ui.state.permissions.snapshot.as_ref().unwrap().mode,
        PermissionMode::Ask
    );
    assert!(draw(&mut ui, 80, 24).contains("Could not save"));
}

#[tokio::test]
async fn permission_gate_keys_send_only_the_displayed_scopes() {
    for (name, prefix, choice, approved, scope) in [
        ("bash", None, '1', true, None),
        ("bash", None, '2', false, None),
        (
            "bash",
            Some("cargo test"),
            '2',
            true,
            Some("command_prefix_project"),
        ),
        (
            "bash",
            Some("cargo test"),
            'p',
            true,
            Some("command_prefix_project"),
        ),
        ("bash", Some("cargo test"), '3', false, None),
        ("write", None, '2', true, Some("tool_session")),
        ("write", None, 't', true, Some("tool_session")),
        ("write", None, '3', false, None),
    ] {
        let (writer, mut receiver) = mpsc::channel(16);
        let mut ui = approval_ui();
        let pending = ui.state.pending_approval.as_mut().unwrap();
        pending.name = name.into();
        pending.outside_sandbox = name == "bash";
        pending.command_prefix = prefix.map(str::to_owned);
        if approved {
            ui.handle_input(key(KeyCode::Char(choice)), &writer, 8192)
                .await
                .unwrap();
            assert!(receiver.try_recv().is_err());
        }
        let painted = draw(&mut ui, 30, 9);
        assert!(painted.contains("1  Allow once"), "{painted}");
        assert_eq!(painted.contains("No sandbox"), name == "bash", "{painted}");
        assert!(!painted.contains("YOLO"), "{painted}");
        if prefix.is_some() {
            assert!(painted.contains("2  Save `cargo test`"), "{painted}");
            assert!(painted.contains("3  Deny"), "{painted}");
        } else if name == "bash" {
            assert!(painted.contains("2  Deny"), "{painted}");
        } else {
            assert!(painted.contains("2  Allow for session"), "{painted}");
            assert!(painted.contains("3  Deny"), "{painted}");
        }
        ui.handle_input(key(KeyCode::Char(choice)), &writer, 8192)
            .await
            .unwrap();
        let response = frame(&mut receiver);
        assert_eq!(response["type"], "approval");
        assert_eq!(response["approved"], approved);
        assert_eq!(
            response.get("scope").and_then(serde_json::Value::as_str),
            scope
        );
    }
}

fn approval_ui() -> LiveUi {
    let mut ui = ui("", true);
    ui.state.view_status = ViewStatus::WaitingForApproval;
    ui.state.pending_approval = Some(PendingApproval {
        call_id: "call".into(),
        name: "bash".into(),
        arguments: serde_json::json!({"command":"cargo test"}),
        safety: "command".into(),
        grants_allowed: true,
        session_only_yolo: false,
        command_prefix: None,
        prompt_reason: None,
        outside_sandbox: true,
        inspection: None,
        detail_source: tool_detail::ToolDetailSource::None,
    });
    ui
}

#[test]
fn approval_distinguishes_directory_whitespace() {
    let mut ui = approval_ui();
    for (cwd, expected) in [
        ("test\napp", r#""test\napp""#),
        ("test\tapp", r#""test\tapp""#),
        (r"test\napp", r#""test\\napp""#),
    ] {
        let pending = ui.state.pending_approval.as_mut().unwrap();
        pending.arguments["cwd"] = serde_json::json!(cwd);
        let screen = draw(&mut ui, 90, 24);
        assert!(screen.contains(&format!("cwd: {expected}")), "{screen}");
    }
}

#[tokio::test]
async fn approval_context_survives_resize() {
    let (writer, mut receiver) = mpsc::channel(16);
    let mut ui = ui("draft", true);
    let event = BackendEvent::from_projection_value(&serde_json::json!({
        "type": "tool.approval.requested", "call_id": "check", "name": "bash",
        "arguments": {"command": "cargo test --lib", "cwd": "rust/\u{202e}app"},
        "safety": "command", "outside_sandbox": true, "command_prefix": "cargo test",
        "prompt_reason": "Auto commands: Review \u{1b}[2Jthis change before running the tests.",
    }))
    .unwrap();
    ui.dispatch(UiAction::BackendEvent(event), &writer, 8192)
        .await
        .unwrap();
    let compact = draw(&mut ui, 30, 9);
    for expected in [
        "No sandbox",
        "$ cargo test --lib",
        "cwd: rust/�app",
        "Save `cargo test`",
        "3  Deny",
    ] {
        assert!(compact.contains(expected), "{compact}");
    }
    let normal = draw(&mut ui, 90, 24);
    assert!(normal.contains("Outside sandbox"), "{normal}");
    assert!(normal.contains("Project rule: other arguments"), "{normal}");
    assert!(normal.contains("Review �[2Jthis change"), "{normal}");
    assert!(
        normal.contains("outside the sandbox even in Ask"),
        "{normal}"
    );
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL)),
        &writer,
        8192,
    )
    .await
    .unwrap();
    let help = draw(&mut ui, 120, 30);
    for expected in [
        "cwd: rust/�app",
        "Review �[2Jthis change",
        "other arguments",
        "Revoke in /permissions",
    ] {
        assert!(help.contains(expected), "{help}");
    }
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn clipped_confirmation_hides_feedback() {
    let (writer, mut receiver) = mpsc::channel(16);
    let mut ui = approval_ui();
    let pending = ui.state.pending_approval.as_mut().unwrap();
    pending.name = "propose_mcp_server".into();
    pending.grants_allowed = false;
    pending.arguments =
        serde_json::json!({"name":"docs","command":"npx","args":["long".repeat(24)]});
    let small = draw(&mut ui, 30, 9);
    assert!(!small.contains("f Feedback"), "{small}");
    ui.handle_input(key(KeyCode::Char('f')), &writer, 8192)
        .await
        .unwrap();
    assert!(ui.approval_view.is_none());
    let wide = draw(&mut ui, 120, 30);
    assert!(wide.contains("f Deny with feedback"), "{wide}");
    ui.handle_input(key(KeyCode::Char('f')), &writer, 8192)
        .await
        .unwrap();
    assert!(draw(&mut ui, 120, 30).contains("Reason for the agent:"));
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn feedback_preserves_composer_and_images() {
    let (writer, mut receiver) = mpsc::channel(16);
    let mut ui = approval_ui();
    ui.editor.insert_paste("keep this draft");
    ui.editor
        .handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT));
    let draft = ui.editor.clone();
    let image = composer_images::AttachedImage::from_rgba(1, 1, &[0, 0, 0, 255]).unwrap();
    ui.images.attach(image, None).unwrap();
    for (w, h) in [(30, 9), (90, 24), (160, 34)] {
        let prompt = draw(&mut ui, w, h);
        assert!(
            prompt.contains(if w == 30 {
                "f Feedback"
            } else {
                "f Deny with feedback"
            }),
            "{prompt}"
        );
    }
    ui.handle_input(key(KeyCode::Char('f')), &writer, 8192)
        .await
        .unwrap();
    let panel = draw(&mut ui, 30, 9);
    assert!(panel.contains("Reason for the agent:"), "{panel}");
    assert!(!panel.contains("keep this draft"));
    for ch in "ny1pt".chars() {
        ui.handle_input(key(KeyCode::Char(ch)), &writer, 8192)
            .await
            .unwrap();
    }
    ui.handle_input(
        Input::Paste(" — use pnpm\nNo installs.".into()),
        &writer,
        8192,
    )
    .await
    .unwrap();
    let panel = draw(&mut ui, 90, 24);
    assert!(
        panel.contains("ny1pt — use pnpm") && panel.contains("No installs."),
        "{panel}"
    );
    assert!(receiver.try_recv().is_err());
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    let sent = frame(&mut receiver);
    assert_eq!(sent["type"], "approval");
    assert_eq!(sent["call_id"], "call");
    assert_eq!(sent["approved"], false);
    assert_eq!(
        sent["reason"],
        "User denied this call: ny1pt — use pnpm\nNo installs."
    );
    assert!(sent.get("scope").is_none());
    assert!(receiver.try_recv().is_err());
    assert_eq!(ui.editor, draft);
    assert_eq!(ui.images.chip_labels(), ["Image 1 · 1×1"]);
    assert!(ui.notice.is_none());
}

#[tokio::test]
async fn feedback_rejects_unsendable_reasons() {
    let (writer, mut receiver) = mpsc::channel(16);
    let mut ui = approval_ui();
    draw(&mut ui, 90, 24);
    ui.handle_input(key(KeyCode::Char('f')), &writer, 8192)
        .await
        .unwrap();
    ui.handle_input(Input::Paste("  ".into()), &writer, 8192)
        .await
        .unwrap();
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert!(draw(&mut ui, 30, 9).contains("Enter a reason first"));
    ui.handle_input(Input::Paste("x".repeat(2001)), &writer, 8192)
        .await
        .unwrap();
    assert!(draw(&mut ui, 30, 9).contains("Paste too long"));
    ui.handle_input(Input::Paste("do less".into()), &writer, 8192)
        .await
        .unwrap();
    ui.handle_input(key(KeyCode::Enter), &writer, 10)
        .await
        .unwrap();
    let panel = draw(&mut ui, 30, 9);
    assert!(
        panel.contains("RPC limit") && panel.contains("do less"),
        "{panel}"
    );
    ui.handle_input(key(KeyCode::Esc), &writer, 8192)
        .await
        .unwrap();
    ui.handle_input(key(KeyCode::Char('y')), &writer, 8192)
        .await
        .unwrap();
    assert!(receiver.try_recv().is_err());
    assert!(draw(&mut ui, 90, 24).contains("Allow once"));
    ui.handle_input(key(KeyCode::Char('n')), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(frame(&mut receiver)["reason"], "Denied from TUI");
}

#[tokio::test]
async fn inspection_preserves_pending_request() {
    let (writer, mut receiver) = mpsc::channel(16);
    let mut ui = ui("keep this draft", true);
    let command = format!("cargo test {} last_argument", "filter ".repeat(150));
    let event = BackendEvent::from_projection_value(&serde_json::json!({
        "type":"tool.approval.requested", "call_id":"inspect", "name":"bash",
        "arguments":{"command":command, "cwd":"crates/app", "timeout":120},
        "safety":"command", "outside_sandbox":true, "command_prefix":"cargo test",
    }))
    .unwrap();
    ui.dispatch(UiAction::BackendEvent(event), &writer, 8192)
        .await
        .unwrap();
    let prompt = draw(&mut ui, 30, 9);
    assert!(prompt.contains("i Inspect"), "{prompt}");
    assert!(!prompt.contains("last_argument"));
    ui.handle_input(key(KeyCode::Char('i')), &writer, 8192)
        .await
        .unwrap();
    let reader = draw(&mut ui, 30, 9);
    for text in [
        "Shell command",
        "Read only",
        "Outside sandbox",
        "crates/app",
        "$ cargo test",
        "Rows 1–4 of",
        "Esc back",
    ] {
        assert!(reader.contains(text), "{reader}");
    }
    assert!(!reader.contains("Allow once"));
    for code in [
        KeyCode::Enter,
        KeyCode::Char('1'),
        KeyCode::Char('y'),
        KeyCode::Char('p'),
        KeyCode::Char('n'),
        KeyCode::Char('3'),
        KeyCode::PageDown,
    ] {
        ui.handle_input(key(code), &writer, 8192).await.unwrap();
    }
    assert_ne!(draw(&mut ui, 30, 9), reader);
    ui.handle_input(key(KeyCode::Home), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(draw(&mut ui, 30, 9), reader);
    ui.handle_input(Input::Redraw, &writer, 8192).await.unwrap();
    draw(&mut ui, 90, 12);
    ui.handle_input(key(KeyCode::End), &writer, 8192)
        .await
        .unwrap();
    let end = draw(&mut ui, 90, 12);
    for text in ["last_argument", "120", "Back to approval"] {
        assert!(end.contains(text), "{end}");
    }
    ui.handle_input(key(KeyCode::Esc), &writer, 8192)
        .await
        .unwrap();
    ui.handle_input(key(KeyCode::Char('y')), &writer, 8192)
        .await
        .unwrap();
    assert!(receiver.try_recv().is_err());
    assert_eq!(ui.editor.text(), "keep this draft");
    assert!(draw(&mut ui, 90, 24).contains("Always allow `cargo test`"));
    ui.handle_input(key(KeyCode::Char('p')), &writer, 8192)
        .await
        .unwrap();
    let sent = frame(&mut receiver);
    assert_eq!(sent["call_id"], "inspect");
    assert_eq!(sent["scope"], "command_prefix_project");
    assert_eq!(frame(&mut receiver)["type"], "get_permissions");
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn inspection_reaches_every_replacement() {
    let (writer, mut receiver) = mpsc::channel(16);
    let mut ui = ui("", true);
    let unchanged = "same\n".repeat(210);
    let event = BackendEvent::from_projection_value(&serde_json::json!({
        "type":"tool.approval.requested","call_id":"patch","name":"edit","safety":"mutating",
        "arguments":{"path":"src/a.rs","edits":[
            {"oldText":format!("old\n{unchanged}retained context\n"),"newText":format!("new\n{unchanged}retained context\n")},
            {"oldText":"before","newText":"after\u{1b}[2J\u{202e}"}
        ]}
    })).unwrap();
    ui.dispatch(UiAction::BackendEvent(event), &writer, 8192)
        .await
        .unwrap();
    draw(&mut ui, 90, 24);
    ui.handle_input(key(KeyCode::Char('i')), &writer, 8192)
        .await
        .unwrap();
    let start = draw(&mut ui, 90, 24);
    for text in ["Proposed edit", "src/a.rs", "- old", "+ new"] {
        assert!(start.contains(text), "{start}");
    }
    ui.handle_input(key(KeyCode::End), &writer, 8192)
        .await
        .unwrap();
    let end = draw(&mut ui, 90, 24);
    for text in ["retained context", "edit 2", "- before", "+ after�[2J�"] {
        assert!(end.contains(text), "{end}");
    }
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn inspection_distinguishes_missing_content() {
    let (writer, mut receiver) = mpsc::channel(16);
    for (name, args, expected) in [
        (
            "bash",
            serde_json::json!({"command":"echo a\\r\r\nb\rc"}),
            r"echo a\\r\r",
        ),
        (
            "write",
            serde_json::json!({"path":"a","content":""}),
            "· (empty file)",
        ),
        (
            "write",
            serde_json::json!({"path":"a","content":"(empty file)\n"}),
            "1   (empty file)",
        ),
        (
            "write",
            serde_json::json!({"path":"a","content":"a\r\nb\n"}),
            "1   a\\r",
        ),
        (
            "write",
            serde_json::json!({"path":"a","content":"a\rb"}),
            "a\\rb",
        ),
        (
            "edit",
            serde_json::json!({"path":"a","edits":[{"oldText":"a\rb","newText":"a\nb"}]}),
            "- a\\rb",
        ),
        (
            "write",
            serde_json::json!({"path":"a","content":"line\n".repeat(450)+"last line"}),
            "last line",
        ),
        (
            "write",
            serde_json::json!({"path":"a","content":"x".repeat(100_000)}),
            "exceeds retained limits",
        ),
        (
            "write",
            serde_json::json!({"path":"a"}),
            "malformed tool metadata",
        ),
        (
            "extension",
            serde_json::json!({"config":{"nested":[1,2,"exact value"]}}),
            "exact value",
        ),
        (
            "bash",
            serde_json::json!({"cwd":"site"}),
            "Command unavailable",
        ),
        (
            "bash",
            serde_json::json!({"command":"x".repeat(100_000)}),
            "Arguments truncated",
        ),
    ] {
        let mut ui = ui("", true);
        let event = BackendEvent::from_projection_value(&serde_json::json!({
            "type":"tool.approval.requested","call_id":"check","name":name,"safety":"mutating","arguments":args
        })).unwrap();
        ui.dispatch(UiAction::BackendEvent(event), &writer, 8192)
            .await
            .unwrap();
        let dock = draw(&mut ui, 90, 24);
        if matches!(expected, "Command unavailable" | "Arguments truncated") {
            assert!(dock.contains("i Inspect (partial)"), "{dock}");
        }
        ui.handle_input(key(KeyCode::Char('i')), &writer, 8192)
            .await
            .unwrap();
        draw(&mut ui, 90, 24);
        ui.handle_input(key(KeyCode::End), &writer, 8192)
            .await
            .unwrap();
        let end = draw(&mut ui, 90, 24);
        assert!(end.contains(expected), "{end}");
    }
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn approval_help_and_shortcuts_follow_the_current_request() {
    for (name, grants, prefix, expected, ignored) in [
        ("bash", true, None, "1/y once, 2/n deny", "apt34"),
        (
            "bash",
            true,
            Some("cargo test"),
            "1/y once, 2/p save prefix, 3/n deny",
            "at45",
        ),
        (
            "edit",
            true,
            None,
            "1/y once, 2/t tool for session, 3/n deny",
            "ap4",
        ),
        (
            "propose_mcp_server",
            false,
            None,
            "1/y confirm, 2/n deny",
            "apt34",
        ),
    ] {
        let (writer, mut receiver) = mpsc::channel(16);
        let mut ui = approval_ui();
        let pending = ui.state.pending_approval.as_mut().unwrap();
        pending.name = name.into();
        pending.outside_sandbox = name == "bash";
        pending.command_prefix = prefix.map(str::to_owned);
        pending.grants_allowed = grants;
        if !grants {
            pending.arguments = serde_json::json!({"name":"docs","command":"npx"});
        }
        draw(&mut ui, 100, 24);
        for ch in ignored.chars() {
            ui.handle_input(key(KeyCode::Char(ch)), &writer, 8192)
                .await
                .unwrap();
            assert!(receiver.try_recv().is_err(), "{name} accepted {ch}");
            assert!(ui.notice.as_deref().unwrap().contains("Ctrl+G"));
        }
        ui.handle_input(
            Input::Key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL)),
            &writer,
            8192,
        )
        .await
        .unwrap();
        let help = draw(&mut ui, 120, 24);
        assert!(help.contains(&format!("Approval: {expected}")), "{help}");
        assert!(!help.contains("YOLO"), "{help}");
        ui.handle_input(key(KeyCode::Char('1')), &writer, 8192)
            .await
            .unwrap();
        assert!(receiver.try_recv().is_err());
        ui.handle_input(key(KeyCode::Char('n')), &writer, 8192)
            .await
            .unwrap();
        assert_eq!(frame(&mut receiver)["approved"], false);
    }
}

#[tokio::test]
async fn footer_and_help_do_not_offer_a_hidden_prefix() {
    let (writer, mut receiver) = mpsc::channel(16);
    let mut ui = approval_ui();
    let pending = ui.state.pending_approval.as_mut().unwrap();
    let prefix = format!("cargo {}", "a".repeat(80));
    pending.arguments = serde_json::json!({"command":prefix});
    pending.command_prefix = Some(prefix);
    let screen = draw(&mut ui, 90, 24);
    assert!(
        screen.contains("Widen to save rule") && screen.contains("n deny"),
        "{screen}"
    );
    assert!(!screen.contains("p save prefix"), "{screen}");
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL)),
        &writer,
        8192,
    )
    .await
    .unwrap();
    let help = draw(&mut ui, 90, 24);
    assert!(
        help.contains("widen to save prefix") && help.contains("3/n deny"),
        "{help}"
    );
    assert!(!help.contains("2/p"), "{help}");
    ui.handle_input(key(KeyCode::Char('n')), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(frame(&mut receiver)["approved"], false);
}
#[tokio::test]
async fn cannot_save_a_prefix_that_no_longer_fits() {
    let (writer, mut receiver) = mpsc::channel(16);
    let mut ui = approval_ui();
    let pending = ui.state.pending_approval.as_mut().unwrap();
    pending.command_prefix = Some("uv run pytest".into());
    pending.arguments = serde_json::json!({"command":"uv run pytest tests"});
    draw(&mut ui, 100, 24);
    for _ in 0..2 {
        ui.handle_input(key(KeyCode::Down), &writer, 8192)
            .await
            .unwrap();
    }
    draw(&mut ui, 100, 24);
    ui.handle_input(Input::Redraw, &writer, 8192).await.unwrap();
    ui.handle_input(key(KeyCode::Char('p')), &writer, 8192)
        .await
        .unwrap();
    let narrow = draw(&mut ui, 30, 9);
    assert!(narrow.contains("Widen to save rule"), "{narrow}");
    for code in [KeyCode::Char('2'), KeyCode::Char('p'), KeyCode::Enter] {
        ui.handle_input(key(code), &writer, 8192).await.unwrap();
        assert!(receiver.try_recv().is_err());
    }
    ui.handle_input(key(KeyCode::Char('n')), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(frame(&mut receiver)["approved"], false);
}

#[tokio::test]
async fn enter_without_a_highlighted_choice_cannot_answer_a_decision() {
    // An Enter meant for the composer can arrive just after the panel appears.
    for trust in [false, true] {
        let (writer, mut receiver) = mpsc::channel(16);
        let mut ui = approval_ui();
        if trust {
            ui.state.view_status = ViewStatus::WaitingForTrust;
            ui.state.pending_approval = None;
            ui.state.pending_trust_request_id = Some("trust-1".into());
            ui.state.pending_trust_project_path = Some("/project".into());
        }
        draw(&mut ui, 80, 24);
        ui.handle_input(key(KeyCode::Enter), &writer, 8192)
            .await
            .unwrap();
        assert!(receiver.try_recv().is_err());
        assert_eq!(
            ui.notice.as_deref(),
            Some("Choose with ↑↓, then press Enter.")
        );
    }
}

#[tokio::test]
async fn arrow_keys_pick_a_painted_choice_and_enter_sends_its_scope() {
    for (presses, approved, scope) in [
        (vec![KeyCode::Down], true, None),
        (
            vec![KeyCode::Down, KeyCode::Down],
            true,
            Some("tool_session"),
        ),
        (vec![KeyCode::Up], false, None),
    ] {
        let (writer, mut receiver) = mpsc::channel(16);
        let mut ui = approval_ui();
        ui.state.pending_approval.as_mut().unwrap().name = "edit".into();
        draw(&mut ui, 80, 24);
        for code in presses {
            ui.handle_input(key(code), &writer, 8192).await.unwrap();
        }
        // The highlight has moved but is not painted yet.
        ui.handle_input(key(KeyCode::Enter), &writer, 8192)
            .await
            .unwrap();
        assert!(receiver.try_recv().is_err());
        let painted = draw(&mut ui, 80, 24);
        assert!(painted.contains("› "), "{painted}");
        ui.handle_input(key(KeyCode::Enter), &writer, 8192)
            .await
            .unwrap();
        let response = frame(&mut receiver);
        assert_eq!(response["type"], "approval");
        assert_eq!(response["approved"], approved);
        assert_eq!(
            response.get("scope").and_then(serde_json::Value::as_str),
            scope
        );
    }
}

#[tokio::test]
async fn trust_choice_is_confirmed_with_arrows_and_enter() {
    let (writer, mut receiver) = mpsc::channel(16);
    let mut ui = ui("", true);
    ui.state.view_status = ViewStatus::WaitingForTrust;
    ui.state.pending_trust_request_id = Some("trust-1".into());
    ui.state.pending_trust_project_path = Some("/project".into());
    draw(&mut ui, 80, 24);
    ui.handle_input(key(KeyCode::Down), &writer, 8192)
        .await
        .unwrap();
    draw(&mut ui, 80, 24);
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    let response = frame(&mut receiver);
    assert_eq!(response["type"], "trust");
    assert_eq!(response["trusted"], true);
}

#[tokio::test]
async fn skill_browser_inserts_without_submitting_and_catalog_changes_require_a_redraw() {
    let (writer, mut receiver) = mpsc::channel(16);
    let mut ui = ui("/skills", true);
    ui.state.skills.snapshot = Some(Arc::new(commands::tests::skills()));
    let active = ui.state.current_command.clone();
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    let request = frame(&mut receiver);
    assert_eq!(request["type"], "get_skills");
    assert!(ui.discovery_view.is_some());
    assert!(ui.editor.text().is_empty());
    ui.editor.insert_paste("keep my draft");
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(ui.editor.text(), "keep my draft");
    draw(&mut ui, 80, 24);
    ui.dispatch(
        UiAction::BackendEvent(BackendEvent::SkillCatalogUpdated(Ok(Arc::new(
            commands::tests::skills(),
        )))),
        &writer,
        8192,
    )
    .await
    .unwrap();
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(ui.editor.text(), "keep my draft");
    draw(&mut ui, 29, 7);
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(ui.editor.text(), "keep my draft");
    draw(&mut ui, 80, 24);
    ui.handle_input(Input::Redraw, &writer, 8192).await.unwrap();
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(ui.editor.text(), "keep my draft");
    draw(&mut ui, 80, 24);
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert!(ui.discovery_view.is_none());
    assert_eq!(ui.editor.text(), "/skill:review keep my draft");
    assert_eq!(ui.state.current_command, active);
    assert!(receiver.try_recv().is_err());
    let sent = tokio::spawn(async move {
        let WriterMessage::Frame { payload, ack, .. } = receiver.recv().await.unwrap() else {
            panic!("expected queued skill invocation");
        };
        ack.unwrap().send(Ok(())).unwrap();
        serde_json::from_slice::<serde_json::Value>(&payload).unwrap()
    });
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    // Enter during a run queues the invocation as a follow-up.
    let queued = sent.await.unwrap();
    assert_eq!(queued["type"], "follow_up");
    assert_eq!(queued["content"], "/skill:review keep my draft");
}

#[tokio::test]
async fn discovery_views_coalesce_refreshes_and_yield_to_decisions() {
    for command in ["/skills", "/mcp"] {
        let (writer, mut receiver) = mpsc::channel(16);
        let mut ui = ui(command, true);
        let active = ui.state.current_command.clone();
        ui.handle_input(key(KeyCode::Enter), &writer, 8192)
            .await
            .unwrap();
        assert_eq!(
            frame(&mut receiver)["type"],
            if command == "/skills" {
                "get_skills"
            } else {
                "get_mcp_status"
            }
        );
        ui.handle_input(key(KeyCode::Char('r')), &writer, 8192)
            .await
            .unwrap();
        assert!(receiver.try_recv().is_err());
        ui.editor.insert_paste("draft");
        ui.handle_input(Input::Paste("ignored".into()), &writer, 8192)
            .await
            .unwrap();
        ui.handle_input(
            Input::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            &writer,
            8192,
        )
        .await
        .unwrap();
        assert!(ui.discovery_view.is_none());
        assert!(!ui.state.cancel_requested);
        assert_eq!(ui.state.current_command, active);
        assert_eq!(ui.editor.text(), "draft");
        ui.discovery_view = Some(DiscoveryView::mcp());
        ui.dispatch(
            UiAction::BackendEvent(BackendEvent::TrustRequested {
                request_id: "t".into(),
                project_path: "/project".into(),
            }),
            &writer,
            8192,
        )
        .await
        .unwrap();
        assert!(ui.discovery_view.is_none());
        assert_eq!(ui.editor.text(), "draft");
        assert_eq!(ui.state.view_status, ViewStatus::WaitingForTrust);
        assert!(receiver.try_recv().is_err());
    }
}

#[tokio::test]
async fn undersized_discovery_requests_fail_locally_without_ending_the_prompt() {
    for action in [UiAction::LoadSkills, UiAction::LoadMcpStatus] {
        let (writer, mut receiver) = mpsc::channel(8);
        let mut ui = ui("draft", true);
        ui.dispatch(action, &writer, 1).await.unwrap();
        assert!(!ui.state.skills.loading());
        assert!(!ui.state.mcp.loading());
        assert!(ui.state.skills.error.is_some() || ui.state.mcp.error.is_some());
        assert_eq!(ui.state.current_command.as_ref().unwrap().id, "prompt-1");
        assert_eq!(ui.editor.text(), "draft");
        assert!(receiver.try_recv().is_err());
    }
}

#[tokio::test]
async fn skill_insertion_overflow_preserves_browser_and_draft() {
    let (writer, mut receiver) = mpsc::channel(8);
    let mut ui = ui("", false);
    ui.state.skills.snapshot = Some(Arc::new(commands::tests::skills()));
    ui.discovery_view = Some(DiscoveryView::skills(ui.state.skills.snapshot.as_deref()));
    ui.editor
        .insert_paste(&"x".repeat(prompt_editor::MAX_PROMPT_BYTES));
    let original = ui.editor.text().to_owned();
    draw(&mut ui, 80, 24);
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(ui.editor.text(), original);
    assert!(ui.discovery_view.is_some());
    assert!(ui.notice.is_some());
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn context_during_prompt_is_cached_and_dismissal_preserves_ownership() {
    let (writer, mut receiver) = mpsc::channel(8);
    let mut ui = ui("/context", true);
    let active = ui.state.current_command.clone();
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert!(ui.context_view.is_some());
    assert!(receiver.try_recv().is_err());
    assert!(draw(&mut ui, 30, 9).contains("Context"));
    ui.editor.insert_paste("preserved draft");
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        &writer,
        8192,
    )
    .await
    .unwrap();
    assert!(ui.context_view.is_none());
    assert_eq!(ui.state.current_command, active);
    assert_eq!(ui.editor.text(), "preserved draft");
    assert!(receiver.try_recv().is_err());
    ui.dispatch(
        UiAction::BackendEvent(BackendEvent::TrustRequested {
            request_id: "trust-1".into(),
            project_path: "/project".into(),
        }),
        &writer,
        8192,
    )
    .await
    .unwrap();
    assert!(ui.context_view.is_none());
}

#[tokio::test]
async fn compact_preflight_preserves_input_and_bare_command_cancels_its_own_id() {
    let (writer, mut receiver) = mpsc::channel(8);
    let mut ui = ui("/compact", false);
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(ui.editor.text(), "/compact");
    assert!(receiver.try_recv().is_err());
    ui.state.selected_session = Some(reducer::SessionIdentity {
        session_id: "session-1".into(),
        session_path: "/session-1.jsonl".into(),
        session_name: None,
    });
    ui.handle_input(key(KeyCode::Enter), &writer, 1)
        .await
        .unwrap();
    assert_eq!(ui.editor.text(), "/compact");
    assert!(ui.state.current_command.is_none());
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    let command = frame(&mut receiver);
    assert_eq!(command["type"], "compact");
    assert!(command.get("instructions").is_none());
    assert!(ui.editor.text().is_empty());
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        &writer,
        8192,
    )
    .await
    .unwrap();
    let cancel = frame(&mut receiver);
    assert_eq!(cancel["type"], "cancel");
    assert_eq!(cancel["target_id"], command["id"]);
}

#[tokio::test]
async fn init_is_discovered_preflighted_and_cancels_its_own_command() {
    let (writer, mut receiver) = mpsc::channel(8);
    let mut ui = ui("/init", false);

    ui.handle_input(key(KeyCode::Enter), &writer, 1)
        .await
        .unwrap();
    assert_eq!(ui.editor.text(), "/init");
    assert!(ui.state.current_command.is_none());
    assert!(ui.notice.is_some());
    assert!(receiver.try_recv().is_err());

    let init_limit = serde_json::to_vec(
        &WispTypedClientRpcCommands::init(&ui.ids.peek_id(CommandKind::Init)).unwrap(),
    )
    .unwrap()
    .len();
    ui.handle_input(key(KeyCode::Enter), &writer, init_limit)
        .await
        .unwrap();
    assert_eq!(ui.editor.text(), "/init");
    assert!(ui.state.current_command.is_none());
    assert!(
        ui.notice
            .as_deref()
            .is_some_and(|notice| notice.contains("cancellation encoded RPC frame"))
    );
    assert!(receiver.try_recv().is_err());

    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    let command = frame(&mut receiver);
    assert_eq!(command["type"], "init");
    assert!(ui.editor.text().is_empty());
    assert_eq!(
        ui.state.current_command,
        Some(ActiveCommand {
            id: command["id"].as_str().unwrap().into(),
            command_type: ActiveCommandType::Init,
        })
    );
    assert_eq!(ui.state.transcript.latest_user_text(), Some("/init"));

    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        &writer,
        8192,
    )
    .await
    .unwrap();
    let cancel = frame(&mut receiver);
    assert_eq!(cancel["type"], "cancel");
    assert_eq!(cancel["target_id"], command["id"]);
}

#[tokio::test]
async fn init_unavailable_or_busy_never_dispatches_and_preserves_the_draft() {
    let (writer, mut receiver) = mpsc::channel(8);
    let mut unavailable = ui("/init", false);
    unavailable.state.command_catalog = Some(
        commands::tests::catalog()
            .into_iter()
            .filter(|command| command.name != "init")
            .collect::<Vec<_>>()
            .into(),
    );
    unavailable
        .handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(unavailable.editor.text(), "/init");
    assert_eq!(
        unavailable.notice.as_deref(),
        Some("/init is not available from this backend.")
    );
    assert!(receiver.try_recv().is_err());

    unavailable.editor.clear();
    unavailable.editor.insert_paste("/init extra");
    unavailable
        .handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(unavailable.editor.text(), "/init extra");
    assert_eq!(unavailable.notice.as_deref(), Some("Usage: /init"));
    assert!(receiver.try_recv().is_err());

    let mut busy = ui("/init", true);
    busy.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(busy.editor.text(), "/init");
    assert_eq!(
        busy.state.current_command,
        Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        })
    );
    assert!(busy.notice.is_some());
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn partial_enter_completes_then_exact_enter_opens_help() {
    let (writer, mut receiver) = mpsc::channel(8);
    let mut ui = ui("/he", false);
    assert!(draw(&mut ui, 30, 9).contains("/help"));
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(ui.editor.text(), "/help");
    assert!(ui.command_help.is_none());
    assert!(receiver.try_recv().is_err());
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert!(ui.command_help.is_some());
    assert_eq!(frame(&mut receiver)["type"], "get_commands");
    assert!(draw(&mut ui, 30, 9).contains("Commands"));
    ui.handle_input(key(KeyCode::Esc), &writer, 8192)
        .await
        .unwrap();
    ui.dispatch(
        UiAction::BackendEvent(BackendEvent::CommandCatalogReported {
            command_id: "get_commands-1".into(),
            catalog: commands::tests::catalog().into(),
        }),
        &writer,
        8192,
    )
    .await
    .unwrap();
    ui.dispatch(
        UiAction::BackendEvent(BackendEvent::CommandFinished {
            command_id: "get_commands-1".into(),
            command_type: "get_commands".into(),
            ok: true,
            error: None,
        }),
        &writer,
        8192,
    )
    .await
    .unwrap();
    assert!(ui.command_help.is_none());
}

#[tokio::test]
async fn hidden_or_changed_completion_cannot_fill_and_escape_dismisses_only_menu() {
    let (writer, mut receiver) = mpsc::channel(8);
    let mut ui = ui("/mo", true);
    draw(&mut ui, 30, 9);
    ui.handle_input(Input::Redraw, &writer, 8192).await.unwrap();
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(ui.editor.text(), "/mo");
    draw(&mut ui, 29, 7);
    ui.handle_input(key(KeyCode::Tab), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(ui.editor.text(), "/mo");
    draw(&mut ui, 30, 9);
    ui.apply_effects(vec![UiEffect::CommandCatalogChanged], &writer, 8192)
        .await
        .unwrap();
    ui.handle_input(key(KeyCode::Tab), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(ui.editor.text(), "/mo");
    ui.handle_input(key(KeyCode::Esc), &writer, 8192)
        .await
        .unwrap();
    assert!(!ui.state.cancel_requested);
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn supported_invalid_and_unsupported_commands_never_enter_active_queues() {
    for text in [
        "/new",
        "/resume",
        "/name hi",
        "/clone",
        "/tree",
        "/unrevert",
        "/connect",
        "/model",
        "/provider",
        "/plan",
        "/build",
        "/compact guidance",
        "/missing",
        "/quit extra",
    ] {
        for modifiers in [KeyModifiers::NONE, KeyModifiers::ALT] {
            let (writer, mut receiver) = mpsc::channel(8);
            let mut ui = ui(text, true);
            assert_eq!(
                ui.handle_input(
                    Input::Key(KeyEvent::new(KeyCode::Enter, modifiers)),
                    &writer,
                    8192
                )
                .await
                .unwrap(),
                LoopControl::Continue
            );
            assert_eq!(ui.editor.text(), text);
            assert!(ui.notice.is_some(), "{text}");
            assert!(receiver.try_recv().is_err(), "{text}");
        }
    }
}

#[tokio::test]
async fn quit_exits_active_run_and_help_ctrl_c_only_dismisses() {
    for text in ["/quit", "/exit", ":q"] {
        let (writer, mut receiver) = mpsc::channel(8);
        let mut ui = ui(text, true);
        assert_eq!(
            ui.handle_input(key(KeyCode::Enter), &writer, 8192)
                .await
                .unwrap(),
            LoopControl::Exit
        );
        assert!(receiver.try_recv().is_err());
    }
    let (writer, _) = mpsc::channel(8);
    let mut ui = ui("/help", true);
    ui.command_help = Some(Help::default());
    assert_eq!(
        ui.handle_input(
            Input::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            &writer,
            8192
        )
        .await
        .unwrap(),
        LoopControl::Continue
    );
    assert!(ui.command_help.is_none());
    assert!(!ui.state.cancel_requested);
}

#[tokio::test]
async fn mode_acknowledgement_controls_header_and_draft_and_ctrl_c_remains_available() {
    for ok in [true, false] {
        let (writer, mut receiver) = mpsc::channel(8);
        let mut ui = ui("/plan", false);
        ui.state.mode_confirmed = true;
        ui.handle_input(key(KeyCode::Enter), &writer, 8192)
            .await
            .unwrap();
        let command = frame(&mut receiver);
        assert_eq!(command["mode"], "plan");
        assert_eq!(ui.editor.text(), "/plan");
        assert_eq!(ui.state.mode, AgentMode::Build);
        assert_eq!(
            ui.handle_input(
                Input::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
                &writer,
                8192
            )
            .await
            .unwrap(),
            LoopControl::Exit
        );
        ui.dispatch(
            UiAction::BackendEvent(BackendEvent::CommandFinished {
                command_id: command["id"].as_str().unwrap().into(),
                command_type: "configure".into(),
                ok,
                error: None,
            }),
            &writer,
            8192,
        )
        .await
        .unwrap();
        assert_eq!(ui.editor.text(), if ok { "" } else { "/plan" });
        let rendered = draw(&mut ui, 80, 18);
        let footer = rendered.chars().skip(80 * 17).collect::<String>();
        assert_eq!(footer.contains("plan"), ok, "{rendered}");
        assert_eq!(
            ui.state.mode,
            if ok {
                AgentMode::Plan
            } else {
                AgentMode::Build
            }
        );
    }
}

#[tokio::test]
async fn incoming_trust_dismisses_help_and_completion_without_answering() {
    let (writer, mut receiver) = mpsc::channel(8);
    let mut ui = ui("/he", false);
    draw(&mut ui, 80, 24);
    ui.command_help = Some(Help::default());
    ui.dispatch(
        UiAction::BackendEvent(BackendEvent::TrustRequested {
            request_id: "trust-1".into(),
            project_path: "/workspace".into(),
        }),
        &writer,
        8192,
    )
    .await
    .unwrap();
    assert!(ui.command_help.is_none());
    assert!(
        ui.completion
            .view(
                ui.state.command_catalog.as_deref(),
                ui.state.skills.snapshot.as_deref()
            )
            .is_none()
    );
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert!(receiver.try_recv().is_err());
    assert_eq!(ui.editor.text(), "/he");
}

#[tokio::test]
async fn tool_browsing_hides_completion_until_composer_regains_focus() {
    let (writer, _) = mpsc::channel(8);
    let mut ui = ui("/mo", false);
    let event = BackendEvent::from_projection_value(&serde_json::json!({
        "type": "tool.call", "call_id": "tool-1", "name": "edit", "arguments": {"path": "README.md", "edits": [{"oldText": "old", "newText": "new"}]}
    }))
    .unwrap();
    ui.dispatch(UiAction::BackendEvent(event), &writer, 8192)
        .await
        .unwrap();
    let event = BackendEvent::from_projection_value(&serde_json::json!({
        "type": "tool.result", "message_entry_id": null, "call_id": "tool-1", "name": "edit", "output": "Applied 1 edit", "is_error": false
    })).unwrap();
    ui.dispatch(UiAction::BackendEvent(event), &writer, 8192)
        .await
        .unwrap();
    assert!(draw(&mut ui, 80, 24).contains("Describe model"));
    ui.handle_input(key(KeyCode::F(6)), &writer, 8192)
        .await
        .unwrap();
    assert!(ui.browse_selected.is_some());
    assert!(!draw(&mut ui, 80, 24).contains("Describe model"));
    ui.handle_input(key(KeyCode::Esc), &writer, 8192)
        .await
        .unwrap();
    assert!(draw(&mut ui, 80, 24).contains("Describe model"));
}

#[tokio::test]
async fn diff_command_reads_changes() {
    let (writer, mut receiver) = mpsc::channel(16);
    let mut ui = ui("/diff", false);
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert!(ui.git_diff_view.is_some());
    assert_eq!(frame(&mut receiver)["type"], "get_git_diff");
}

#[tokio::test]
async fn auth_and_disconnect_commands_open_connections_or_disconnect_provider() {
    for text in ["/auth", "/disconnect", "/logout"] {
        let (writer, mut receiver) = mpsc::channel(16);
        let mut idle = ui(text, false);
        idle.handle_input(key(KeyCode::Enter), &writer, 8192)
            .await
            .unwrap();
        assert!(idle.connection_panel.is_some(), "{text}");
        assert!(idle.editor.text().is_empty(), "{text}");
        assert!(receiver.try_recv().is_err(), "{text}");

        let (writer, mut receiver) = mpsc::channel(16);
        let mut busy = ui(text, true);
        busy.handle_input(key(KeyCode::Enter), &writer, 8192)
            .await
            .unwrap();
        assert_eq!(busy.editor.text(), text);
        assert!(busy.notice.is_some(), "{text}");
        assert!(receiver.try_recv().is_err(), "{text}");
    }

    for text in ["/disconnect openai", "/logout openai"] {
        let (writer, mut receiver) = mpsc::channel(16);
        let mut idle = ui(text, false);
        idle.handle_input(key(KeyCode::Enter), &writer, 8192)
            .await
            .unwrap();
        assert!(idle.editor.text().is_empty(), "{text}");
        let command = frame(&mut receiver);
        assert_eq!(command["type"], "disconnect_provider", "{text}");
        assert_eq!(command["provider"], "openai", "{text}");
    }

    let overlong = format!("/disconnect {}", "x".repeat(129));
    let (writer, mut receiver) = mpsc::channel(16);
    let mut idle = ui(&overlong, false);
    idle.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(idle.editor.text(), overlong);
    assert!(idle.notice.is_some());
    assert!(receiver.try_recv().is_err());

    let (writer, mut receiver) = mpsc::channel(16);
    let mut active_conn = ui("/disconnect openai", false);
    active_conn
        .dispatch(UiAction::LoadConnectionCatalog, &writer, 8192)
        .await
        .unwrap();
    assert_eq!(frame(&mut receiver)["type"], "get_connection_catalog");
    active_conn
        .handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(active_conn.editor.text(), "/disconnect openai");
    assert!(active_conn.notice.is_some());
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn decisions_explain_their_keys() {
    let (writer, _receiver) = mpsc::channel(16);
    let mut trust = ui("", true);
    trust.state.view_status = ViewStatus::WaitingForTrust;
    trust.state.pending_trust_request_id = Some("trust-1".into());
    trust.state.pending_trust_project_path = Some("/project".into());
    for (mut ui, notice) in [
        (
            approval_ui(),
            "Press Ctrl+G for approval keys or Esc to deny.",
        ),
        (trust, "Trust with y, or deny with n/Esc."),
    ] {
        ui.render_pending = false;
        ui.handle_input(key(KeyCode::Char('x')), &writer, 8192)
            .await
            .unwrap();
        assert_eq!(ui.notice.as_deref(), Some(notice));
        assert!(ui.render_pending, "{notice}");
    }
}
