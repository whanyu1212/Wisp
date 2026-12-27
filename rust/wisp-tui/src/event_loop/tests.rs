use super::*;
use crate::{
    PendingApproval, ViewStatus,
    color_depth::ColorDepth,
    external_editor::EditorRequest,
    reducer::{ActiveCommand, ActiveCommandType, InteractionStatus, MessageContentKind},
    theme::{self, MotionMode},
    tool_detail::ToolDetailSource,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::backend::TestBackend;
use serde_json::json;
use std::sync::Arc;
use tokio::sync::Semaphore;

fn key(code: KeyCode) -> Input {
    Input::Key(KeyEvent::new(code, KeyModifiers::NONE))
}
fn connection() -> ConnectionInfo {
    ConnectionInfo {
        backend_version: "test".into(),
    }
}
fn queued_input(input: Input) -> QueuedInput {
    QueuedInput {
        input,
        read_at: std::time::Instant::now(),
    }
}
fn active_ui() -> LiveUi {
    let mut ui = LiveUi::default();
    ui.state.view_status = ViewStatus::Running;
    ui.state.interaction_status = InteractionStatus::Running;
    ui.state.current_command = Some(ActiveCommand {
        id: "prompt-1".into(),
        command_type: ActiveCommandType::Prompt,
    });
    ui
}
fn approval(id: &str) -> UiAction {
    UiAction::BackendEvent(BackendEvent::ToolApprovalRequested(PendingApproval {
        call_id: id.into(),
        name: "shell".into(),
        arguments: json!({}),
        detail_source: ToolDetailSource::None,
        safety: "command".into(),
        grants_allowed: true,
        session_only_yolo: false,
        command_prefix: None,
        prompt_reason: None,
        outside_sandbox: false,
        inspection: None,
    }))
}
fn draw(ui: &mut LiveUi) {
    ui.draw(
        &mut Terminal::new(TestBackend::new(100, 24)).unwrap(),
        &connection(),
    )
    .unwrap();
}
fn delta(text: &str) -> BackendEvent {
    BackendEvent::MessageDelta {
        turn: 1,
        delta: text.into(),
        content_kind: MessageContentKind::Text,
    }
}
async fn queued(event: BackendEvent, budget: &Arc<Semaphore>) -> QueuedEvent {
    QueuedEvent {
        event,
        _wire_bytes: budget.clone().acquire_owned().await.unwrap(),
    }
}

impl InterruptSource for mpsc::Receiver<()> {
    async fn receive(&mut self) -> Result<(), Error> {
        self.recv().await.ok_or(Error::ReaderStopped)
    }
}

#[tokio::test(start_paused = true)]
async fn external_interrupt_includes_reserved_completion_but_not_later_output() {
    for reserved_resolution in [false, true] {
        let (writer, mut commands) = mpsc::channel(16);
        let mut ui = active_ui();
        ui.dispatch(
            UiAction::BackendEvent(BackendEvent::MessageStarted { turn: 1 }),
            &writer,
            8192,
        )
        .await
        .unwrap();
        ui.dispatch(approval("old"), &writer, 8192).await.unwrap();
        draw(&mut ui);
        let budget = Arc::new(Semaphore::new(64));
        let (events_tx, mut events) = mpsc::channel(64);
        for _ in 0..63 {
            events_tx
                .send(queued(delta("x"), &budget).await)
                .await
                .unwrap();
        }
        let resolution = queued(
            BackendEvent::CommandFinished {
                command_id: "prompt-1".into(),
                command_type: "prompt".into(),
                ok: true,
                error: None,
            },
            &budget,
        )
        .await;
        let reserved = if reserved_resolution {
            Some((events_tx.clone().reserve_owned().await.unwrap(), resolution))
        } else {
            events_tx.send(resolution).await.unwrap();
            None
        };
        let producer = tokio::spawn(async move {
            if let Some((slot, resolution)) = reserved {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                slot.send(resolution);
            }
            for _ in 0..2048 {
                if events_tx
                    .send(queued(delta("y"), &budget).await)
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        let (signal_tx, mut signals) = mpsc::channel(1);
        signal_tx.send(()).await.unwrap();
        let (input_tx, mut inputs) = mpsc::channel(16);
        input_tx
            .send(queued_input(Input::Error(std::io::Error::other(
                "test stop",
            ))))
            .await
            .unwrap();
        let mut ready_event = None;
        let mut reader = None;
        let mut writer_outcome = None;
        let result = run_with_interrupts(
            &mut ui,
            &mut Terminal::new(TestBackend::new(100, 24)).unwrap(),
            &connection(),
            Sources {
                events: &mut events,
                ready_event: &mut ready_event,
                inputs: &mut inputs,
                reader: &mut reader,
                writer: &mut writer_outcome,
            },
            &writer,
            8192,
            &mut signals,
        )
        .await;

        assert!(matches!(result, Ok(Exit::User)));
        while let Ok(message) = commands.try_recv() {
            let WriterMessage::Frame { payload, .. } = message else {
                panic!("unexpected close")
            };
            let command: serde_json::Value = serde_json::from_slice(&payload).unwrap();
            assert_eq!(
                command["type"], "get_session_stats",
                "unexpected command: {command}"
            );
        }
        assert!(
            !producer.is_finished(),
            "later output must not extend the interrupt barrier"
        );
        assert!(ui.state.latest_assistant_text().unwrap().len() <= 127);
        producer.abort();
        let _ = producer.await;
    }
}

#[tokio::test]
async fn external_interrupt_waits_for_admitted_completion_before_acting() {
    for decision in [
        approval("old"),
        UiAction::BackendEvent(BackendEvent::TrustRequested {
            request_id: "old".into(),
            project_path: "/project".into(),
        }),
    ] {
        let (writer, mut commands) = mpsc::channel(16);
        let mut ui = active_ui();
        ui.dispatch(decision, &writer, 8192).await.unwrap();
        draw(&mut ui);
        let budget = Arc::new(Semaphore::new(64));
        let (events_tx, mut events) = mpsc::channel(64);
        let mut ready_event = Some(queued(delta("held"), &budget).await);
        for _ in 0..16 {
            events_tx
                .send(queued(delta("prefix"), &budget).await)
                .await
                .unwrap();
        }
        events_tx
            .send(
                queued(
                    BackendEvent::CommandFinished {
                        command_id: "prompt-1".into(),
                        command_type: "prompt".into(),
                        ok: true,
                        error: None,
                    },
                    &budget,
                )
                .await,
            )
            .await
            .unwrap();
        let (signal_tx, mut signals) = mpsc::channel(1);
        signal_tx.send(()).await.unwrap();
        let (input_tx, mut inputs) = mpsc::channel(16);
        input_tx
            .send(queued_input(Input::Paste(
                "must wait for the signal".into(),
            )))
            .await
            .unwrap();
        let mut reader = None;
        let mut writer_outcome = None;
        let result = run_with_interrupts(
            &mut ui,
            &mut Terminal::new(TestBackend::new(100, 24)).unwrap(),
            &connection(),
            Sources {
                events: &mut events,
                ready_event: &mut ready_event,
                inputs: &mut inputs,
                reader: &mut reader,
                writer: &mut writer_outcome,
            },
            &writer,
            8192,
            &mut signals,
        )
        .await;

        assert!(matches!(result, Ok(Exit::User)));
        while let Ok(message) = commands.try_recv() {
            let WriterMessage::Frame { payload, .. } = message else {
                panic!("unexpected close")
            };
            let command: serde_json::Value = serde_json::from_slice(&payload).unwrap();
            assert_eq!(
                command["type"], "get_session_stats",
                "unexpected command: {command}"
            );
        }
        assert!(ui.current_decision_context().is_none());
        assert!(ui.editor.text().is_empty());
        assert!(ready_event.is_none());
        assert_eq!(budget.available_permits(), 64);
    }
}

#[tokio::test]
async fn reader_owns_escape_until_repaint() {
    let (writer, mut commands) = mpsc::channel(16);
    let mut ui = active_ui();
    ui.dispatch(approval("replacement"), &writer, 8192)
        .await
        .unwrap();
    let boundary = DecisionBoundary {
        leaving_approval_view: true,
        painted_at: None,
    };
    for code in [KeyCode::Esc, KeyCode::Char('n')] {
        if let Some(input) = boundary.capture(queued_input(key(code)), &ui, 0) {
            input.apply(&mut ui, &writer, 8192).await.unwrap();
        }
    }
    assert!(commands.try_recv().is_err());
    assert!(ui.state.pending_approval.is_some());
    let cancel = Input::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(boundary.capture(queued_input(cancel), &ui, 0).is_some());
}

#[tokio::test]
async fn queued_keys_cannot_approve_replacement() {
    let (writer, mut commands) = mpsc::channel(16);
    let mut ui = active_ui();
    ui.dispatch(approval("old"), &writer, 8192).await.unwrap();
    draw(&mut ui);
    ui.handle_input(key(KeyCode::Char('i')), &writer, 8192)
        .await
        .unwrap();
    draw(&mut ui);
    let (inputs_tx, mut inputs) = mpsc::channel(16);
    inputs_tx
        .send(queued_input(key(KeyCode::Down)))
        .await
        .unwrap();
    inputs_tx
        .send(queued_input(key(KeyCode::Char('y'))))
        .await
        .unwrap();
    drop(inputs_tx);
    let (_events_tx, mut events) = mpsc::channel(16);
    let UiAction::BackendEvent(replacement) = approval("new") else {
        unreachable!()
    };
    let mut ready_event = Some(queued(replacement, &Arc::new(Semaphore::new(1))).await);
    let (_signal_tx, mut signals) = mpsc::channel(1);
    let result = run_with_interrupts(
        &mut ui,
        &mut Terminal::new(TestBackend::new(100, 24)).unwrap(),
        &connection(),
        Sources {
            events: &mut events,
            ready_event: &mut ready_event,
            inputs: &mut inputs,
            reader: &mut None,
            writer: &mut None,
        },
        &writer,
        8192,
        &mut signals,
    )
    .await;
    assert!(matches!(result, Ok(Exit::User)));
    assert!(commands.try_recv().is_err());
    assert_eq!(ui.state.pending_approval.unwrap().call_id, "new");
}

#[tokio::test]
async fn resolution_closes_inspection() {
    let (writer, mut commands) = mpsc::channel(16);
    let mut ui = active_ui();
    ui.editor.insert_paste("draft");
    ui.dispatch(approval("old"), &writer, 8192).await.unwrap();
    draw(&mut ui);
    ui.handle_input(key(KeyCode::Char('i')), &writer, 8192)
        .await
        .unwrap();
    draw(&mut ui);
    let escape = PendingInput::capture(key(KeyCode::Esc), &ui, 1);
    let resolved = BackendEvent::from_projection_value(&json!({
        "type":"tool.approval.resolved", "call_id":"old", "name":"shell", "approved":false
    }))
    .unwrap();
    ui.dispatch(UiAction::BackendEvent(resolved), &writer, 8192)
        .await
        .unwrap();
    escape.apply(&mut ui, &writer, 8192).await.unwrap();
    assert_eq!(
        ui.notice.as_deref(),
        Some("Request expired. No decision sent.")
    );
    assert!(ui.approval_view.is_none());
    assert!(ui.state.pending_approval.is_none());
    assert_eq!(ui.editor.text(), "draft");
    assert!(commands.try_recv().is_err());
}

#[tokio::test]
async fn approval_views_expire_on_replacement() {
    let (writer, mut commands) = mpsc::channel(16);
    for (view, id) in [
        ('i', "old"),
        ('i', "replacement"),
        ('f', "old"),
        ('f', "replacement"),
    ] {
        let mut ui = active_ui();
        ui.dispatch(approval("old"), &writer, 8192).await.unwrap();
        draw(&mut ui);
        let opener = PendingInput::capture(key(KeyCode::Char(view)), &ui, 1);
        ui.handle_input(key(KeyCode::Char(view)), &writer, 8192)
            .await
            .unwrap();
        ui.handle_input(Input::Paste("different approach".into()), &writer, 8192)
            .await
            .unwrap();
        draw(&mut ui);
        assert!(ui.approval_view.is_some());
        let keys = [
            KeyCode::Esc,
            KeyCode::Char('n'),
            KeyCode::Enter,
            KeyCode::Char('y'),
        ]
        .map(|code| PendingInput::capture(key(code), &ui, 1));
        ui.dispatch(approval(id), &writer, 8192).await.unwrap();
        assert!(ui.approval_view.is_none());
        ui.handle_input(key(KeyCode::Char('1')), &writer, 8192)
            .await
            .unwrap();
        draw(&mut ui);
        for input in keys {
            input.apply(&mut ui, &writer, 8192).await.unwrap();
        }
        opener.apply(&mut ui, &writer, 8192).await.unwrap();
        assert!(ui.approval_view.is_none());
        assert!(commands.try_recv().is_err());
        assert_eq!(ui.state.pending_approval.as_ref().unwrap().call_id, id);
    }
}

#[tokio::test]
async fn replacement_approval_cannot_use_a_key_captured_before_redraw() {
    let (writer, mut commands) = mpsc::channel(16);
    let mut ui = active_ui();
    ui.dispatch(approval("old"), &writer, 8192).await.unwrap();
    draw(&mut ui);
    let pending = PendingInput::capture(key(KeyCode::Char('y')), &ui, 16);
    ui.dispatch(approval("replacement"), &writer, 8192)
        .await
        .unwrap();
    draw(&mut ui);
    pending.apply(&mut ui, &writer, 8192).await.unwrap();
    assert!(commands.try_recv().is_err());
    assert_eq!(
        ui.state.pending_approval.as_ref().unwrap().call_id,
        "replacement"
    );
    PendingInput::capture(key(KeyCode::Char('y')), &ui, 0)
        .apply(&mut ui, &writer, 8192)
        .await
        .unwrap();
    let WriterMessage::Frame { payload, .. } = commands.try_recv().unwrap() else {
        panic!("approval frame")
    };
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&payload).unwrap()["call_id"],
        "replacement"
    );
}

#[tokio::test]
async fn buffered_denial_digit_cannot_save_a_replacement_prefix() {
    let (writer, mut commands) = mpsc::channel(16);
    let mut ui = active_ui();
    let shell = |id: &str, prefix: Option<&str>| {
        let UiAction::BackendEvent(BackendEvent::ToolApprovalRequested(mut request)) = approval(id)
        else {
            unreachable!()
        };
        request.name = "bash".into();
        request.arguments = serde_json::json!({"command":"cargo test"});
        request.command_prefix = prefix.map(str::to_owned);
        UiAction::BackendEvent(BackendEvent::ToolApprovalRequested(request))
    };
    ui.dispatch(shell("first", None), &writer, 8192)
        .await
        .unwrap();
    draw(&mut ui);
    ui.handle_input(key(KeyCode::Char('x')), &writer, 8192)
        .await
        .unwrap();
    assert!(ui.notice.is_some());
    let deny = PendingInput::capture(key(KeyCode::Char('2')), &ui, 1);
    ui.dispatch(shell("second", Some("cargo test")), &writer, 8192)
        .await
        .unwrap();
    assert!(ui.notice.is_none());
    draw(&mut ui);
    deny.apply(&mut ui, &writer, 8192).await.unwrap();
    assert!(commands.try_recv().is_err());
    assert_eq!(
        ui.state.pending_approval.as_ref().unwrap().call_id,
        "second"
    );
}

#[tokio::test]
async fn repaint_cannot_enable_a_buffered_prefix_grant() {
    let (writer, mut commands) = mpsc::channel(16);
    let mut ui = active_ui();
    let UiAction::BackendEvent(BackendEvent::ToolApprovalRequested(mut request)) = approval("call")
    else {
        unreachable!()
    };
    request.name = "bash".into();
    request.arguments = serde_json::json!({"command":"uv run pytest tests"});
    request.command_prefix = Some("uv run pytest".into());
    ui.dispatch(
        UiAction::BackendEvent(BackendEvent::ToolApprovalRequested(request)),
        &writer,
        8192,
    )
    .await
    .unwrap();
    for _ in 0..2 {
        ui.handle_input(key(KeyCode::Down), &writer, 8192)
            .await
            .unwrap();
    }
    ui.draw(
        &mut Terminal::new(TestBackend::new(30, 9)).unwrap(),
        &connection(),
    )
    .unwrap();
    assert!(!ui.rendered_prefix_visible);
    let keys = [KeyCode::Char('2'), KeyCode::Char('p'), KeyCode::Enter]
        .map(|code| PendingInput::capture(key(code), &ui, 1));
    draw(&mut ui);
    assert!(ui.rendered_prefix_visible);
    for input in keys {
        input.apply(&mut ui, &writer, 8192).await.unwrap();
        assert!(commands.try_recv().is_err());
    }
    ui.handle_input(key(KeyCode::Char('p')), &writer, 8192)
        .await
        .unwrap();
    assert!(commands.try_recv().is_ok());
}
#[tokio::test]
async fn focus_survives_queued_events() {
    let (writer, _commands) = mpsc::channel(16);
    let mut ui = active_ui();
    ui.dispatch(approval("old"), &writer, 8192).await.unwrap();
    draw(&mut ui);
    // An event dispatched between capture and apply replaces the decision, which drops
    // stale keys; a focus change is not tied to any view and must still be recorded.
    let pending = PendingInput::capture(Input::Focus(false), &ui, 16);
    ui.dispatch(approval("replacement"), &writer, 8192)
        .await
        .unwrap();
    draw(&mut ui);
    pending.apply(&mut ui, &writer, 8192).await.unwrap();
    assert!(ui.attention.focus_lost());
}

#[tokio::test]
async fn enter_captured_for_one_approval_cannot_confirm_its_replacement() {
    let (writer, mut commands) = mpsc::channel(16);
    let mut ui = active_ui();
    ui.dispatch(approval("old"), &writer, 8192).await.unwrap();
    draw(&mut ui);
    ui.handle_input(key(KeyCode::Down), &writer, 8192)
        .await
        .unwrap();
    draw(&mut ui);
    let pending = PendingInput::capture(key(KeyCode::Enter), &ui, 16);
    ui.dispatch(approval("replacement"), &writer, 8192)
        .await
        .unwrap();
    // Even with the same row highlighted and painted again for the replacement,
    // the captured Enter belongs to the old request.
    ui.handle_input(key(KeyCode::Down), &writer, 8192)
        .await
        .unwrap();
    draw(&mut ui);
    pending.apply(&mut ui, &writer, 8192).await.unwrap();
    assert!(commands.try_recv().is_err());
}

#[tokio::test]
async fn feedback_survives_parallel_output() {
    let (writer, mut commands) = mpsc::channel(16);
    let mut ui = active_ui();
    ui.dispatch(approval("call"), &writer, 8192).await.unwrap();
    draw(&mut ui);
    for (sequence, input) in [
        key(KeyCode::Char('f')),
        Input::Paste("ou need pnpm".into()),
        key(KeyCode::Enter),
    ]
    .into_iter()
    .enumerate()
    {
        let pending = PendingInput::capture(input, &ui, 1);
        let progress = BackendEvent::from_projection_value(&json!({
            "type":"tool.execution.progress", "call_id":"parallel", "name":"bash",
            "sequence":sequence + 1, "stdout_tail":"working", "stdout_bytes":7,
            "stderr_tail":"", "stderr_bytes":0
        }))
        .unwrap();
        ui.dispatch(UiAction::BackendEvent(progress), &writer, 8192)
            .await
            .unwrap();
        draw(&mut ui);
        assert!(commands.try_recv().is_err());
        pending.apply(&mut ui, &writer, 8192).await.unwrap();
        if sequence == 0 {
            ui.handle_input(key(KeyCode::Char('y')), &writer, 8192)
                .await
                .unwrap();
            assert!(commands.try_recv().is_err(), "y must be part of the reason");
        }
    }
    let WriterMessage::Frame { payload, .. } = commands.try_recv().unwrap() else {
        panic!("expected a denial")
    };
    let sent: serde_json::Value = serde_json::from_slice(&payload).unwrap();
    assert_eq!(sent["approved"], false);
    assert_eq!(sent["reason"], "User denied this call: you need pnpm");
}

#[tokio::test]
async fn decision_arrow_keys_survive_tool_output_during_the_same_decision() {
    let (writer, mut commands) = mpsc::channel(16);
    let mut ui = active_ui();
    ui.dispatch(approval("call-1"), &writer, 8192)
        .await
        .unwrap();
    draw(&mut ui);
    let pending = PendingInput::capture(key(KeyCode::Down), &ui, 16);
    let revision = ui.activation_revision;
    ui.dispatch(
        UiAction::BackendEvent(BackendEvent::MessageCompleted {
            turn: 2,
            content: "parallel tool output".into(),
            cost: None,
            output_tokens: None,
        }),
        &writer,
        8192,
    )
    .await
    .unwrap();
    assert_ne!(ui.activation_revision, revision);
    draw(&mut ui);
    pending.apply(&mut ui, &writer, 8192).await.unwrap();
    assert_eq!(ui.decision_choice, Some(0));
    assert!(commands.try_recv().is_err());
}

#[tokio::test]
async fn first_paint_does_not_authorize_an_already_captured_decision_or_picker_key() {
    let (writer, mut commands) = mpsc::channel(16);
    let mut ui = active_ui();
    ui.dispatch(approval("unseen"), &writer, 8192)
        .await
        .unwrap();
    let pending = PendingInput::capture(key(KeyCode::Char('y')), &ui, 16);
    draw(&mut ui);
    pending.apply(&mut ui, &writer, 8192).await.unwrap();
    assert!(commands.try_recv().is_err());

    let mut ui = LiveUi {
        theme_picker: Some(crate::ThemePicker::new(crate::theme::default_theme())),
        ..LiveUi::default()
    };
    let pending = PendingInput::capture(key(KeyCode::Enter), &ui, 16);
    draw(&mut ui);
    pending.apply(&mut ui, &writer, 8192).await.unwrap();
    assert!(
        ui.theme_picker.is_some(),
        "the newly painted theme must not be applied"
    );
}

#[tokio::test]
async fn ordinary_typing_and_paste_survive_unrelated_workflow_revision_changes() {
    for input in [key(KeyCode::Char('x')), Input::Paste("pasted draft".into())] {
        let (writer, _commands) = mpsc::channel(16);
        let mut ui = active_ui();
        let expected = match &input {
            Input::Paste(text) => text.clone(),
            _ => "x".into(),
        };
        let pending = PendingInput::capture(input, &ui, 16);
        ui.dispatch(
            UiAction::BackendEvent(BackendEvent::MessageCompleted {
                turn: 1,
                content: "tool output".into(),
                cost: None,
                output_tokens: None,
            }),
            &writer,
            8192,
        )
        .await
        .unwrap();
        draw(&mut ui);
        pending.apply(&mut ui, &writer, 8192).await.unwrap();
        assert_eq!(ui.editor.text(), expected);
    }
}

#[tokio::test]
async fn wheel_scroll_survives_workflow_revision_changes_during_a_run() {
    for raw in [false, true] {
        let (writer, _commands) = mpsc::channel(16);
        let mut ui = active_ui();
        ui.mouse_enabled = true;
        ui.state.transcript.start_message(1);
        ui.state
            .transcript
            .append_message_delta(1, &"earlier turn line\n".repeat(120));
        draw(&mut ui);
        assert!(ui.transcript_viewport.follows_tail());
        let area = ui.mouse_frame.as_ref().unwrap().conversation.transcript;
        let event = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollUp,
            column: area.x + 2,
            row: area.y + 2,
            modifiers: KeyModifiers::NONE,
        };
        let input = if raw {
            Input::Mouse(event)
        } else {
            Input::Scroll(mouse::Scroll { event, lines: -3 })
        };
        let pending = PendingInput::capture(input, &ui, 16);
        // Tool and turn events change the activation target; a wheel gesture
        // activates nothing and must still move the conversation.
        let revision = ui.activation_revision;
        ui.dispatch(
            UiAction::BackendEvent(BackendEvent::MessageCompleted {
                turn: 2,
                content: "tool output".into(),
                cost: None,
                output_tokens: None,
            }),
            &writer,
            8192,
        )
        .await
        .unwrap();
        draw(&mut ui);
        assert_ne!(ui.activation_revision, revision);
        pending.apply(&mut ui, &writer, 8192).await.unwrap();
        assert!(
            !ui.transcript_viewport.follows_tail(),
            "wheel input was dropped (raw mouse event: {raw})"
        );
    }
}

#[tokio::test]
async fn wheel_captured_before_an_approval_scrolls_without_reaching_the_decision() {
    let (writer, mut commands) = mpsc::channel(16);
    let mut ui = active_ui();
    ui.mouse_enabled = true;
    ui.state.transcript.start_message(1);
    ui.state
        .transcript
        .append_message_delta(1, &"earlier turn line\n".repeat(120));
    draw(&mut ui);
    let area = ui.mouse_frame.as_ref().unwrap().conversation.transcript;
    let pending = PendingInput::capture(
        Input::Scroll(mouse::Scroll {
            event: crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::ScrollUp,
                column: area.x + 2,
                row: area.y + 2,
                modifiers: KeyModifiers::NONE,
            },
            lines: -3,
        }),
        &ui,
        16,
    );
    ui.dispatch(approval("call-1"), &writer, 8192)
        .await
        .unwrap();
    draw(&mut ui);
    assert_eq!(ui.state.view_status, ViewStatus::WaitingForApproval);
    pending.apply(&mut ui, &writer, 8192).await.unwrap();
    assert!(!ui.transcript_viewport.follows_tail());
    assert_eq!(ui.decision_choice, None);
    assert_eq!(ui.state.view_status, ViewStatus::WaitingForApproval);
    assert!(commands.try_recv().is_err());
}

