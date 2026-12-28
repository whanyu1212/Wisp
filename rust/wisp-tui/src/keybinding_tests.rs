use super::*;

fn configured(json: &str) -> LiveUi {
    LiveUi {
        bindings: Bindings::from_json(json).unwrap(),
        ..LiveUi::default()
    }
}

#[tokio::test]
async fn rebound_submit_replaces_enter_and_preserves_raw_prompt() {
    let mut ui = configured(r#"{"prompt.submit":["ctrl+enter"]}"#);
    ui.editor.insert_paste("exact\n🙂 prompt");
    let (writer, mut received) = mpsc::channel(8);
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        &writer,
        MAX_APPLICATION_FRAME_BYTES,
    )
    .await
    .unwrap();
    assert_eq!(ui.editor.text(), "exact\n🙂 prompt");
    assert!(received.try_recv().is_err());
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL)),
        &writer,
        MAX_APPLICATION_FRAME_BYTES,
    )
    .await
    .unwrap();
    let WriterMessage::Frame { payload, .. } = received.try_recv().unwrap() else {
        panic!("frame")
    };
    let value: serde_json::Value = serde_json::from_slice(&payload).unwrap();
    assert_eq!(value["prompt"], "exact\n🙂 prompt");
    assert!(ui.editor.text().is_empty());
}

#[tokio::test]
async fn rebound_newline_does_not_leave_ctrl_j_active() {
    let mut ui = configured(r#"{"prompt.newline":["f3"]}"#);
    let (writer, mut received) = mpsc::channel(8);
    ui.editor.insert_paste("before");
    for key in [
        KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
    ] {
        ui.handle_input(Input::Key(key), &writer, MAX_APPLICATION_FRAME_BYTES)
            .await
            .unwrap();
    }
    assert_eq!(ui.editor.text(), "before");
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE)),
        &writer,
        MAX_APPLICATION_FRAME_BYTES,
    )
    .await
    .unwrap();
    assert_eq!(ui.editor.text(), "before\n");
    assert!(received.try_recv().is_err());
}

#[tokio::test]
async fn rebound_theme_and_history_do_not_capture_old_keys() {
    let mut ui = configured(r#"{"theme.toggle":["f3"],"history.open":["f4"]}"#);
    let original = ui.theme.active.name.clone();
    let (writer, _) = mpsc::channel(8);
    for character in ['t', 'r'] {
        ui.handle_input(
            Input::Key(KeyEvent::new(
                KeyCode::Char(character),
                KeyModifiers::CONTROL,
            )),
            &writer,
            MAX_APPLICATION_FRAME_BYTES,
        )
        .await
        .unwrap();
    }
    assert_eq!(ui.theme.active.name, original);
    assert!(ui.prompt_history_view.is_none());
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE)),
        &writer,
        MAX_APPLICATION_FRAME_BYTES,
    )
    .await
    .unwrap();
    assert_ne!(ui.theme.active.name, original);
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::F(4), KeyModifiers::NONE)),
        &writer,
        MAX_APPLICATION_FRAME_BYTES,
    )
    .await
    .unwrap();
    assert!(ui.prompt_history_view.is_some());
}

fn draw(ui: &mut LiveUi, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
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
        .collect::<String>()
}

fn ctrl(character: char) -> Input {
    Input::Key(KeyEvent::new(
        KeyCode::Char(character),
        KeyModifiers::CONTROL,
    ))
}

#[tokio::test]
async fn composer_selection_bypasses_completion_and_rebound_newline_replaces_it() {
    let mut ui = configured(r#"{"prompt.newline":["f3"]}"#);
    let (writer, mut received) = mpsc::channel(8);
    ui.editor.insert_paste("/the");
    draw(&mut ui, 80, 24);
    assert!(ui.completion.view(None, None).is_some());
    ui.handle_input(
        Input::Key(KeyEvent::new(
            KeyCode::Home,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        )),
        &writer,
        MAX_APPLICATION_FRAME_BYTES,
    )
    .await
    .unwrap();
    assert_eq!(ui.editor.selection_range(), Some(0..4));
    assert!(ui.completion.view(None, None).is_none());
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE)),
        &writer,
        MAX_APPLICATION_FRAME_BYTES,
    )
    .await
    .unwrap();
    assert_eq!(ui.editor.text(), "\n");
    assert!(ui.editor.selection_range().is_none());
    assert!(received.try_recv().is_err());
}

#[tokio::test]
async fn tab_descends_into_folders() {
    let root = std::env::temp_dir().join(format!("wisp-cd-tab-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("src/ui/widgets")).unwrap();
    let mut ui = LiveUi::default();
    ui.state.workspace_cwd = Some(root.to_str().unwrap().to_owned());
    let (writer, _received) = mpsc::channel(8);
    ui.editor.insert_paste("/cd s");
    for expected in ["/cd src/", "/cd src/ui/", "/cd src/ui/widgets/"] {
        // A choice fills in only once it has been drawn.
        draw(&mut ui, 80, 24);
        ui.handle_input(
            Input::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
            &writer,
            MAX_APPLICATION_FRAME_BYTES,
        )
        .await
        .unwrap();
        assert_eq!(ui.editor.text(), expected);
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn composer_undo_bypasses_and_restores_visible_completion() {
    let mut ui = LiveUi::default();
    let (writer, mut received) = mpsc::channel(8);
    ui.editor.insert_paste("/the");
    draw(&mut ui, 80, 24);
    assert!(ui.completion.view(None, None).is_some());

    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        &writer,
        MAX_APPLICATION_FRAME_BYTES,
    )
    .await
    .unwrap();
    assert_ne!(ui.editor.text(), "/the");
    let completed = ui.editor.text().to_owned();

    ui.handle_input(ctrl('z'), &writer, MAX_APPLICATION_FRAME_BYTES)
        .await
        .unwrap();
    assert_eq!(ui.editor.text(), "/the");
    assert!(ui.completion.view(None, None).is_some());
    ui.handle_input(ctrl('y'), &writer, MAX_APPLICATION_FRAME_BYTES)
        .await
        .unwrap();
    assert_eq!(ui.editor.text(), completed);
    assert!(received.try_recv().is_err());
}

#[tokio::test]
async fn selected_draft_submits_in_full() {
    let mut ui = LiveUi::default();
    let (writer, mut received) = mpsc::channel(8);
    ui.editor.insert_paste("whole draft");
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT)),
        &writer,
        MAX_APPLICATION_FRAME_BYTES,
    )
    .await
    .unwrap();
    assert_eq!(ui.editor.selection_range(), Some(10..11));
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        &writer,
        MAX_APPLICATION_FRAME_BYTES,
    )
    .await
    .unwrap();
    let WriterMessage::Frame { payload, .. } = received.try_recv().unwrap() else {
        panic!("prompt frame")
    };
    let value: serde_json::Value = serde_json::from_slice(&payload).unwrap();
    assert_eq!(value["prompt"], "whole draft");
    assert!(ui.editor.selection_range().is_none());
}

#[tokio::test]
async fn ctrl_c_copies_a_composer_selection_and_otherwise_keeps_interrupt_behavior() {
    let (clipboard, state) = crate::clipboard::test_clipboard();
    let mut ui = LiveUi {
        clipboard,
        ..LiveUi::default()
    };
    let (writer, mut received) = mpsc::channel(8);
    ui.editor.insert_paste("copy 🙂");
    ui.editor.handle_key(KeyEvent::new(
        KeyCode::Home,
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    ));

    let control = ui
        .handle_input(ctrl('c'), &writer, MAX_APPLICATION_FRAME_BYTES)
        .await
        .unwrap();
    assert_eq!(control, LoopControl::Continue);
    assert_eq!(ui.editor.text(), "copy 🙂");
    assert_eq!(ui.editor.selection_range(), Some(0..9));
    assert_eq!(state.lock().unwrap().copied, ["copy 🙂"]);
    assert!(received.try_recv().is_err());

    ui.editor
        .handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    let control = ui
        .handle_input(ctrl('c'), &writer, MAX_APPLICATION_FRAME_BYTES)
        .await
        .unwrap();
    assert_eq!(control, LoopControl::Exit);
    assert!(received.try_recv().is_err());
}