fn long_running_turn() -> LiveUi {
    let mut ui = active_ui();
    ui.mouse_enabled = true;
    ui.state.transcript.start_message(1);
    ui.state
        .transcript
        .append_message_delta(1, &"earlier turn line\n".repeat(120));
    ui
}

fn press(code: KeyCode, modifiers: KeyModifiers) -> Input {
    Input::Key(KeyEvent::new(code, modifiers))
}

#[tokio::test]
async fn a_docked_decision_leaves_the_transcript_scrollable_by_wheel_and_keys() {
    let trust = UiAction::BackendEvent(BackendEvent::TrustRequested {
        request_id: "trust-1".into(),
        project_path: "/project".into(),
    });
    for (decision, status) in [
        (approval("call-1"), ViewStatus::WaitingForApproval),
        (trust, ViewStatus::WaitingForTrust),
    ] {
        let (writer, mut commands) = mpsc::channel(16);
        let mut ui = long_running_turn();
        ui.dispatch(decision, &writer, 8192).await.unwrap();
        draw(&mut ui);
        assert_eq!(ui.state.view_status, status);

        let wheel = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollUp,
            column: 2,
            row: 2,
            modifiers: KeyModifiers::NONE,
        };
        ui.handle_input(Input::Mouse(wheel), &writer, 8192)
            .await
            .unwrap();
        assert!(!ui.transcript_viewport.follows_tail(), "{status:?}: wheel");
        let after_wheel = ui.transcript_viewport.clone();
        ui.handle_input(press(KeyCode::PageUp, KeyModifiers::NONE), &writer, 8192)
            .await
            .unwrap();
        assert_ne!(ui.transcript_viewport, after_wheel, "{status:?}: PgUp");
        ui.handle_input(press(KeyCode::End, KeyModifiers::CONTROL), &writer, 8192)
            .await
            .unwrap();
        assert!(
            ui.transcript_viewport.follows_tail(),
            "{status:?}: Ctrl+End"
        );

        assert_eq!(ui.state.view_status, status);
        assert!(commands.try_recv().is_err());
    }
}