#[tokio::test]
async fn focused_composer_popups_keep_ctrl_c_interrupt_precedence_over_hidden_selection() {
    let selected_ui = || {
        let (clipboard, state) = crate::clipboard::test_clipboard();
        let mut ui = LiveUi {
            clipboard,
            ..LiveUi::default()
        };
        ui.editor.insert_paste("@selected");
        (ui, state)
    };

    let (mut help_ui, help_clipboard) = selected_ui();
    help_ui
        .editor
        .handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT));
    help_ui.state.view_status = ViewStatus::Running;
    help_ui.state.interaction_status = InteractionStatus::Running;
    help_ui.state.current_command = Some(crate::reducer::ActiveCommand {
        id: "prompt-help".into(),
        command_type: crate::reducer::ActiveCommandType::Prompt,
    });
    let (help_writer, mut help_received) = mpsc::channel(8);
    help_ui
        .handle_input(ctrl('g'), &help_writer, MAX_APPLICATION_FRAME_BYTES)
        .await
        .unwrap();
    assert!(help_ui.key_help.is_some());
    let control = help_ui
        .handle_input(ctrl('c'), &help_writer, MAX_APPLICATION_FRAME_BYTES)
        .await
        .unwrap();
    assert_eq!(control, LoopControl::Continue);
    assert!(help_ui.key_help.is_none());
    assert!(help_clipboard.lock().unwrap().copied.is_empty());
    let WriterMessage::Frame { payload, .. } = help_received.try_recv().unwrap() else {
        panic!("cancel frame")
    };
    let cancel: serde_json::Value = serde_json::from_slice(&payload).unwrap();
    assert_eq!(cancel["type"], "cancel");
    assert_eq!(cancel["target_id"], "prompt-help");

    let (mut file_ui, file_clipboard) = selected_ui();
    crate::file_picker::sync_editor(&mut file_ui.file_picker, &file_ui.editor);
    // Build the selection after opening file completion to exercise a stale
    // hidden editor selection behind the focused popup.
    file_ui
        .editor
        .handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT));
    assert!(file_ui.file_picker.is_open());
    let (file_writer, mut file_received) = mpsc::channel(8);
    let control = file_ui
        .handle_input(ctrl('c'), &file_writer, MAX_APPLICATION_FRAME_BYTES)
        .await
        .unwrap();
    assert_eq!(control, LoopControl::Exit);
    assert!(file_clipboard.lock().unwrap().copied.is_empty());
    assert!(file_received.try_recv().is_err());
}

#[tokio::test]
async fn clipboard_cut_and_paste_are_selection_aware_and_undoable() {
    let (clipboard, state) = crate::clipboard::test_clipboard();
    let mut ui = LiveUi {
        clipboard,
        ..LiveUi::default()
    };
    let (writer, mut received) = mpsc::channel(8);
    ui.editor.insert_paste("keep CUT");
    for _ in 0..3 {
        ui.editor
            .handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT));
    }

    ui.handle_input(ctrl('x'), &writer, MAX_APPLICATION_FRAME_BYTES)
        .await
        .unwrap();
    assert_eq!(ui.editor.text(), "keep ");
    assert_eq!(state.lock().unwrap().copied, ["CUT"]);
    ui.handle_input(ctrl('z'), &writer, MAX_APPLICATION_FRAME_BYTES)
        .await
        .unwrap();
    assert_eq!(ui.editor.text(), "keep CUT");

    state
        .lock()
        .unwrap()
        .pastes
        .push_back(Ok("paste\u{1b}\ntext".into()));
    ui.handle_input(ctrl('v'), &writer, MAX_APPLICATION_FRAME_BYTES)
        .await
        .unwrap();
    assert_eq!(ui.editor.text(), "keep paste\ntext");
    assert!(
        ui.notice
            .as_deref()
            .is_some_and(|notice| notice.contains("Ignored 1 unsafe"))
    );
    assert!(received.try_recv().is_err());
}

#[tokio::test]
async fn failed_cut_preserves_the_selected_draft() {
    let (clipboard, state) = crate::clipboard::test_clipboard();
    state.lock().unwrap().copy_error = Some(crate::clipboard::ClipboardError::CopyFailed);
    let mut ui = LiveUi {
        clipboard,
        ..LiveUi::default()
    };
    let (writer, mut received) = mpsc::channel(8);
    ui.editor.insert_paste("preserve");
    ui.editor
        .handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT));

    ui.handle_input(ctrl('x'), &writer, MAX_APPLICATION_FRAME_BYTES)
        .await
        .unwrap();
    assert_eq!(ui.editor.text(), "preserve");
    assert_eq!(ui.editor.selection_range(), Some(0..8));
    let control = ui
        .handle_input(ctrl('c'), &writer, MAX_APPLICATION_FRAME_BYTES)
        .await
        .unwrap();
    assert_eq!(control, LoopControl::Continue);
    assert_eq!(ui.editor.text(), "preserve");
    assert_eq!(ui.editor.selection_range(), Some(0..8));
    assert!(
        ui.notice
            .as_deref()
            .is_some_and(|notice| notice.contains("Could not copy selection"))
    );
    assert!(received.try_recv().is_err());
}

#[test]
fn application_bindings_cannot_shadow_fixed_composer_editing() {
    for chord in [
        "Shift+Left",
        "Ctrl+Shift+Home",
        "Alt+Left",
        "Alt+A",
        "Ctrl+W",
        "Ctrl+U",
        "Ctrl+K",
        "Ctrl+Z",
        "Ctrl+Y",
        "Ctrl+Shift+Z",
        "Ctrl+X",
        "Ctrl+V",
        "Shift+Delete",
    ] {
        let json = serde_json::json!({"history.open": [chord]}).to_string();
        assert!(Bindings::from_json(&json).is_err(), "{chord}");
    }
}

#[tokio::test]
async fn contextual_help_preserves_theme_preview_and_routes_ctrl_c_to_its_owner() {
    let mut ui = LiveUi::default();
    ui.editor.insert_paste("preserved draft");
    ui.theme_picker = Some(ThemePicker::new(ui.theme.active));
    let (writer, mut received) = mpsc::channel(8);
    let committed = ui.theme.active.name.clone();
    ui.handle_input(ctrl('g'), &writer, MAX_APPLICATION_FRAME_BYTES)
        .await
        .unwrap();
    assert!(ui.key_help.is_some());
    for (width, height) in [(30, 9), (80, 24), (160, 40)] {
        let text = draw(&mut ui, width, height);
        assert!(text.contains("Keys"));
    }
    let control = ui
        .handle_input(ctrl('c'), &writer, MAX_APPLICATION_FRAME_BYTES)
        .await
        .unwrap();
    assert_eq!(control, LoopControl::Continue);
    assert!(ui.key_help.is_none());
    assert!(ui.theme_picker.is_none());
    assert_eq!(ui.theme.active.name, committed);
    assert_eq!(ui.editor.text(), "preserved draft");
    assert!(received.try_recv().is_err());
}

#[tokio::test]
async fn help_cannot_approve_obscured_trust_but_can_deny_it() {
    let mut ui = LiveUi::default();
    ui.state.view_status = ViewStatus::WaitingForTrust;
    ui.state.pending_trust_request_id = Some("trust-one".into());
    ui.state.pending_trust_project_path = Some("/project".into());
    let (writer, mut received) = mpsc::channel(8);
    draw(&mut ui, 80, 24);
    ui.handle_input(ctrl('g'), &writer, MAX_APPLICATION_FRAME_BYTES)
        .await
        .unwrap();
    draw(&mut ui, 80, 24);
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)),
        &writer,
        MAX_APPLICATION_FRAME_BYTES,
    )
    .await
    .unwrap();
    assert!(received.try_recv().is_err());
    assert_eq!(
        ui.state.pending_trust_request_id.as_deref(),
        Some("trust-one")
    );
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE)),
        &writer,
        MAX_APPLICATION_FRAME_BYTES,
    )
    .await
    .unwrap();
    let WriterMessage::Frame { payload, .. } = received.try_recv().unwrap() else {
        panic!("frame")
    };
    let value: serde_json::Value = serde_json::from_slice(&payload).unwrap();
    assert_eq!(value["trusted"], false);
    assert!(ui.key_help.is_none());
}

#[tokio::test]
async fn large_paste_submits_raw_text_and_keeps_only_local_compact_echo() {
    let mut ui = configured(r#"{"prompt.submit":["f3"]}"#);
    let raw = format!("{}\nexact end", "界🙂".repeat(1100));
    ui.editor.insert_paste(&raw);
    assert!(ui.editor.compact_text().contains("Pasted content"));
    let (writer, mut received) = mpsc::channel(8);
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE)),
        &writer,
        MAX_APPLICATION_FRAME_BYTES,
    )
    .await
    .unwrap();
    let WriterMessage::Frame { payload, .. } = received.try_recv().unwrap() else {
        panic!("frame")
    };
    let value: serde_json::Value = serde_json::from_slice(&payload).unwrap();
    assert_eq!(value["prompt"], raw);
    assert_eq!(ui.state.transcript.latest_user_text(), Some(raw.as_str()));
    assert!(
        ui.state.transcript.entries()[0]
            .display_content()
            .contains("Pasted content")
    );
    assert!(!ui.editor.has_folds());
}