#[tokio::test]
async fn transcript_bindings_never_take_a_key_the_decision_uses() {
    let (writer, mut commands) = mpsc::channel(16);
    let mut ui = long_running_turn();
    // Validation keeps arrows and printable keys out of transcript bindings, but plain Enter
    // can be bound, and it confirms a highlighted choice.
    ui.bindings = crate::keybindings::Bindings::from_json(
        r#"{"prompt.submit":["Ctrl+S"],"transcript.page_up":["Enter"]}"#,
    )
    .unwrap();
    ui.dispatch(approval("call-1"), &writer, 8192)
        .await
        .unwrap();
    draw(&mut ui);
    let before = ui.transcript_viewport.clone();

    ui.handle_input(press(KeyCode::Up, KeyModifiers::NONE), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(ui.decision_choice, Some(2));
    draw(&mut ui);
    ui.handle_input(press(KeyCode::Enter, KeyModifiers::NONE), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(ui.transcript_viewport, before);
    let WriterMessage::Frame { payload, .. } = commands.try_recv().unwrap() else {
        panic!("Enter must confirm the highlighted denial")
    };
    let response: serde_json::Value = serde_json::from_slice(&payload).unwrap();
    assert_eq!(response["approved"], false);
}

#[tokio::test]
async fn selection_with_file_completion_survives_workflow_revision_changes() {
    let (writer, _commands) = mpsc::channel(16);
    let mut ui = active_ui();
    ui.editor.insert_paste("@src");
    ui.editor
        .handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    crate::file_picker::sync_editor(&mut ui.file_picker, &ui.editor);
    assert!(ui.file_picker.is_open());
    let pending = PendingInput::capture(
        Input::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT)),
        &ui,
        16,
    );
    ui.dispatch(
        UiAction::BackendEvent(BackendEvent::MessageCompleted {
            turn: 1,
            content: "tool output".into(),
            cost: None,
            output_tokens: None,
        }),
        &writer,
        8192,
    )
    .await
    .unwrap();
    draw(&mut ui);
    pending.apply(&mut ui, &writer, 8192).await.unwrap();
    assert_eq!(ui.editor.selection_range(), Some(3..4));
    assert!(!ui.file_picker.is_open());
}