#[tokio::test]
async fn update_guidance_preserves_draft_and_performs_no_rpc() {
    let mut ui = LiveUi::default();
    let (writer, mut received) = mpsc::channel(8);
    for command in ["/update", "/update check", "/update install"] {
        ui.key_help = None;
        ui.editor.restore_prompt(command);
        let control = ui
            .handle_input(
                Input::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
                &writer,
                MAX_APPLICATION_FRAME_BYTES,
            )
            .await
            .unwrap();
        assert_eq!(control, LoopControl::Continue);
        assert_eq!(ui.editor.text(), command);
        assert!(
            ui.notice
                .as_deref()
                .is_some_and(|text| text.contains("wisp update --check"))
        );
        assert!(received.try_recv().is_err());
        let text = draw(&mut ui, 80, 24);
        assert!(text.contains("Update instructions"));
        let text = all_help_text(&mut ui, 80, 24);
        assert!(text.contains("matching the updated Python"));
        assert!(text.contains("relaunching"));
    }
}

#[tokio::test]
async fn remapped_submit_completes_partial_command_before_execution() {
    let mut ui = configured(r#"{"prompt.submit":["f3"]}"#);
    ui.editor.insert_paste("/the");
    let (writer, mut received) = mpsc::channel(8);
    draw(&mut ui, 80, 24);
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE)),
        &writer,
        MAX_APPLICATION_FRAME_BYTES,
    )
    .await
    .unwrap();
    assert_eq!(ui.editor.text(), "/theme ");
    assert!(ui.theme_picker.is_none());
    assert!(received.try_recv().is_err());
    draw(&mut ui, 80, 24);
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE)),
        &writer,
        MAX_APPLICATION_FRAME_BYTES,
    )
    .await
    .unwrap();
    assert!(ui.theme_picker.is_some());
    assert!(received.try_recv().is_err());
}

#[tokio::test]
async fn custom_theme_enter_does_not_steal_completion_activation() {
    let mut ui = configured(r#"{"theme.toggle":["enter"],"prompt.submit":["f3"]}"#);
    let original = ui.theme.active.name.clone();
    let (writer, mut received) = mpsc::channel(8);
    ui.editor.insert_paste("/the");
    draw(&mut ui, 80, 24);
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        &writer,
        MAX_APPLICATION_FRAME_BYTES,
    )
    .await
    .unwrap();
    assert_eq!(ui.editor.text(), "/theme ");
    assert_eq!(ui.theme.active.name, original);
    // Exact command completion also retains its local Enter action.
    ui.editor.restore_prompt("/theme");
    draw(&mut ui, 80, 24);
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        &writer,
        MAX_APPLICATION_FRAME_BYTES,
    )
    .await
    .unwrap();
    assert!(ui.theme_picker.is_some());
    assert_eq!(ui.theme.active.name, original);
    assert!(received.try_recv().is_err());
}