#[tokio::test]
async fn selected_ctrl_c_copies_during_an_active_run_but_stale_copy_is_dropped() {
    let (clipboard, state) = crate::clipboard::test_clipboard();
    let (writer, mut commands) = mpsc::channel(16);
    let mut ui = active_ui();
    ui.clipboard = clipboard;
    ui.editor.insert_paste("active selection");
    ui.editor
        .handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT));

    PendingInput::capture(
        Input::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        &ui,
        0,
    )
    .apply(&mut ui, &writer, 8192)
    .await
    .unwrap();
    assert_eq!(state.lock().unwrap().copied, ["n"]);
    assert!(!ui.state.cancel_requested);
    assert!(commands.try_recv().is_err());

    let stale = PendingInput::capture(
        Input::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        &ui,
        16,
    );
    ui.editor
        .handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    stale.apply(&mut ui, &writer, 8192).await.unwrap();
    assert_eq!(state.lock().unwrap().copied, ["n"]);
    assert!(!ui.state.cancel_requested);
    assert!(commands.try_recv().is_err());
}

#[tokio::test]
async fn a_hidden_composer_selection_cannot_swallow_decision_cancellation() {
    let (clipboard, state) = crate::clipboard::test_clipboard();
    let (writer, mut commands) = mpsc::channel(16);
    let mut ui = active_ui();
    ui.clipboard = clipboard;
    ui.editor.insert_paste("stale selection");
    ui.editor
        .handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT));
    ui.dispatch(approval("approval-copy"), &writer, 8192)
        .await
        .unwrap();
    draw(&mut ui);

    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        &writer,
        8192,
    )
    .await
    .unwrap();
    assert!(state.lock().unwrap().copied.is_empty());
    let WriterMessage::Frame { payload, .. } = commands.try_recv().unwrap() else {
        panic!("approval denial frame")
    };
    let command: serde_json::Value = serde_json::from_slice(&payload).unwrap();
    assert_eq!(command["type"], "approval");
    assert_eq!(command["approved"], false);
}

#[tokio::test]
async fn pending_browse_activation_cannot_fall_through_to_the_editor() {
    let (writer, mut commands) = mpsc::channel(16);
    let mut ui = LiveUi::default();
    ui.editor.insert_paste("must not submit");
    let call = BackendEvent::from_projection_value(&json!({"type":"tool.call", "call_id":"browse", "name":"edit", "arguments":{"path":"file", "edits":[{"oldText":"old", "newText":"new"}]}})).unwrap();
    ui.dispatch(UiAction::BackendEvent(call), &writer, 8192)
        .await
        .unwrap();
    let result = BackendEvent::from_projection_value(&json!({"type":"tool.result", "call_id":"browse", "name":"edit", "output":"Applied 1 edit", "is_error":false})).unwrap();
    ui.dispatch(UiAction::BackendEvent(result), &writer, 8192)
        .await
        .unwrap();
    draw(&mut ui);
    ui.enter_or_cycle_browse();
    assert!(ui.browse_selected.is_some());
    draw(&mut ui);
    let pending = PendingInput::capture(key(KeyCode::Enter), &ui, 16);
    // This is the selection transition dispatch performs when streaming output
    // moves the selected card out of the visible viewport.
    ui.browse_selected = None;
    draw(&mut ui);
    pending.apply(&mut ui, &writer, 8192).await.unwrap();
    assert!(commands.try_recv().is_err());
    assert_eq!(ui.editor.text(), "must not submit");
}

#[tokio::test(start_paused = true)]
async fn saturated_fifo_gets_a_paint_after_eight_events_and_does_not_starve_input() {
    let (writer, _commands) = mpsc::channel(16);
    let mut ui = active_ui();
    ui.dispatch(
        UiAction::BackendEvent(BackendEvent::MessageStarted { turn: 1 }),
        &writer,
        8192,
    )
    .await
    .unwrap();
    let budget = Arc::new(Semaphore::new(64));
    let (events_tx, mut events) = mpsc::channel(64);
    for _ in 0..64 {
        events_tx
            .send(queued(delta("x"), &budget).await)
            .await
            .unwrap();
    }
    let (inputs_tx, mut inputs) = mpsc::channel(16);
    inputs_tx
        .send(queued_input(Input::Paste("draft".into())))
        .await
        .unwrap();
    inputs_tx
        .send(queued_input(Input::Error(std::io::Error::other(
            "test stop",
        ))))
        .await
        .unwrap();
    let (_reader_tx, reader_rx) = oneshot::channel();
    let (_writer_tx, writer_rx) = oneshot::channel();
    let mut reader = Some(reader_rx);
    let mut writer_outcome = Some(writer_rx);
    let mut ready_event = None;
    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
    let result = run(
        &mut ui,
        &mut terminal,
        &connection(),
        Sources {
            events: &mut events,
            ready_event: &mut ready_event,
            inputs: &mut inputs,
            reader: &mut reader,
            writer: &mut writer_outcome,
        },
        &writer,
        8192,
    )
    .await;
    assert!(matches!(result, Err(Error::Io(_))));
    assert_eq!(ui.editor.text(), "draft");
    assert_eq!(
        ui.state.latest_assistant_text(),
        Some("x".repeat(64).as_str())
    );
    assert!(terminal.backend().to_string().contains("xxxxxxxx"));
    assert!(!terminal.backend().to_string().contains("xxxxxxxxx"));
    assert_eq!(budget.available_permits(), 64);
}

#[tokio::test(start_paused = true)]
async fn paced_reply_paints_without_input() {
    let (writer, _commands) = mpsc::channel(16);
    let mut ui = active_ui();
    ui.state.stream_pacing = true;
    let text = "alpha beta gamma delta epsilon zeta eta theta ";
    let budget = Arc::new(Semaphore::new(4));
    let (events_tx, mut events) = mpsc::channel(4);
    events_tx
        .send(queued(delta(text), &budget).await)
        .await
        .unwrap();
    let (inputs_tx, mut inputs) = mpsc::channel(16);
    let stop = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        inputs_tx
            .send(queued_input(Input::Error(std::io::Error::other(
                "test stop",
            ))))
            .await
            .unwrap();
    });
    let (_reader_tx, reader_rx) = oneshot::channel();
    let (_writer_tx, writer_rx) = oneshot::channel();
    let mut reader = Some(reader_rx);
    let mut writer_outcome = Some(writer_rx);
    let mut ready_event = None;
    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
    let result = run(
        &mut ui,
        &mut terminal,
        &connection(),
        Sources {
            events: &mut events,
            ready_event: &mut ready_event,
            inputs: &mut inputs,
            reader: &mut reader,
            writer: &mut writer_outcome,
        },
        &writer,
        8192,
    )
    .await;
    assert!(matches!(result, Err(Error::Io(_))));
    // The loop kept painting the waiting text on its own until all of it was shown.
    assert_eq!(ui.state.latest_assistant_text(), Some(text));
    assert!(terminal.backend().to_string().contains("theta"));
    stop.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn later_events_do_not_extend_the_captured_input_prefix() {
    let (writer, _commands) = mpsc::channel(16);
    let mut ui = active_ui();
    ui.dispatch(
        UiAction::BackendEvent(BackendEvent::MessageStarted { turn: 1 }),
        &writer,
        8192,
    )
    .await
    .unwrap();
    let budget = Arc::new(Semaphore::new(64));
    let (events_tx, mut events) = mpsc::channel(64);
    for _ in 0..64 {
        events_tx
            .send(queued(delta("x"), &budget).await)
            .await
            .unwrap();
    }
    let producer = tokio::spawn(async move {
        for _ in 0..2048 {
            if events_tx
                .send(queued(delta("y"), &budget).await)
                .await
                .is_err()
            {
                break;
            }
        }
    });
    let (inputs_tx, mut inputs) = mpsc::channel(16);
    inputs_tx
        .send(queued_input(Input::Paste("draft".into())))
        .await
        .unwrap();
    inputs_tx
        .send(queued_input(Input::Error(std::io::Error::other(
            "test stop",
        ))))
        .await
        .unwrap();
    let (_reader_tx, reader_rx) = oneshot::channel();
    let (_writer_tx, writer_rx) = oneshot::channel();
    let mut reader = Some(reader_rx);
    let mut writer_outcome = Some(writer_rx);
    let mut ready_event = None;
    let result = run(
        &mut ui,
        &mut Terminal::new(TestBackend::new(100, 24)).unwrap(),
        &connection(),
        Sources {
            events: &mut events,
            ready_event: &mut ready_event,
            inputs: &mut inputs,
            reader: &mut reader,
            writer: &mut writer_outcome,
        },
        &writer,
        8192,
    )
    .await;
    assert!(matches!(result, Err(Error::Io(_))));
    assert_eq!(ui.editor.text(), "draft");
    assert!(
        !producer.is_finished(),
        "input must complete while output is still being produced"
    );
    assert!(ui.state.latest_assistant_text().unwrap().len() <= 128);
    producer.abort();
    let _ = producer.await;
}

#[tokio::test(start_paused = true)]
async fn eof_drains_the_admitted_fifo_without_activating_pending_input() {
    let (writer, mut commands) = mpsc::channel(16);
    let mut ui = active_ui();
    ui.dispatch(
        UiAction::BackendEvent(BackendEvent::MessageStarted { turn: 1 }),
        &writer,
        8192,
    )
    .await
    .unwrap();
    let budget = Arc::new(Semaphore::new(64));
    let (events_tx, mut events) = mpsc::channel(64);
    for text in ["first ", "second ", "last"] {
        events_tx
            .send(queued(delta(text), &budget).await)
            .await
            .unwrap();
    }
    drop(events_tx);
    let (inputs_tx, mut inputs) = mpsc::channel(16);
    inputs_tx
        .send(queued_input(key(KeyCode::Enter)))
        .await
        .unwrap();
    let (reader_tx, reader_rx) = oneshot::channel();
    reader_tx.send(Ok(ReaderTermination::Eof)).unwrap();
    let (_writer_tx, writer_rx) = oneshot::channel();
    let mut reader = Some(reader_rx);
    let mut writer_outcome = Some(writer_rx);
    let mut ready_event = None;
    let result = run(
        &mut ui,
        &mut Terminal::new(TestBackend::new(100, 24)).unwrap(),
        &connection(),
        Sources {
            events: &mut events,
            ready_event: &mut ready_event,
            inputs: &mut inputs,
            reader: &mut reader,
            writer: &mut writer_outcome,
        },
        &writer,
        8192,
    )
    .await;
    assert!(matches!(result, Ok(Exit::Eof)));
    assert_eq!(ui.state.latest_assistant_text(), Some("first second last"));
    assert!(commands.try_recv().is_err());
    assert_eq!(budget.available_permits(), 64);
}

#[tokio::test(start_paused = true)]
async fn fatal_writer_outcome_preempts_dispatch_and_preserves_the_held_event_for_accounting() {
    let (writer, mut commands) = mpsc::channel(16);
    let mut ui = LiveUi::default();
    let budget = Arc::new(Semaphore::new(64));
    let (_events_tx, mut events) = mpsc::channel(64);
    let mut ready_event = Some(
        queued(
            BackendEvent::Diagnostic("must not dispatch".into()),
            &budget,
        )
        .await,
    );
    let (inputs_tx, mut inputs) = mpsc::channel(16);
    inputs_tx
        .send(queued_input(Input::Paste("must not apply".into())))
        .await
        .unwrap();
    let (_reader_tx, reader_rx) = oneshot::channel();
    let (writer_tx, writer_rx) = oneshot::channel();
    writer_tx.send(Err(Error::WriterStallTimeout)).unwrap();
    let mut reader = Some(reader_rx);
    let mut writer_outcome = Some(writer_rx);
    let result = run(
        &mut ui,
        &mut Terminal::new(TestBackend::new(100, 24)).unwrap(),
        &connection(),
        Sources {
            events: &mut events,
            ready_event: &mut ready_event,
            inputs: &mut inputs,
            reader: &mut reader,
            writer: &mut writer_outcome,
        },
        &writer,
        8192,
    )
    .await;
    assert!(matches!(result, Err(Error::WriterStallTimeout)));
    assert!(ui.editor.text().is_empty());
    assert!(commands.try_recv().is_err());
    assert_eq!(ready_event.as_ref().unwrap()._wire_bytes.num_permits(), 1);
    assert_eq!(budget.available_permits(), 63);
    drop(ready_event);
    assert_eq!(budget.available_permits(), 64);
}

#[tokio::test]
async fn replacement_model_catalog_cannot_retarget_enter_after_redraw() {
    let (writer, mut commands) = mpsc::channel(16);
    let mut ui = LiveUi::default();
    ui.dispatch(UiAction::OpenModelPicker, &writer, 8192)
        .await
        .unwrap();
    for refresh in 0..2 {
        let WriterMessage::Frame { payload, .. } = commands.try_recv().unwrap() else {
            panic!("catalog request")
        };
        let command: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        let id = command["id"].as_str().unwrap().to_owned();
        let pending = (refresh == 1).then(|| PendingInput::capture(key(KeyCode::Enter), &ui, 16));
        let mut catalog = crate::model_picker::tests::catalog();
        if refresh == 1 {
            catalog.providers[1].available = false;
        }
        ui.dispatch(
            UiAction::BackendEvent(BackendEvent::ModelCatalogReported {
                command_id: id.clone(),
                catalog,
            }),
            &writer,
            8192,
        )
        .await
        .unwrap();
        ui.dispatch(
            UiAction::BackendEvent(BackendEvent::CommandFinished {
                command_id: id,
                command_type: "get_model_catalog".into(),
                ok: true,
                error: None,
            }),
            &writer,
            8192,
        )
        .await
        .unwrap();
        draw(&mut ui);
        if let Some(pending) = pending {
            assert!(!ui.state.model_catalog.as_ref().unwrap().providers[1].available);
            pending.apply(&mut ui, &writer, 8192).await.unwrap();
            assert!(commands.try_recv().is_err());
            assert!(ui.model_picker.is_some());
        } else {
            ui.dispatch(UiAction::LoadModelCatalog, &writer, 8192)
                .await
                .unwrap();
            draw(&mut ui);
        }
    }
}

#[tokio::test]
async fn replacement_trust_request_cannot_use_a_key_captured_before_redraw() {
    let (writer, mut commands) = mpsc::channel(16);
    let mut ui = active_ui();
    ui.dispatch(
        UiAction::BackendEvent(BackendEvent::TrustRequested {
            request_id: "old".into(),
            project_path: "/old".into(),
        }),
        &writer,
        8192,
    )
    .await
    .unwrap();
    draw(&mut ui);
    let pending = PendingInput::capture(key(KeyCode::Char('y')), &ui, 16);
    ui.dispatch(
        UiAction::BackendEvent(BackendEvent::TrustRequested {
            request_id: "new".into(),
            project_path: "/new".into(),
        }),
        &writer,
        8192,
    )
    .await
    .unwrap();
    draw(&mut ui);
    pending.apply(&mut ui, &writer, 8192).await.unwrap();
    assert!(commands.try_recv().is_err());
    assert_eq!(ui.state.pending_trust_request_id.as_deref(), Some("new"));
    PendingInput::capture(key(KeyCode::Char('n')), &ui, 0)
        .apply(&mut ui, &writer, 8192)
        .await
        .unwrap();
    let WriterMessage::Frame { payload, .. } = commands.try_recv().unwrap() else {
        panic!("denial frame")
    };
    let command: serde_json::Value = serde_json::from_slice(&payload).unwrap();
    assert_eq!(command["request_id"], "new");
    assert_eq!(command["trusted"], false);
}

#[tokio::test(start_paused = true)]
async fn idle_loop_observes_writer_failure_without_another_command() {
    let (writer, mut commands) = mpsc::channel(16);
    let mut ui = LiveUi::default();
    let (_events_tx, mut events) = mpsc::channel(64);
    let (_inputs_tx, mut inputs) = mpsc::channel(16);
    let (_reader_tx, reader_rx) = oneshot::channel();
    let (writer_tx, writer_rx) = oneshot::channel();
    let failure = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        writer_tx.send(Err(Error::WriterStallTimeout)).unwrap();
    });
    let mut reader = Some(reader_rx);
    let mut writer_outcome = Some(writer_rx);
    let mut ready_event = None;
    let before = Instant::now();
    let result = run(
        &mut ui,
        &mut Terminal::new(TestBackend::new(100, 24)).unwrap(),
        &connection(),
        Sources {
            events: &mut events,
            ready_event: &mut ready_event,
            inputs: &mut inputs,
            reader: &mut reader,
            writer: &mut writer_outcome,
        },
        &writer,
        8192,
    )
    .await;
    assert!(matches!(result, Err(Error::WriterStallTimeout)));
    assert_eq!(Instant::now() - before, std::time::Duration::from_secs(2));
    assert!(commands.try_recv().is_err());
    failure.await.unwrap();
}