#[tokio::test]
async fn help_recalls_expired_notices() {
    let mut ui = LiveUi::default();
    let (writer, mut received) = mpsc::channel(8);
    ui.editor.insert_paste("preserved draft");
    ui.notice = Some("Reconnect \x1b]52;\u{202e}server".into());
    draw(&mut ui, 80, 24);
    draw(&mut ui, 80, 24);
    ui.expire_notice(ui.notice_deadline().unwrap());
    assert!(ui.notice.is_none());
    ui.notice = Some("Latest warning".into());
    draw(&mut ui, 80, 24);
    ui.expire_notice(ui.notice_deadline().unwrap());
    ui.handle_input(ctrl('g'), &writer, 8192).await.unwrap();
    assert!(draw(&mut ui, 80, 24).contains("h notices"));
    let key = |code| Input::Key(KeyEvent::new(code, KeyModifiers::NONE));
    ui.handle_input(key(KeyCode::Char('h')), &writer, 8192)
        .await
        .unwrap();
    let history = all_help_text(&mut ui, 30, 9);
    assert_eq!(history.matches("Reconnect").count(), 1, "{history}");
    assert!(history.find("Latest warning").unwrap() < history.find("Reconnect").unwrap());
    assert!(!history.contains(['\x1b', '\u{202e}']));
    ui.handle_input(key(KeyCode::Char('h')), &writer, 8192)
        .await
        .unwrap();
    assert!(draw(&mut ui, 80, 24).contains("Keys"));
    ui.handle_input(key(KeyCode::Esc), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(ui.editor.text(), "preserved draft");
    assert!(received.try_recv().is_err());
    ui.reset_transcript_presentation();
    assert!(ui.recent_notices.is_empty());
}

#[test]
fn persistent_warning_stays_in_order() {
    let mut ui = LiveUi::default();
    ui.state.context.compaction_notice = Some("Compaction failed".into());
    ui.state.context.compaction_notice_is_warning = true;
    draw(&mut ui, 80, 24);
    ui.notice = Some("New notice".into());
    draw(&mut ui, 80, 24);
    ui.expire_notice(ui.notice_deadline().unwrap());
    draw(&mut ui, 80, 24);
    assert_eq!(ui.recent_notices, ["New notice", "Compaction failed"]);
}

#[test]
fn minimum_size_help_scrolls_all_rows_of_long_alias_lists() {
    let mut ui = configured(
        r#"{"history.open":["ctrl+alt+shift+f1","ctrl+alt+shift+f2","ctrl+alt+shift+f3","ctrl+alt+shift+f4","ctrl+alt+shift+f5","ctrl+alt+shift+f6","ctrl+alt+shift+f7","ctrl+alt+shift+f8"]}"#,
    );
    ui.key_help = Some(key_help::KeyHelp::new(key_help::Owner::Composer));
    draw(&mut ui, 30, 9);
    let rows = ui.key_help.as_ref().unwrap().rendered_rows;
    assert!(
        rows > ui
            .key_help
            .as_ref()
            .unwrap()
            .rows(&ui.bindings, false)
            .len()
    );
    let seen = all_help_text(&mut ui, 30, 9);
    assert!(seen.contains("Ctrl+Alt+Shift+F8"));
    assert!(seen.contains("Open prompt history"));
    assert!(seen.contains("Backend test"));
}

// Read each painted visual row once, excluding borders and right-hand padding.
fn all_help_text(ui: &mut LiveUi, width: u16, height: u16) -> String {
    draw(ui, width, height);
    let body = top_bar::split(ratatui::layout::Rect::new(0, 0, width, height)).1;
    let area = ui::overlay_area(body).unwrap();
    let start = usize::from(area.y + 1) * usize::from(width) + usize::from(area.x + 1);
    let rows = ui.key_help.as_ref().unwrap().rendered_rows;
    let mut text = String::new();
    for offset in 0..rows {
        ui.key_help.as_mut().unwrap().scroll.offset = offset;
        let screen = draw(ui, width, height);
        let row = screen
            .chars()
            .skip(start)
            .take(usize::from(area.width - 2))
            .collect::<String>();
        text.push_str(row.trim_end());
    }
    text
}

#[tokio::test]
async fn rebound_browse_enter_keeps_fixed_detail_activation() {
    let mut ui = configured(r#"{"prompt.submit":["ctrl+enter"],"transcript.browse":["enter"]}"#);
    let BackendEvent::ToolCall(call) = BackendEvent::from_projection_value(&serde_json::json!({
        "type": "tool.call", "call_id": "edit-one", "name": "edit",
        "arguments": {"path": "file.txt", "edits": [{"oldText": "old\n", "newText": "new\n"}]}
    }))
    .unwrap() else {
        panic!("tool call")
    };
    let id = ui.state.transcript.observe_tool_call(call);
    let BackendEvent::ToolResult(result) =
        BackendEvent::from_projection_value(&serde_json::json!({
            "type": "tool.result", "message_entry_id": null, "call_id": "edit-one", "name": "edit",
            "output": "Applied 1 edit", "is_error": false
        }))
        .unwrap()
    else {
        panic!("tool result")
    };
    ui.state.transcript.observe_tool_result(*result);
    draw(&mut ui, 80, 24);
    ui.browse_selected = Some(BrowseTarget::Entry(id));
    let (writer, mut received) = mpsc::channel(8);
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        &writer,
        MAX_APPLICATION_FRAME_BYTES,
    )
    .await
    .unwrap();
    assert!(ui.detail_view.is_open());
    for key in [KeyCode::Char('s'), KeyCode::Char('c')] {
        ui.handle_input(
            Input::Key(KeyEvent::new(key, KeyModifiers::NONE)),
            &writer,
            MAX_APPLICATION_FRAME_BYTES,
        )
        .await
        .unwrap();
    }
    assert!(ui.detail_view.review.split);
    assert!(ui.detail_view.review.context);
    draw(&mut ui, 120, 30);
    draw(&mut ui, 40, 15);
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        &writer,
        MAX_APPLICATION_FRAME_BYTES,
    )
    .await
    .unwrap();
    assert!(!ui.detail_view.is_open());
    assert!(received.try_recv().is_err());
}

#[test]
fn help_leads_with_its_owner() {
    use key_help::{KeyHelp, Owner};
    let bindings = Bindings::default();
    let shortcut = bindings.help_entries()[0].description;
    let cases = [
        (Owner::Composer, "Editor:"),
        (Owner::Browse, "Browse:"),
        (Owner::Files, "Files:"),
        (Owner::Completion, "Completion:"),
        (Owner::Overlay(OverlayKind::GitDiff), "Diff:"),
        (Owner::Overlay(OverlayKind::Connection), "Connections:"),
        (Owner::Overlay(OverlayKind::Model), "Models:"),
        (Owner::Overlay(OverlayKind::Theme), "Themes:"),
        (Owner::Overlay(OverlayKind::Logo), "Startup logos:"),
        (Owner::Overlay(OverlayKind::PromptHistory), "History:"),
        (Owner::Overlay(OverlayKind::SessionTree), "Tree:"),
        (Owner::Overlay(OverlayKind::Session), "Sessions:"),
        (Owner::Overlay(OverlayKind::Discovery), "Skills/MCP:"),
        (Owner::Overlay(OverlayKind::Queue), "Queues:"),
        (
            Owner::Overlay(OverlayKind::Context),
            "Up/Down/Page/Home/End scroll",
        ),
        (
            Owner::Overlay(OverlayKind::Help),
            "Up/Down/Page/Home/End scroll",
        ),
        (Owner::Overlay(OverlayKind::SidePanel), "Side panel:"),
        (Owner::Overlay(OverlayKind::Detail), "Details:"),
        (
            Owner::Decision(RenderedDecisionContext::Approval(
                "call".into(),
                &[approval::Choice::Once, approval::Choice::Deny],
            )),
            "Approval:",
        ),
        (
            Owner::Decision(RenderedDecisionContext::Trust("request".into())),
            "Project trust:",
        ),
    ];
    for (owner, lead) in cases {
        let decision = matches!(owner, Owner::Decision(_));
        let rows = KeyHelp::new(owner)
            .rows(&bindings, false)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        assert!(rows[1].starts_with(lead), "{lead}: {rows:?}");
        let lists_shortcuts = rows.iter().any(|row| row.ends_with(shortcut));
        assert_eq!(lists_shortcuts, !decision, "{lead}: {rows:?}");
    }
}

fn press(code: KeyCode, modifiers: KeyModifiers) -> Input {
    Input::Key(KeyEvent::new(code, modifiers))
}