#[tokio::test]
async fn rebound_submit_does_not_let_enter_activate_a_completion_first_painted_while_pending() {
    let (writer, mut commands) = mpsc::channel(16);
    let mut ui = LiveUi {
        bindings: crate::Bindings::from_json(r#"{"prompt.submit":["ctrl+enter"]}"#).unwrap(),
        ..LiveUi::default()
    };
    ui.editor.insert_paste("/the");
    ui.completion.sync(&ui.editor, None);
    let pending = PendingInput::capture(key(KeyCode::Enter), &ui, 16);
    draw(&mut ui);
    assert!(ui.completion.rendered_selection().is_some());
    pending.apply(&mut ui, &writer, 8192).await.unwrap();
    assert_eq!(ui.editor.text(), "/the");
    assert!(commands.try_recv().is_err());
    PendingInput::capture(key(KeyCode::Enter), &ui, 0)
        .apply(&mut ui, &writer, 8192)
        .await
        .unwrap();
    assert_eq!(ui.editor.text(), "/theme ");
}

#[tokio::test]
async fn a_stale_denial_cannot_become_text_after_approval_or_trust_finishes() {
    for decision in [
        approval("old"),
        UiAction::BackendEvent(BackendEvent::TrustRequested {
            request_id: "old".into(),
            project_path: "/project".into(),
        }),
    ] {
        let (writer, mut commands) = mpsc::channel(16);
        let mut ui = active_ui();
        ui.editor.insert_paste("next draft");
        ui.dispatch(decision, &writer, 8192).await.unwrap();
        draw(&mut ui);
        let pending = PendingInput::capture(key(KeyCode::Char('n')), &ui, 16);
        ui.dispatch(
            UiAction::BackendEvent(BackendEvent::CommandFinished {
                command_id: "prompt-1".into(),
                command_type: "prompt".into(),
                ok: false,
                error: Some("RPC command cancelled: requested by user".into()),
            }),
            &writer,
            8192,
        )
        .await
        .unwrap();
        assert!(ui.current_decision_context().is_none());
        assert!(ui.editor_editable());
        while commands.try_recv().is_ok() {}
        draw(&mut ui);
        pending.apply(&mut ui, &writer, 8192).await.unwrap();
        assert_eq!(ui.editor.text(), "next draft");
        assert!(commands.try_recv().is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn input_waits_for_a_reserved_event_that_has_not_been_published() {
    let (writer, mut commands) = mpsc::channel(16);
    let mut ui = active_ui();
    ui.dispatch(approval("old"), &writer, 8192).await.unwrap();
    draw(&mut ui);
    let budget = Arc::new(Semaphore::new(64));
    let (events_tx, mut events) = mpsc::channel(64);
    let reserved = events_tx.reserve_owned().await.unwrap();
    assert_eq!(events.len(), 0);
    assert_eq!(events.capacity(), 63);
    let publisher = tokio::spawn(async move {
        // The main task captures input before this simulated decode finishes.
        tokio::task::yield_now().await;
        let UiAction::BackendEvent(event) = approval("replacement") else {
            unreachable!()
        };
        reserved.send(queued(event, &budget).await);
    });
    let (inputs_tx, mut inputs) = mpsc::channel(16);
    inputs_tx
        .send(queued_input(key(KeyCode::Char('y'))))
        .await
        .unwrap();
    inputs_tx
        .send(queued_input(Input::Error(std::io::Error::other(
            "test stop",
        ))))
        .await
        .unwrap();
    let (_reader_tx, reader_rx) = oneshot::channel();
    let (_writer_tx, writer_rx) = oneshot::channel();
    let mut reader = Some(reader_rx);
    let mut writer_outcome = Some(writer_rx);
    let mut ready_event = None;
    let result = run(
        &mut ui,
        &mut Terminal::new(TestBackend::new(100, 24)).unwrap(),
        &connection(),
        Sources {
            events: &mut events,
            ready_event: &mut ready_event,
            inputs: &mut inputs,
            reader: &mut reader,
            writer: &mut writer_outcome,
        },
        &writer,
        8192,
    )
    .await;
    assert!(matches!(result, Err(Error::Io(_))));
    assert!(
        commands.try_recv().is_err(),
        "input must not approve the old decision before the reserved event arrives"
    );
    assert_eq!(
        ui.state.pending_approval.as_ref().unwrap().call_id,
        "replacement"
    );
    publisher.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn active_animation_wakes_a_silent_terminal_and_stops_when_idle() {
    let (writer, _commands) = mpsc::channel(16);
    let mut ui = active_ui();
    let mut terminal = Terminal::new(TestBackend::new(80, 18)).unwrap();
    let (events_tx, mut events) = mpsc::channel(16);
    let (inputs_tx, mut inputs) = mpsc::channel(16);
    let (_reader_tx, reader_rx) = oneshot::channel();
    let (_writer_tx, writer_rx) = oneshot::channel();
    let mut reader = Some(reader_rx);
    let mut writer_outcome = Some(writer_rx);
    let mut ready_event = None;
    let stop = tokio::spawn(async move {
        tokio::time::sleep(ACTIVITY_INTERVAL * 3).await;
        inputs_tx
            .send(queued_input(Input::Error(std::io::Error::other(
                "test stop",
            ))))
            .await
            .unwrap();
    });

    let result = run(
        &mut ui,
        &mut terminal,
        &connection(),
        Sources {
            events: &mut events,
            ready_event: &mut ready_event,
            inputs: &mut inputs,
            reader: &mut reader,
            writer: &mut writer_outcome,
        },
        &writer,
        8192,
    )
    .await;
    drop(events_tx);
    stop.await.unwrap();

    assert!(matches!(result, Err(Error::Io(_))));
    assert!(
        ui.activity_frame >= 2,
        "silent activity timer did not advance"
    );
    assert!(terminal.backend().to_string().contains("Working"));

    ui.state.view_status = ViewStatus::Idle;
    ui.state.interaction_status = InteractionStatus::Idle;
    ui.render_pending = false;
    let stopped_frame = ui.activity_frame;
    assert!(!ui.advance_activity_animation());
    assert_eq!(ui.activity_frame, stopped_frame);
    assert!(!ui.render_pending);

    // With motion off, an approval waits without animating unless the side panel is
    // timing it.
    ui.motion_allowed = false;
    ui.state.view_status = ViewStatus::WaitingForApproval;
    assert!(!ui.advance_activity_animation());
    ui.state.side_panel_visible = true;
    assert!(ui.advance_activity_animation());
    assert!(ui.render_pending);

    // With motion on, its border breathes, so a pending decision animates on its own.
    ui.state.side_panel_visible = false;
    ui.motion_allowed = true;
    for status in [ViewStatus::WaitingForApproval, ViewStatus::WaitingForTrust] {
        ui.state.view_status = status;
        assert!(ui.advance_activity_animation(), "{status:?}");
    }
    // In the background, without truecolor or under NO_COLOR the border stays solid, so
    // nothing animates.
    ui.attention.set_focus(false);
    assert!(!ui.advance_activity_animation());
    ui.attention.set_focus(true);
    ui.color_depth = ColorDepth::Ansi256;
    assert!(!ui.advance_activity_animation());
    ui.color_depth = ColorDepth::TrueColor;
    ui.no_color = true;
    assert!(!ui.advance_activity_animation());
}

/// A UI whose editor command is a shell snippet standing in for the user's editor. The
/// file arrives as `"$1"`, appended after the snippet, so each one ends in `true`.
fn editing_ui(editor: &str, draft: &str) -> LiveUi {
    let mut ui = active_ui();
    ui.editor_command = editor.into();
    assert!(ui.editor.restore_prompt(draft).changed);
    ui
}

/// Runs one external edit of the draft with an empty event queue.
async fn edit(ui: &mut LiveUi) -> LoopControl {
    run_request(ui, EditorRequest::Draft).await
}

/// Runs the editor for `request` with an empty event queue.
async fn run_request(ui: &mut LiveUi, request: EditorRequest) -> LoopControl {
    let (writer, _commands) = mpsc::channel(16);
    let (_events_tx, mut events) = mpsc::channel(EVENTS_PER_TURN);
    let (_inputs_tx, mut inputs) = mpsc::channel(16);
    let (mut reader, mut writer_outcome) = (None, None);
    let mut ready_event = None;
    let mut sources = Sources {
        events: &mut events,
        ready_event: &mut ready_event,
        inputs: &mut inputs,
        reader: &mut reader,
        writer: &mut writer_outcome,
    };
    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
    run_editor(ui, &mut terminal, &mut sources, &writer, 8192, request)
        .await
        .unwrap()
}

#[tokio::test]
async fn editor_key_requests_edit() {
    let (writer, _commands) = mpsc::channel(16);
    let ctrl_o = Input::Key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
    let mut ui = editing_ui("true", "draft");
    ui.handle_input(ctrl_o, &writer, 8192).await.unwrap();
    assert_eq!(ui.editor_request, Some(EditorRequest::Draft));

    // A pending decision owns the keyboard, so the editor stays closed.
    let mut ui = editing_ui("true", "draft");
    ui.dispatch(approval("call-1"), &writer, 8192)
        .await
        .unwrap();
    let ctrl_o = Input::Key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
    ui.handle_input(ctrl_o, &writer, 8192).await.unwrap();
    assert_eq!(ui.editor_request, None);
}

#[tokio::test]
async fn edited_draft_replaces_composer() {
    let mut ui = editing_ui(
        r#"grep -qx 'first idea' "$1" && printf 'second idea\nwith detail\n' >"$1" && true"#,
        "first idea",
    );
    assert_eq!(edit(&mut ui).await, LoopControl::Continue);
    assert_eq!(ui.editor.text(), "second idea\nwith detail");
    assert!(ui.notice.is_none());
    assert!(ui.render_pending);
    // The edit is one undo step back to the original draft.
    ui.editor
        .handle_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL));
    assert_eq!(ui.editor.text(), "first idea");
}

#[tokio::test]
async fn failed_edit_keeps_draft() {
    let mut ui = editing_ui(r#"printf 'lost' >"$1"; exit 3; true"#, "kept draft");
    edit(&mut ui).await;
    assert_eq!(ui.editor.text(), "kept draft");
    let notice = ui.notice.clone().unwrap();
    assert!(
        notice.starts_with("Draft unchanged: the editor exited"),
        "{notice}"
    );

    // Quitting without saving adds no undo step, so undo still reaches the earlier
    // draft, and a trailing newline in the draft survives the round trip.
    let mut ui = editing_ui("true", "older");
    ui.editor.insert_paste(" newer\n");
    edit(&mut ui).await;
    assert_eq!(ui.editor.text(), "older newer\n");
    assert!(ui.notice.is_none());
    ui.editor
        .handle_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL));
    assert_eq!(ui.editor.text(), "older");
}

#[tokio::test]
async fn events_drain_while_editing() {
    // The reader gives up on a backend whose events go unread for a few seconds, so
    // events keep being handled while the editor is open. With a one-slot queue, the
    // producer can only finish while the editor is still open if they are.
    let (writer, _commands) = mpsc::channel(16);
    let (events_tx, mut events) = mpsc::channel(1);
    let (_inputs_tx, mut inputs) = mpsc::channel(16);
    let (mut reader, mut writer_outcome) = (None, None);
    let mut ready_event = None;
    let budget = Arc::new(Semaphore::new(64));
    let producer = tokio::spawn(async move {
        for index in 0..20 {
            let event = queued(delta(&format!("chunk {index} ")), &budget).await;
            events_tx.send(event).await.unwrap();
        }
    });
    let mut ui = editing_ui("sleep 0.5; true", "draft");
    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
    let mut sources = Sources {
        events: &mut events,
        ready_event: &mut ready_event,
        inputs: &mut inputs,
        reader: &mut reader,
        writer: &mut writer_outcome,
    };
    let control = run_editor(
        &mut ui,
        &mut terminal,
        &mut sources,
        &writer,
        8192,
        EditorRequest::Draft,
    )
    .await
    .unwrap();
    assert_eq!(control, LoopControl::Continue);
    // Checked as the editor closes: without draining, the producer would still be
    // blocked on the full queue.
    assert!(
        producer.is_finished(),
        "events waited for the editor to close"
    );
    assert_eq!(ui.editor.text(), "draft");
}

/// A folder of its own under the system temporary folder, removed when dropped.
struct ScratchDir(std::path::PathBuf);

impl ScratchDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "wisp-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        // The system temporary folder may be reached through a symbolic link.
        Self(path.canonicalize().unwrap())
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A UI whose transcript holds one finished tool card, run in `cwd`, selected for
/// browsing.
async fn browsing_card(
    cwd: &std::path::Path,
    name: &str,
    arguments: serde_json::Value,
    output: &str,
) -> LiveUi {
    let (writer, _commands) = mpsc::channel(16);
    let mut ui = LiveUi::default();
    ui.state.transcript.set_tool_cwd(cwd.to_str().unwrap());
    for event in [
        json!({"type": "tool.call", "call_id": "call-1", "name": name, "arguments": arguments}),
        json!({
            "type": "tool.result", "message_entry_id": null, "call_id": "call-1", "name": name,
            "output": output, "is_error": false
        }),
    ] {
        let event = BackendEvent::from_projection_value(&event).unwrap();
        ui.dispatch(UiAction::BackendEvent(event), &writer, 8192)
            .await
            .unwrap();
    }
    ui.handle_input(key(KeyCode::F(6)), &writer, 8192)
        .await
        .unwrap();
    assert!(ui.browse_selected.is_some());
    ui
}

async fn press_ctrl_o(ui: &mut LiveUi) {
    let (writer, _commands) = mpsc::channel(16);
    let ctrl_o = Input::Key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
    ui.handle_input(ctrl_o, &writer, 8192).await.unwrap();
}

#[tokio::test]
async fn editor_key_opens_card_file() {
    let dir = ScratchDir::new("open-card");
    std::fs::create_dir(dir.0.join("src")).unwrap();
    std::fs::write(dir.0.join("src/main.rs"), "fn main() {}\n").unwrap();
    let edits = json!([{"oldText": "a", "newText": "b"}]);
    let cases = [
        (
            "read",
            json!({"path": "src/main.rs", "offset": 40}),
            "fn main() {}",
            40,
        ),
        (
            "edit",
            json!({"path": "src/main.rs", "edits": edits}),
            "Applied 1 edit",
            1,
        ),
        (
            "grep",
            json!({"pattern": "main"}),
            "src/main.rs-3-context\nsrc/main.rs:7:fn main() {}",
            7,
        ),
    ];
    for (name, arguments, output, line) in cases {
        let mut ui = browsing_card(&dir.0, name, arguments, output).await;
        press_ctrl_o(&mut ui).await;
        let Some(EditorRequest::File(target)) = ui.editor_request.clone() else {
            panic!("{name}: no file request, notice {:?}", ui.notice);
        };
        assert_eq!(target.path(), dir.0.join("src/main.rs"), "{name}");

        // The editor gets the line and the absolute path as separate arguments.
        let record = dir.0.join("args");
        ui.editor_command = format!(r#"printf '%s\n' >'{}'"#, record.display());
        assert_eq!(
            run_request(&mut ui, EditorRequest::File(target)).await,
            LoopControl::Continue
        );
        let recorded = std::fs::read_to_string(&record).unwrap();
        let expected = format!("+{line}\n{}\n", dir.0.join("src/main.rs").display());
        assert_eq!(recorded, expected, "{name}");
        // Browsing goes on where it was, with its hint naming the key.
        assert!(ui.browse_selected.is_some());
        let notice = ui.notice.clone().unwrap_or_default();
        assert!(notice.contains("Ctrl+O open file"), "{name}: {notice}");
    }
}

#[tokio::test]
async fn card_without_file_opens_nothing() {
    let dir = ScratchDir::new("no-card-file");
    // Neither a missing file nor a model-chosen name an editor would read as an
    // option (vim's `+cmd` runs a command) reaches the editor.
    for path in ["missing.rs", "+:!touch pwned", "-c", "."] {
        let mut ui = browsing_card(&dir.0, "read", json!({"path": path}), "").await;
        press_ctrl_o(&mut ui).await;
        assert_eq!(ui.editor_request, None, "{path}");
        assert_eq!(
            ui.notice.as_deref(),
            Some("This card names no file that exists to open."),
            "{path}"
        );
    }
}

#[tokio::test]
async fn failed_open_names_file() {
    let dir = ScratchDir::new("failed-open");
    std::fs::write(dir.0.join("notes.md"), "notes\n").unwrap();
    let mut ui = browsing_card(&dir.0, "read", json!({"path": "notes.md"}), "notes").await;
    press_ctrl_o(&mut ui).await;
    let request = ui.editor_request.take().unwrap();
    ui.editor_command = "exit 2; true".into();
    run_request(&mut ui, request).await;
    let notice = ui.notice.clone().unwrap();
    let expected = format!(
        "Could not open {}: the editor exited",
        dir.0.join("notes.md").display()
    );
    assert!(notice.starts_with(&expected), "{notice}");
}

#[tokio::test]
async fn card_opens_exact_path() {
    // The card shows a bounded, one-line projection of the path; the file opened is
    // the one the call named, even when that projection differs or is dropped.
    let dir = ScratchDir::new("exact-path");
    let spaced = "my  notes\twith tab.md";
    let long = format!("{}.md", "n".repeat(200));
    std::fs::write(dir.0.join(spaced), "notes\n").unwrap();
    std::fs::write(dir.0.join(&long), "notes\n").unwrap();
    std::fs::write(dir.0.join("big.txt"), "").unwrap();
    let nested = "d/".repeat(140);
    std::fs::create_dir_all(dir.0.join(&nested)).unwrap();
    let deep = format!("{nested}deep.md");
    std::fs::write(dir.0.join(&deep), "").unwrap();
    let big = "line\n".repeat(600);
    let cases = [
        ("read", json!({"path": spaced}), spaced.to_owned()),
        ("read", json!({"path": deep}), deep.clone()),
        (
            "write",
            json!({"path": "big.txt", "content": big}),
            "big.txt".to_owned(),
        ),
        ("edit", json!({"path": long, "edits": []}), long.clone()),
    ];
    for (name, arguments, path) in cases {
        let mut ui = browsing_card(&dir.0, name, arguments, "done").await;
        press_ctrl_o(&mut ui).await;
        let Some(EditorRequest::File(target)) = ui.editor_request.clone() else {
            panic!("{name} {path}: no file request, notice {:?}", ui.notice);
        };
        assert_eq!(target.path(), dir.0.join(&path), "{name}");
    }
}

fn screen(ui: &mut LiveUi) -> ratatui::buffer::Buffer {
    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
    ui.draw(&mut terminal, &connection()).unwrap();
    terminal.backend().buffer().clone()
}

/// The status line's indicator cell: the spinner glyph left of "Working".
fn working_indicator(buffer: &ratatui::buffer::Buffer) -> ratatui::buffer::Cell {
    for y in 0..buffer.area.height {
        let row: String = (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect();
        if let Some(byte) = row.find("Working") {
            let column = row[..byte].chars().count();
            let x = u16::try_from(column).unwrap() - 2;
            return buffer[(x, y)].clone();
        }
    }
    panic!("no Working row in {buffer:?}");
}

#[test]
fn working_indicator_breathes() {
    let style_at = |ui: &mut LiveUi, frame: u8| {
        ui.activity_frame = frame;
        // Frames 0 and 8 show the same spinner glyph, so only the breath differs.
        let cell = working_indicator(&screen(ui));
        assert_eq!(cell.symbol(), "⠋");
        (cell.fg, cell.modifier)
    };
    let mut ui = active_ui();
    assert_ne!(style_at(&mut ui, 0).0, style_at(&mut ui, 8).0);

    // Stepped motion keeps the colour and changes only the weight.
    ui.color_depth = ColorDepth::Ansi256;
    let (peak, trough) = (style_at(&mut ui, 0), style_at(&mut ui, 8));
    assert_eq!(peak.0, trough.0);
    assert_ne!(peak.1, trough.1);

    // No motion at all without colour, with motion off, or in the background.
    let mut still = [active_ui(), active_ui(), active_ui()];
    still[0].no_color = true;
    still[1].motion_allowed = false;
    still[2].attention.set_focus(false);
    for ui in &mut still {
        assert_eq!(style_at(ui, 0), style_at(ui, 8));
    }
}

/// A UI that has run one call per id, each finishing as `results` says.
async fn finished_calls(results: &[(&str, bool)]) -> LiveUi {
    let (writer, _commands) = mpsc::channel(16);
    let mut ui = LiveUi::default();
    for (call_id, is_error) in results {
        for event in [
            json!({"type": "tool.call", "call_id": call_id, "name": "read",
                   "arguments": {"path": "notes.md"}}),
            json!({"type": "tool.result", "message_entry_id": null, "call_id": call_id,
                   "name": "read", "output": "notes", "is_error": is_error}),
        ] {
            let event = BackendEvent::from_projection_value(&event).unwrap();
            ui.dispatch(UiAction::BackendEvent(event), &writer, 8192)
                .await
                .unwrap();
        }
    }
    ui
}

#[tokio::test]
async fn finished_card_glows_then_rests() {
    let glow = LiveUi::default()
        .palette()
        .finish_glow(MotionMode::Smooth, 0)
        .unwrap();
    let glowing_rows = |buffer: &ratatui::buffer::Buffer| {
        (0..buffer.area.height)
            .filter(|&y| (0..buffer.area.width).any(|x| buffer[(x, y)].bg == glow))
            .count()
    };
    // A failed call does not glow: its card already shows the error.
    let mut failed = finished_calls(&[("bad", true)]).await;
    assert!(failed.finished_cards.is_empty());
    assert_eq!(glowing_rows(&screen(&mut failed)), 0);
    // Calls finishing in the same tick all glow; folded into one group row, it glows.
    let mut ui = finished_calls(&[("one", false), ("two", false), ("bad", true)]).await;
    assert_eq!(ui.finished_cards.len(), 2);
    let buffer = screen(&mut ui);
    assert_eq!(glowing_rows(&buffer), 1, "{buffer:?}");
    let mut single = finished_calls(&[("one", false)]).await;
    assert_eq!(glowing_rows(&screen(&mut single)), 1);

    // The glow keeps the tick going after the run, then fades and lets it rest, so an
    // idle TUI does no extra redraws.
    assert!(ui.activity_animation_active());
    for _ in 0..theme::FINISH_GLOW_FRAMES {
        assert!(ui.advance_activity_animation());
    }
    assert!(ui.finished_cards.is_empty());
    assert!(!ui.activity_animation_active());
    let buffer = screen(&mut ui);
    assert!(!buffer.content.iter().any(|cell| cell.bg == glow));
}

#[tokio::test]
async fn finished_card_needs_smooth_motion() {
    let (writer, _commands) = mpsc::channel(16);
    for setup in [
        |ui: &mut LiveUi| ui.color_depth = ColorDepth::Ansi256,
        |ui: &mut LiveUi| ui.motion_allowed = false,
        |ui: &mut LiveUi| ui.no_color = true,
        // A theme on the terminal's own background has nothing to blend toward.
        |ui: &mut LiveUi| ui.theme.active = theme::resolve("glass").unwrap(),
    ] {
        let mut ui = LiveUi::default();
        setup(&mut ui);
        for event in [
            json!({"type": "tool.call", "call_id": "one", "name": "read",
                   "arguments": {"path": "notes.md"}}),
            json!({"type": "tool.result", "message_entry_id": null, "call_id": "one",
                   "name": "read", "output": "notes", "is_error": false}),
        ] {
            let event = BackendEvent::from_projection_value(&event).unwrap();
            ui.dispatch(UiAction::BackendEvent(event), &writer, 8192)
                .await
                .unwrap();
        }
        assert!(ui.finished_cards.is_empty());
        assert!(!ui.activity_animation_active());
    }
}

#[tokio::test]
async fn stop_button_click_cancels_active_run_and_respects_overlays_and_prefixes() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let (writer, mut commands) = mpsc::channel(16);
    let mut ui = active_ui();
    ui.mouse_enabled = true;
    let _ = screen(&mut ui);
    let stop_rect = ui
        .mouse_frame
        .as_ref()
        .unwrap()
        .conversation
        .stop_button
        .expect("stop button rect");
    let click_stop = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: stop_rect.x,
        row: stop_rect.y,
        modifiers: KeyModifiers::NONE,
    };

    // An open help overlay absorbs outside clicks by closing without touching `[stop]`.
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL)),
        &writer,
        8192,
    )
    .await
    .unwrap();
    let _ = screen(&mut ui);
    ui.handle_input(Input::Mouse(click_stop), &writer, 8192)
        .await
        .unwrap();
    assert!(ui.key_help.is_none());
    assert!(commands.try_recv().is_err());
    assert!(!ui.state.cancel_requested);

    let _ = screen(&mut ui);

    // An incoming decision in the event prefix invalidates a queued `[stop]` click.
    let stale_click = PendingInput::capture(Input::Mouse(click_stop), &ui, 1);
    ui.dispatch(approval("call-stop-guard"), &writer, 8192)
        .await
        .unwrap();
    stale_click.apply(&mut ui, &writer, 8192).await.unwrap();
    assert!(commands.try_recv().is_err());
    assert!(!ui.state.cancel_requested);

    // A queued tool call in the prefix leaves `[stop]` valid on a clean running frame.
    let mut ui = active_ui();
    ui.mouse_enabled = true;
    let _ = screen(&mut ui);
    let surviving_click = PendingInput::capture(Input::Mouse(click_stop), &ui, 1);
    ui.dispatch(
        UiAction::BackendEvent(
            BackendEvent::from_projection_value(&json!({
                "type": "tool.call",
                "call_id": "tool-stop-1",
                "name": "bash",
                "arguments": {"command": "cargo test"}
            }))
            .unwrap(),
        ),
        &writer,
        8192,
    )
    .await
    .unwrap();
    surviving_click.apply(&mut ui, &writer, 8192).await.unwrap();

    let WriterMessage::Frame { payload, .. } = commands.try_recv().expect("cancel RPC") else {
        panic!("expected frame");
    };
    let sent: serde_json::Value = serde_json::from_slice(&payload).unwrap();
    assert_eq!(sent["type"], "cancel");
    assert!(ui.state.cancel_requested);

    let cancelling = screen(&mut ui);
    let text = cancelling
        .content
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect::<String>();
    assert!(text.contains("Cancelling…"), "{text}");
    assert!(
        ui.mouse_frame
            .as_ref()
            .unwrap()
            .conversation
            .stop_button
            .is_none()
    );
}