#[tokio::test]
async fn help_holds_global_shortcuts() {
    let (writer, mut receiver) = mpsc::channel(8);
    for (code, modifiers) in [
        (KeyCode::Char('t'), KeyModifiers::ALT),
        (KeyCode::F(8), KeyModifiers::NONE),
        (KeyCode::Char('t'), KeyModifiers::CONTROL),
        (KeyCode::F(9), KeyModifiers::NONE),
    ] {
        let mut ui = configured(r#"{"theme.toggle":["alt+t"],"queue.manage":["f9"]}"#);
        ui.state.selected_session = Some(reducer::SessionIdentity {
            session_id: "session".into(),
            session_path: "/sessions/session.jsonl".into(),
            session_name: None,
        });
        ui.command_help = Some(Help::default());
        let theme = ui.theme.active.name.clone();
        ui.handle_input(press(code, modifiers), &writer, MAX_APPLICATION_FRAME_BYTES)
            .await
            .unwrap();
        assert_eq!(ui.theme.active.name, theme, "{code:?}");
        assert!(!ui.side_panel.overlay_open(), "{code:?}");
        assert!(ui.queue_view.is_none(), "{code:?}");
        assert!(receiver.try_recv().is_err(), "{code:?}");
    }
}

#[tokio::test]
async fn idle_escape_does_not_quit() {
    let (writer, _receiver) = mpsc::channel(8);
    let mut ui = LiveUi::default();
    let escape = ui
        .handle_input(
            press(KeyCode::Esc, KeyModifiers::NONE),
            &writer,
            MAX_APPLICATION_FRAME_BYTES,
        )
        .await
        .unwrap();
    assert_eq!(escape, LoopControl::Continue);
    let interrupt = ui
        .handle_input(ctrl('c'), &writer, MAX_APPLICATION_FRAME_BYTES)
        .await
        .unwrap();
    assert_eq!(interrupt, LoopControl::Exit);
}

#[tokio::test]
async fn plain_j_types_and_renders() {
    let (writer, _receiver) = mpsc::channel(8);
    let mut ui = LiveUi {
        render_pending: false,
        ..LiveUi::default()
    };
    ui.handle_input(
        press(KeyCode::Char('j'), KeyModifiers::NONE),
        &writer,
        MAX_APPLICATION_FRAME_BYTES,
    )
    .await
    .unwrap();
    assert_eq!(ui.editor.text(), "j");
    assert!(ui.render_pending);
}

#[tokio::test]
async fn idle_paste_renders() {
    let (writer, _receiver) = mpsc::channel(8);
    let mut ui = LiveUi {
        render_pending: false,
        ..LiveUi::default()
    };
    ui.handle_input(
        Input::Paste("abc".into()),
        &writer,
        MAX_APPLICATION_FRAME_BYTES,
    )
    .await
    .unwrap();
    assert_eq!(ui.editor.text(), "abc");
    assert!(ui.render_pending);
}

#[tokio::test]
async fn browse_paste_is_ignored() {
    let (writer, _receiver) = mpsc::channel(8);
    let mut ui = LiveUi::default();
    ui.state.transcript.append_prompt("earlier".into());
    ui.browse_selected = ui
        .state
        .transcript
        .latest_user_entry()
        .map(BrowseTarget::Entry);
    ui.handle_input(
        Input::Paste("abc".into()),
        &writer,
        MAX_APPLICATION_FRAME_BYTES,
    )
    .await
    .unwrap();
    assert_eq!(ui.editor.text(), "");
}

#[tokio::test]
async fn busy_paste_explains_why() {
    let (writer, _receiver) = mpsc::channel(8);
    let mut ui = LiveUi {
        render_pending: false,
        ..LiveUi::default()
    };
    ui.state.current_command = Some(reducer::ActiveCommand {
        id: "prompt-1".into(),
        command_type: reducer::ActiveCommandType::Prompt,
    });
    ui.state.view_status = ViewStatus::Running;
    ui.handle_input(
        Input::Paste("abc".into()),
        &writer,
        MAX_APPLICATION_FRAME_BYTES,
    )
    .await
    .unwrap();
    assert_eq!(
        ui.notice.as_deref(),
        Some("Prompt input is unavailable while Wisp is busy.")
    );
    assert!(ui.render_pending);
}

#[tokio::test]
async fn shortcuts_request_a_frame() {
    let (writer, _receiver) = mpsc::channel(8);
    let cases = [
        ("focus panel", press(KeyCode::F(8), KeyModifiers::NONE)),
        ("toggle panel", ctrl('b')),
        ("newline", press(KeyCode::Enter, KeyModifiers::SHIFT)),
        ("redraw", Input::Redraw),
    ];
    for (name, input) in cases {
        let mut ui = LiveUi {
            render_pending: false,
            ..LiveUi::default()
        };
        ui.handle_input(input, &writer, MAX_APPLICATION_FRAME_BYTES)
            .await
            .unwrap();
        assert!(ui.render_pending, "{name}");
    }
}

#[test]
fn attach_shell_output_default_binding_and_override() {
    let alt_s = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::ALT);
    let defaults = Bindings::default();
    assert_eq!(
        defaults.action(alt_s),
        Some(keybindings::Action::AttachShellOutput)
    );
    assert_eq!(
        keybindings::Action::AttachShellOutput.id(),
        "shell.attach_output"
    );

    let overridden = Bindings::from_json(r#"{"history.open":["alt+s"]}"#).unwrap();
    assert_eq!(overridden.action(alt_s), Some(keybindings::Action::History));
    assert_ne!(
        overridden.action(alt_s),
        Some(keybindings::Action::AttachShellOutput)
    );
}