#[tokio::test]
async fn pointer_hover_highlights_stop_without_idle_repaints() {
    use crossterm::event::{MouseEvent, MouseEventKind};
    use ratatui::style::Modifier;

    let (writer, _commands) = mpsc::channel(16);
    let mut ui = active_ui();
    ui.mouse_enabled = true;
    let palette = ui.palette();
    let initial = screen(&mut ui);
    let stop_rect = ui
        .mouse_frame
        .as_ref()
        .unwrap()
        .conversation
        .stop_button
        .expect("stop rect");
    assert_eq!(initial[(stop_rect.x, stop_rect.y)].fg, palette.muted);
    assert!(
        !initial[(stop_rect.x, stop_rect.y)]
            .modifier
            .contains(Modifier::BOLD)
    );

    let moved = |column, row| {
        Input::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    };

    // Moving outside `[stop]` never requests a repaint.
    ui.handle_input(moved(0, 0), &writer, 8192).await.unwrap();
    assert!(!ui.render_pending);

    // Moving onto `[stop]` repaints with error foreground + bold.
    ui.handle_input(moved(stop_rect.x, stop_rect.y), &writer, 8192)
        .await
        .unwrap();
    assert!(ui.render_pending);
    let hovered = screen(&mut ui);
    assert_eq!(hovered[(stop_rect.x, stop_rect.y)].fg, palette.error);
    assert!(
        hovered[(stop_rect.x, stop_rect.y)]
            .modifier
            .contains(Modifier::BOLD)
    );

    // Moving within `[stop]` avoids redundant repaints.
    ui.handle_input(moved(stop_rect.x + 1, stop_rect.y), &writer, 8192)
        .await
        .unwrap();
    assert!(!ui.render_pending);

    // Focus loss clears hover and suppresses hover while unfocused.
    ui.handle_input(Input::Focus(false), &writer, 8192)
        .await
        .unwrap();
    assert!(ui.render_pending);
    let unfocused = screen(&mut ui);
    assert_eq!(unfocused[(stop_rect.x, stop_rect.y)].fg, palette.muted);
    ui.handle_input(moved(stop_rect.x, stop_rect.y), &writer, 8192)
        .await
        .unwrap();
    assert!(!ui.render_pending);

    // Regaining focus restores hover; leaving `[stop]` clears highlight again.
    ui.handle_input(Input::Focus(true), &writer, 8192)
        .await
        .unwrap();
    ui.handle_input(moved(stop_rect.x, stop_rect.y), &writer, 8192)
        .await
        .unwrap();
    assert!(ui.render_pending);
    let rehovered = screen(&mut ui);
    assert_eq!(rehovered[(stop_rect.x, stop_rect.y)].fg, palette.error);
    ui.handle_input(moved(0, stop_rect.y), &writer, 8192)
        .await
        .unwrap();
    assert!(ui.render_pending);
    let unhovered = screen(&mut ui);
    assert_eq!(unhovered[(stop_rect.x, stop_rect.y)].fg, palette.muted);
    assert!(
        !unhovered[(stop_rect.x, stop_rect.y)]
            .modifier
            .contains(Modifier::BOLD)
    );

    // Idle screens never mark render_pending on pointer motion.
    ui.state.view_status = ViewStatus::Idle;
    ui.state.interaction_status = InteractionStatus::Idle;
    ui.state.current_command = None;
    let _ = screen(&mut ui);
    ui.handle_input(moved(stop_rect.x, stop_rect.y), &writer, 8192)
        .await
        .unwrap();
    assert!(!ui.render_pending);
}

#[tokio::test]
async fn motion_still_freezes_braille_spinner_across_ticks() {
    let (writer, _commands) = mpsc::channel(16);
    for case in ["no_color", "motion_off", "unfocused"] {
        let mut ui = active_ui();
        match case {
            "no_color" => ui.no_color = true,
            "motion_off" => ui.motion_allowed = false,
            "unfocused" => {
                ui.handle_input(Input::Focus(false), &writer, 8192)
                    .await
                    .unwrap();
            }
            _ => unreachable!(),
        }
        assert_eq!(ui.motion_mode(), MotionMode::Still, "{case}");
        ui.activity_frame = 0;
        let first = working_indicator(&screen(&mut ui));
        ui.activity_frame = 3;
        let later = working_indicator(&screen(&mut ui));
        assert_eq!(first.symbol(), "⠋", "{case}");
        assert_eq!(later.symbol(), "⠋", "{case}");
    }
}

#[tokio::test]
async fn phase_clock_resets_while_waiting_on_decision() {
    let (writer, _commands) = mpsc::channel(16);
    let mut ui = active_ui();
    let _ = screen(&mut ui);
    assert!(ui.activity_clock.is_some());
    assert!(ui.phase_clock.is_some());

    // Blocking on an approval prompt clears the phase timer while keeping the total
    // run timer intact.
    ui.dispatch(approval("call-clock-1"), &writer, 8192)
        .await
        .unwrap();
    let _ = screen(&mut ui);
    assert!(ui.activity_clock.is_some());
    assert!(ui.phase_clock.is_none());

    // Denying the approval resumes execution with a fresh phase timer.
    ui.dispatch(
        UiAction::BackendEvent(
            BackendEvent::from_projection_value(&json!({
                "type": "tool.approval.resolved",
                "call_id": "call-clock-1",
                "name": "shell",
                "approved": false,
                "reason": "denied"
            }))
            .unwrap(),
        ),
        &writer,
        8192,
    )
    .await
    .unwrap();
    assert_eq!(ui.state.view_status, ViewStatus::Running);
    let _ = screen(&mut ui);
    assert!(ui.activity_clock.is_some());
    assert!(ui.phase_clock.is_some());
}
