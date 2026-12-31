//! Conversation layering and modal input regressions.

use super::*;
use ratatui::{backend::TestBackend, buffer::Buffer, layout::Rect};
use reducer::{ActiveCommand, ActiveCommandType, InteractionStatus, MessageContentKind};
use serde_json::json;
use unicode_width::UnicodeWidthStr;
use wisp_protocol::events::{
    ConnectionCatalogSnapshot, ConnectionMethodSnapshot, ConnectionProviderSnapshot,
};

const KINDS: [OverlayKind; 15] = [
    OverlayKind::Theme,
    OverlayKind::TranscriptFind,
    OverlayKind::Logo,
    OverlayKind::PromptHistory,
    OverlayKind::Discovery,
    OverlayKind::Context,
    OverlayKind::GitDiff,
    OverlayKind::Queue,
    OverlayKind::Help,
    OverlayKind::Model,
    OverlayKind::Connection,
    OverlayKind::SessionTree,
    OverlayKind::Session,
    OverlayKind::Detail,
    OverlayKind::SidePanel,
];

fn base() -> LiveUi {
    let mut ui = LiveUi {
        state: UiState::new("fake".into(), None, None),
        ..LiveUi::default()
    };
    ui.editor.insert_paste("keep this\ndraft 👩‍💻");
    ui.editor
        .handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    ui.state
        .transcript
        .append_prompt("background prompt".into());
    ui.state.transcript.start_message(1);
    ui.state
        .transcript
        .append_message_delta(1, &"background row\n".repeat(60));
    ui
}

fn catalog(provider: &str) -> ConnectionCatalogSnapshot {
    ConnectionCatalogSnapshot {
        providers: vec![ConnectionProviderSnapshot {
            id: provider.into(),
            label: provider.into(),
            methods: vec![ConnectionMethodSnapshot {
                provider: provider.into(),
                label: "API key".into(),
                kind: "api_key".into(),
                source: "stored".into(),
                environment_variable: None,
                oauth_expires_at: None,
                has_stored_credential: true,
            }],
        }],
    }
}

fn session(id: &str) -> reducer::SessionSummary {
    reducer::SessionSummary {
        session_id: id.into(),
        session_path: format!("/{id}.jsonl"),
        name: Some(id.into()),
        updated_at: "2026-01-02T03:04:05Z".into(),
        entry_count: 1,
    }
}

fn tree(id: &str) -> reducer::SessionTreePage {
    reducer::SessionTreePage {
        session: None,
        active_leaf_id: None,
        total_node_count: 2,
        nodes: vec![reducer::SessionTreeNode {
            entry_id: id.into(),
            parent_id: None,
            created_at: "2026-01-02T03:04:05Z".into(),
            kind: reducer::SessionTreeNodeKind::Message,
            role: Some("user".into()),
            preview: id.into(),
            preview_truncated: false,
        }],
        truncated: true,
        next_after_entry_id: Some(id.into()),
    }
}

fn open(ui: &mut LiveUi, kind: OverlayKind) {
    match kind {
        OverlayKind::TranscriptFind => ui.transcript_find = Some(Default::default()),
        OverlayKind::Theme => ui.theme_picker = Some(ThemePicker::new(ui.theme.active)),
        OverlayKind::Logo => {
            ui.logo_picker = Some(LogoPicker::new(ui.logo_choice, ui.startup_logo))
        }
        OverlayKind::PromptHistory => {
            ui.prompt_history.record("earlier prompt".into());
            ui.open_prompt_history();
        }
        OverlayKind::Discovery => ui.discovery_view = Some(DiscoveryView::skills(None)),
        OverlayKind::GitDiff => ui.git_diff_view = Some(git_diff_view::GitDiffView::default()),
        OverlayKind::Context => ui.context_view = Some(context_view::ContextView::default()),
        OverlayKind::Queue => ui.queue_view = Some(queue_view::QueueView::default()),
        OverlayKind::Help => ui.command_help = Some(Help::default()),
        OverlayKind::Model => {
            let mut picker = ModelPicker::loading();
            picker.update_catalog(model_picker::tests::catalog());
            ui.model_picker = Some(picker);
        }
        OverlayKind::Connection => {
            ui.connection_panel = Some(ConnectionPanel::new(catalog("openai")))
        }
        OverlayKind::SessionTree => {
            ui.session_tree_picker = Some(SessionTreePicker::new(
                tree("entry-1"),
                SessionTreeView::Tree,
            ))
        }
        OverlayKind::Session => {
            ui.session_picker = Some(SessionPicker::new(
                vec![session("one"), session("two")],
                None,
            ))
        }
        // Closed width is zero, below what docks, so the toggle opens the overlay.
        OverlayKind::SidePanel => ui.side_panel.toggle(),
        OverlayKind::Detail => {
            let target = ui
                .state
                .transcript
                .observe_tool_call(tool_cards::ToolCallInput {
                    call_id: "read-1".into(),
                    name: "read".into(),
                    arguments: json!({"path":"README.md"}),
                    detail_source: tool_detail::ToolDetailSource::None,
                });
            let presentation = ToolDetailPresentation {
                kind: tool_detail::DetailPresentationKind::Read,
                title: "README.md".into(),
                summary: "retained detail".into(),
                additions: 0,
                deletions: 0,
                rows: vec![],
                truncated: false,
            };
            ui.detail_view.open(target, &presentation);
            ui.state.history.active_exact_detail = Some(reducer::ActiveExactDetail {
                target,
                presentation,
            });
        }
    }
}

fn draw(ui: &mut LiveUi, terminal: &mut Terminal<TestBackend>) {
    ui.draw(
        terminal,
        &ConnectionInfo {
            backend_version: "test".into(),
        },
    )
    .unwrap();
}

fn text(buffer: &Buffer) -> String {
    buffer.content.iter().map(|cell| cell.symbol()).collect()
}

fn key(code: KeyCode) -> Input {
    Input::Key(KeyEvent::new(code, KeyModifiers::NONE))
}
fn ctrl_c() -> Input {
    Input::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
}
fn command(receiver: &mut mpsc::Receiver<WriterMessage>) -> serde_json::Value {
    let WriterMessage::Frame { payload, .. } = receiver.try_recv().expect("one command") else {
        panic!("frame")
    };
    serde_json::from_slice(&payload).unwrap()
}

#[tokio::test]
async fn every_overlay_preserves_background_cells_draft_and_viewport_on_close() {
    for kind in KINDS {
        let mut ui = base();
        open(&mut ui, kind);
        let mut terminal = Terminal::new(TestBackend::new(100, 32)).unwrap();
        // Render the same background independently; opening detail can add a transcript card.
        // It lays out like the body beneath the top bar, one row shorter than the screen.
        let mut baseline = Terminal::new(TestBackend::new(100, 31)).unwrap();
        let mut viewport = ui.transcript_viewport.clone();
        let mut cache = TranscriptRowCache::default();
        baseline
            .draw(|frame| {
                ui::render_test_background(
                    frame,
                    &ui.state,
                    &mut viewport,
                    &mut cache,
                    &ui.editor,
                    &ConnectionInfo {
                        backend_version: "test".into(),
                    },
                    ui.notice.as_deref(),
                    Some(&ui.side_panel),
                )
            })
            .unwrap();
        let draft = ui.editor.clone();
        draw(&mut ui, &mut terminal);
        let screen = top_bar::split(terminal.backend().buffer().area).1;
        // The side panel lies at the right of the conversation rather than centred.
        let popup = if kind == OverlayKind::SidePanel {
            ui::docked_popup_area(
                screen,
                &ui.state,
                &ui.editor,
                &mut ui.composer_layout_cache,
                screen.height,
            )
            .map(side_panel::overlay_area)
        } else {
            ui::overlay_area(screen)
        }
        .unwrap();
        for y in 1..32 {
            for x in 0..100 {
                if !popup.contains((x, y).into()) {
                    assert_eq!(
                        terminal.backend().buffer()[(x, y)],
                        baseline.backend().buffer()[(x, y - 1)],
                        "{kind:?} at {x},{y}"
                    );
                }
            }
        }
        assert_eq!(ui.transcript_viewport, viewport, "{kind:?}");
        let (writer, mut receiver) = mpsc::channel(16);
        ui.handle_input(key(KeyCode::Esc), &writer, 8192)
            .await
            .unwrap();
        assert_eq!(ui.active_overlay(), None, "{kind:?}");
        draw(&mut ui, &mut terminal);
        assert_eq!(ui.editor, draft, "{kind:?}");
        assert_eq!(ui.transcript_viewport, viewport, "{kind:?}");
        // Closing a connection panel intentionally publishes a footer notice.
        baseline
            .draw(|frame| {
                ui::render_test_background(
                    frame,
                    &ui.state,
                    &mut viewport,
                    &mut cache,
                    &ui.editor,
                    &ConnectionInfo {
                        backend_version: "test".into(),
                    },
                    ui.notice.as_deref(),
                    Some(&ui.side_panel),
                )
            })
            .unwrap();
        assert_same_visible_cells(
            &below_top_bar(terminal.backend().buffer()),
            baseline.backend().buffer(),
            kind,
        );
        assert!(receiver.try_recv().is_err());
    }
}

/// The rows of `screen` beneath the top bar, as a buffer of their own.
fn below_top_bar(screen: &Buffer) -> Buffer {
    let body = top_bar::split(screen.area).1;
    let mut rows = Buffer::empty(Rect::new(0, 0, body.width, body.height));
    for y in 0..body.height {
        for x in 0..body.width {
            rows[(x, y)] = screen[(x, y + body.y)].clone();
        }
    }
    rows
}

/// Every cell matches, except the hidden half of a wide glyph: a terminal draws the
/// glyph over both cells, and an incremental redraw never rewrites the hidden one,
/// so it can keep an overlay's style after the overlay closes.
fn assert_same_visible_cells(live: &Buffer, baseline: &Buffer, kind: OverlayKind) {
    assert_eq!(live.area, baseline.area, "{kind:?}");
    for y in 0..live.area.height {
        for x in 0..live.area.width {
            let hidden = x > 0 && baseline[(x - 1, y)].symbol().width() > 1;
            if !hidden {
                assert_eq!(live[(x, y)], baseline[(x, y)], "{kind:?} at {x},{y}");
            }
        }
    }
}

#[test]
fn session_catalog_renders_across_themes_sizes_and_no_color() {
    for selected in theme::themes() {
        for no_color in [false, true] {
            for (width, height) in [(30, 9), (80, 24), (160, 40)] {
                let mut ui = base();
                ui.theme.active = selected;
                ui.no_color = no_color;
                open(&mut ui, OverlayKind::Session);
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                draw(&mut ui, &mut terminal);
                assert!(text(terminal.backend().buffer()).contains("Search:"));
                assert_eq!(
                    ui.session_picker.as_ref().unwrap().rendered_selection(),
                    Some("one")
                );
            }
        }
    }
}

#[test]
fn queue_overlay_renders_across_themes_sizes_and_no_color() {
    for selected in theme::themes() {
        for no_color in [false, true] {
            for (width, height) in [(30, 9), (80, 24), (160, 40)] {
                let mut ui = base();
                ui.theme.active = selected;
                ui.no_color = no_color;
                open(&mut ui, OverlayKind::Queue);
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                draw(&mut ui, &mut terminal);
                assert!(text(terminal.backend().buffer()).contains("Steering"));
                assert_eq!(ui.active_overlay(), Some(OverlayKind::Queue));
            }
        }
    }
}

#[tokio::test]
async fn queue_overlay_preserves_ctrl_c_cancellation_and_blocks_modified_activation() {
    let mut ui = base();
    ui.state.current_command = Some(ActiveCommand {
        id: "prompt".into(),
        command_type: ActiveCommandType::Prompt,
    });
    ui.state.view_status = ViewStatus::Running;
    ui.state.interaction_status = InteractionStatus::Running;
    ui.state.queue.management.token = Some("revision".into());
    open(&mut ui, OverlayKind::Queue);
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    draw(&mut ui, &mut terminal);
    let draft = ui.editor.clone();
    let (writer, mut receiver) = mpsc::channel(16);
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)),
        &writer,
        8192,
    )
    .await
    .unwrap();
    assert!(receiver.try_recv().is_err());
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        &writer,
        8192,
    )
    .await
    .unwrap();
    assert!(ui.state.cancel_requested);
    assert!(!ui.state.queue_management_available("revision"));
    assert_eq!(ui.editor, draft);
}

#[tokio::test]
async fn queue_management_frame_and_writer_failures_do_not_commit_local_mutations() {
    for closed in [false, true] {
        let mut ui = base();
        ui.state.current_command = Some(ActiveCommand {
            id: "prompt".into(),
            command_type: ActiveCommandType::Prompt,
        });
        ui.state.view_status = ViewStatus::Running;
        ui.state.interaction_status = InteractionStatus::Running;
        ui.state.queue.management.token = Some("revision".into());
        let draft = ui.editor.clone();
        let (writer, receiver) = mpsc::channel(16);
        if closed {
            drop(receiver);
        }
        let result = ui
            .dispatch_queue_action(
                UiAction::ManageQueue {
                    operation: reducer::queue_management::Operation::Clear(None),
                    expected_token: "revision".into(),
                },
                &writer,
                if closed { 8192 } else { 1 },
            )
            .await;
        assert_eq!(result.is_err(), closed);
        assert!(ui.state.queue.management.pending.is_none());
        assert_eq!(ui.state.queue.management.token.as_deref(), Some("revision"));
        assert_eq!(ui.editor, draft);
    }
}

#[test]
fn popup_clear_is_opaque_and_geometry_stays_bounded() {
    for (width, height) in [(29, 7), (30, 9), (30, 10), (30, 11), (80, 24), (160, 50)] {
        let area = top_bar::split(Rect::new(0, 0, width, height)).1;
        let mut ui = base();
        open(&mut ui, OverlayKind::Help);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        draw(&mut ui, &mut terminal);
        if let Some(popup) = ui::overlay_area(area) {
            assert_eq!(area.intersection(popup), popup);
            assert!((30..=100).contains(&popup.width));
            assert!((8..=28).contains(&popup.height));
            // Render the popup alone to prove that none of the underlying cells survive inside it.
            let mut isolated = Terminal::new(TestBackend::new(width, height)).unwrap();
            isolated
                .draw(|frame| {
                    ui::clear_overlay(frame, popup, ui.palette());
                    let _ = commands::render_help(
                        frame,
                        popup,
                        ui.command_help.as_ref().unwrap(),
                        None,
                        false,
                        None,
                        ui.palette(),
                        &ui.bindings,
                    );
                })
                .unwrap();
            for y in popup.y..popup.bottom() {
                for x in popup.x..popup.right() {
                    assert_eq!(
                        terminal.backend().buffer()[(x, y)],
                        isolated.backend().buffer()[(x, y)]
                    );
                }
            }
        } else {
            assert!(text(terminal.backend().buffer()).contains("terminal too"));
            assert!(ui.rendered_overlay.is_none());
        }
    }
}

#[tokio::test]
async fn streaming_updates_background_without_changing_scroll_intent_or_eating_input() {
    for scrolled in [false, true] {
        let mut ui = base();
        ui.state.current_command = Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        });
        ui.state.view_status = ViewStatus::Running;
        ui.state.interaction_status = InteractionStatus::Running;
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        draw(&mut ui, &mut terminal);
        let (writer, mut receiver) = mpsc::channel(16);
        if scrolled {
            ui.handle_input(key(KeyCode::PageUp), &writer, 8192)
                .await
                .unwrap();
            draw(&mut ui, &mut terminal);
        }
        let draft = ui.editor.clone();
        let before = ui.transcript_viewport.clone();
        open(&mut ui, OverlayKind::Help);
        draw(&mut ui, &mut terminal);
        for input in [
            key(KeyCode::Char('x')),
            Input::Paste("must not enter composer".into()),
            key(KeyCode::Enter),
        ] {
            ui.handle_input(input, &writer, 8192).await.unwrap();
        }
        ui.dispatch(
            UiAction::BackendEvent(BackendEvent::MessageDelta {
                turn: 1,
                delta: "NEWBG\n".into(),
                content_kind: MessageContentKind::Text,
            }),
            &writer,
            8192,
        )
        .await
        .unwrap();
        draw(&mut ui, &mut terminal);
        assert_eq!(ui.editor, draft);
        assert_eq!(ui.transcript_viewport.follows_tail(), !scrolled);
        if scrolled {
            assert!(ui.transcript_viewport.has_unseen_output());
        } else {
            assert!(text(terminal.backend().buffer()).contains("NEWBG"));
        }
        let updated = ui.transcript_viewport.clone();
        ui.handle_input(key(KeyCode::Esc), &writer, 8192)
            .await
            .unwrap();
        draw(&mut ui, &mut terminal);
        assert_eq!(ui.transcript_viewport, updated);
        assert_eq!(ui.editor, draft);
        assert!(receiver.try_recv().is_err());
        if !scrolled {
            assert_ne!(updated, before);
        }
    }
}

#[tokio::test]
async fn decisions_preempt_every_overlay_even_before_the_next_frame() {
    for kind in KINDS {
        for trust in [false, true] {
            for height in [9, 11, 12, 25] {
                let mut ui = base();
                open(&mut ui, kind);
                ui.state.current_command = Some(ActiveCommand {
                    id: "prompt-1".into(),
                    command_type: ActiveCommandType::Prompt,
                });
                ui.state.view_status = ViewStatus::Running;
                let mut terminal = Terminal::new(TestBackend::new(80, height)).unwrap();
                draw(&mut ui, &mut terminal);
                let (writer, mut receiver) = mpsc::channel(16);
                let event = if trust {
                    BackendEvent::TrustRequested {
                        request_id: "trust-1".into(),
                        project_path: "/project".into(),
                    }
                } else {
                    BackendEvent::ToolApprovalRequested(PendingApproval {
                        call_id: "call-1".into(),
                        name: "read".into(),
                        arguments: json!({}),
                        detail_source: tool_detail::ToolDetailSource::None,
                        safety: "read".into(),
                        grants_allowed: true,
                        session_only_yolo: false,
                        command_prefix: None,
                        prompt_reason: None,
                        outside_sandbox: false,
                        inspection: None,
                    })
                };
                let draft = ui.editor.clone();
                ui.dispatch(UiAction::BackendEvent(event), &writer, 8192)
                    .await
                    .unwrap();
                assert_eq!(ui.active_overlay(), None);
                ui.handle_input(key(KeyCode::Char('y')), &writer, 8192)
                    .await
                    .unwrap();
                ui.handle_input(Input::Paste("not a secret".into()), &writer, 8192)
                    .await
                    .unwrap();
                assert!(receiver.try_recv().is_err());
                assert_eq!(ui.editor, draft);
                draw(&mut ui, &mut terminal);
                assert!(text(terminal.backend().buffer()).contains(if trust {
                    "Trust this project?"
                } else {
                    "Allow read?"
                }));
                ui.handle_input(key(KeyCode::Char('y')), &writer, 8192)
                    .await
                    .unwrap();
                assert_eq!(
                    command(&mut receiver)["type"],
                    if trust { "trust" } else { "approval" }
                );
            }
        }
    }
}

#[tokio::test]
async fn session_replacement_navigation_and_resize_require_the_new_choice_to_be_drawn() {
    let mut ui = base();
    open(&mut ui, OverlayKind::Session);
    let (writer, mut receiver) = mpsc::channel(16);
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    for input in [key(KeyCode::Enter), key(KeyCode::Down), key(KeyCode::Enter)] {
        ui.handle_input(input, &writer, 8192).await.unwrap();
    }
    assert!(receiver.try_recv().is_err());
    draw(&mut ui, &mut terminal);
    ui.apply_effects(
        vec![
            UiEffect::SessionCatalogStarted("replacement".into()),
            UiEffect::ShowSessionPicker {
                command_id: "replacement".into(),
                navigation: reducer::CatalogNavigation::default(),
                sessions: vec![session("replacement")],
                selected_session_id: None,
            },
        ],
        &writer,
        8192,
    )
    .await
    .unwrap();
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert!(receiver.try_recv().is_err());
    draw(&mut ui, &mut terminal);
    ui.handle_input(Input::Redraw, &writer, 8192).await.unwrap();
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert!(receiver.try_recv().is_err());
    terminal.backend_mut().resize(29, 7);
    terminal.autoresize().unwrap();
    draw(&mut ui, &mut terminal);
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert!(receiver.try_recv().is_err());
    terminal.backend_mut().resize(80, 24);
    terminal.autoresize().unwrap();
    draw(&mut ui, &mut terminal);
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(command(&mut receiver)["session_id"], "replacement");
}

#[tokio::test]
async fn connection_refresh_cannot_retarget_disconnect_before_redraw_and_secret_d_is_literal() {
    let mut ui = base();
    open(&mut ui, OverlayKind::Connection);
    let (writer, mut receiver) = mpsc::channel(16);
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    draw(&mut ui, &mut terminal);
    ui.apply_effects(
        vec![UiEffect::ConnectionCatalogUpdated(catalog("anthropic"))],
        &writer,
        8192,
    )
    .await
    .unwrap();
    ui.handle_input(key(KeyCode::Char('d')), &writer, 8192)
        .await
        .unwrap();
    assert!(receiver.try_recv().is_err());
    draw(&mut ui, &mut terminal);
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    for c in "odd-secret".chars() {
        ui.handle_input(key(KeyCode::Char(c)), &writer, 8192)
            .await
            .unwrap();
    }
    assert_eq!(
        ui.connection_panel.as_ref().unwrap().pending_api_key(),
        Some(("anthropic", "odd-secret"))
    );
    assert!(!text(terminal.backend().buffer()).contains("odd-secret"));
    draw(&mut ui, &mut terminal);
    assert!(!text(terminal.backend().buffer()).contains("odd-secret"));
    ui.handle_input(key(KeyCode::Esc), &writer, 8192)
        .await
        .unwrap();
    assert!(ui.connection_panel.is_none());
    assert!(receiver.try_recv().is_err());
    assert!(!ui.editor.text().contains("secret"));
    assert!(ui.prompt_history.is_empty());
}

#[tokio::test]
async fn closed_tree_does_not_reopen_on_late_page_and_ctrl_c_keeps_its_existing_meaning() {
    let (writer, mut receiver) = mpsc::channel(16);
    let mut ui = base();
    open(&mut ui, OverlayKind::SessionTree);
    ui.handle_input(key(KeyCode::Esc), &writer, 8192)
        .await
        .unwrap();
    ui.apply_effects(
        vec![UiEffect::ShowSessionTreePage {
            view: SessionTreeView::Tree,
            page: tree("entry-2"),
            append: true,
        }],
        &writer,
        8192,
    )
    .await
    .unwrap();
    assert!(ui.session_tree_picker.is_none());
    assert!(receiver.try_recv().is_err());
    for kind in [
        OverlayKind::Session,
        OverlayKind::SessionTree,
        OverlayKind::Detail,
    ] {
        let mut ui = base();
        open(&mut ui, kind);
        assert_eq!(
            ui.handle_input(ctrl_c(), &writer, 8192).await.unwrap(),
            LoopControl::Exit
        );
    }
    let mut ui = base();
    open(&mut ui, OverlayKind::Help);
    assert_eq!(
        ui.handle_input(ctrl_c(), &writer, 8192).await.unwrap(),
        LoopControl::Continue
    );
    assert!(ui.command_help.is_none());
}

#[tokio::test]
async fn ignored_paste_cannot_leave_a_picker_waiting_forever_for_a_redraw() {
    for kind in [
        OverlayKind::Session,
        OverlayKind::SessionTree,
        OverlayKind::Model,
        OverlayKind::Discovery,
    ] {
        let mut ui = base();
        open(&mut ui, kind);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        draw(&mut ui, &mut terminal);
        let (writer, mut receiver) = mpsc::channel(16);
        assert!(!ui.render_pending);
        ui.handle_input(Input::Paste("ignored".into()), &writer, 8192)
            .await
            .unwrap();
        assert!(
            ui.render_pending,
            "invalidated selections need a scheduled frame: {kind:?}"
        );
        ui.handle_input(key(KeyCode::Enter), &writer, 8192)
            .await
            .unwrap();
        assert!(receiver.try_recv().is_err());
        draw(&mut ui, &mut terminal);
        assert_eq!(ui.rendered_overlay, Some(kind));
    }
}

#[tokio::test]
async fn cursor_belongs_to_the_focused_surface_and_returns_to_the_exact_draft_position() {
    let mut ui = base();
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    draw(&mut ui, &mut terminal);
    let position = terminal.backend_mut().get_cursor_position().unwrap();
    open(&mut ui, OverlayKind::Help);
    draw(&mut ui, &mut terminal);
    let mut hidden = terminal.backend().clone();
    hidden.hide_cursor().unwrap();
    assert_eq!(
        terminal.backend(),
        &hidden,
        "read-only modal must hide the composer cursor"
    );
    let (writer, _receiver) = mpsc::channel(16);
    ui.handle_input(key(KeyCode::Esc), &writer, 8192)
        .await
        .unwrap();
    draw(&mut ui, &mut terminal);
    let mut shown = terminal.backend().clone();
    shown.show_cursor().unwrap();
    assert_eq!(terminal.backend(), &shown);
    assert_eq!(
        terminal.backend_mut().get_cursor_position().unwrap(),
        position
    );
    ui.open_prompt_history();
    draw(&mut ui, &mut terminal);
    let cursor = terminal.backend_mut().get_cursor_position().unwrap();
    assert!(
        ui::overlay_area(terminal.backend().buffer().area)
            .unwrap()
            .contains(cursor)
    );
    assert_ne!(cursor, position);
    let mut shown = terminal.backend().clone();
    shown.show_cursor().unwrap();
    assert_eq!(terminal.backend(), &shown);
}

#[tokio::test]
async fn a_device_login_can_finish_while_suppressed_and_decision_keys_do_not_cancel_it() {
    let mut ui = base();
    open(&mut ui, OverlayKind::Connection);
    ui.connection_panel
        .as_mut()
        .unwrap()
        .begin_device_code("openai-codex".into());
    ui.state.current_command = Some(ActiveCommand {
        id: "prompt-1".into(),
        command_type: ActiveCommandType::Prompt,
    });
    ui.state.view_status = ViewStatus::Running;
    let (writer, mut receiver) = mpsc::channel(16);
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    draw(&mut ui, &mut terminal);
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
    ui.apply_effects(
        vec![
            UiEffect::ShowDeviceCode(wisp_protocol::events::DeviceCodeChallenge {
                provider: "openai-codex".into(),
                verification_uri: "https://example.invalid/device".into(),
                user_code: "CODE".into(),
            }),
            UiEffect::FinishDeviceCode,
        ],
        &writer,
        8192,
    )
    .await
    .unwrap();
    assert_eq!(ui.active_overlay(), None);
    draw(&mut ui, &mut terminal);
    ui.handle_input(key(KeyCode::Esc), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(command(&mut receiver)["type"], "trust");
    assert!(
        receiver.try_recv().is_err(),
        "decision escape must not dispatch device-code cancellation"
    );
    assert!(ui.connection_panel.is_some());
    // Simulate the decision settling; the retained panel must show its current picker mode.
    ui.state.view_status = ViewStatus::Idle;
    ui.state.pending_trust_request_id = None;
    ui.state.current_command = None;
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert!(
        ui.connection_panel
            .as_ref()
            .unwrap()
            .pending_api_key()
            .is_none()
    );
    draw(&mut ui, &mut terminal);
    assert!(text(terminal.backend().buffer()).contains("API key"));
    assert!(!text(terminal.backend().buffer()).contains("CODE"));
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert!(
        !ui.connection_panel
            .as_ref()
            .unwrap()
            .key_activates(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE)),
        "the completed login returns to an actionable picker after redraw"
    );
}

#[tokio::test]
async fn wide_characters_at_popup_edges_do_not_damage_the_popup_or_restored_transcript() {
    let (writer, _receiver) = mpsc::channel(16);
    for width in [80, 81, 82] {
        let mut ui = base();
        ui.state
            .transcript
            .append_message_delta(1, &format!("{}\n", "界".repeat(45)).repeat(40));
        let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
        draw(&mut ui, &mut terminal);
        let original = terminal.backend().buffer().clone();
        open(&mut ui, OverlayKind::Help);
        draw(&mut ui, &mut terminal);
        let popup = ui::overlay_area(top_bar::split(terminal.backend().buffer().area).1).unwrap();
        let mut isolated = Terminal::new(TestBackend::new(width, 24)).unwrap();
        isolated
            .draw(|frame| {
                ui::clear_overlay(frame, popup, ui.palette());
                let _ = commands::render_help(
                    frame,
                    popup,
                    ui.command_help.as_ref().unwrap(),
                    None,
                    false,
                    None,
                    ui.palette(),
                    &ui.bindings,
                );
            })
            .unwrap();
        for y in popup.y..popup.bottom() {
            for x in popup.x..popup.right() {
                assert_eq!(
                    terminal.backend().buffer()[(x, y)],
                    isolated.backend().buffer()[(x, y)],
                    "popup edge at {x},{y}, terminal width {width}"
                );
            }
        }
        ui.handle_input(key(KeyCode::Esc), &writer, 8192)
            .await
            .unwrap();
        draw(&mut ui, &mut terminal);
        // TestBackend retains old values under a wide glyph; terminals overwrite those
        // trailing cells when drawing the glyph. Compare every visible cell instead.
        for y in original.area.y..original.area.bottom() {
            let mut x = original.area.x;
            while x < original.area.right() {
                let expected = &original[(x, y)];
                assert_eq!(
                    &terminal.backend().buffer()[(x, y)],
                    expected,
                    "restored cell at {x},{y}, terminal width {width}"
                );
                x += expected.symbol().width().max(1) as u16;
            }
        }
    }
}

#[tokio::test]
async fn api_key_entry_docks_above_the_composer_and_shows_its_cursor() {
    let mut ui = base();
    ui.connection_panel = Some(ConnectionPanel::new(catalog("anthropic")));
    let (writer, _receiver) = mpsc::channel(16);
    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
    draw(&mut ui, &mut terminal);
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    ui.handle_input(Input::Paste("sk-ant-1".into()), &writer, 8192)
        .await
        .unwrap();
    draw(&mut ui, &mut terminal);
    let buffer = terminal.backend().buffer().clone();
    let rows: Vec<String> = (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect()
        })
        .collect();
    let top = rows
        .iter()
        .position(|row| row.contains("API key: anthropic"))
        .expect("API key panel");
    let composer = rows
        .iter()
        .rposition(|row| row.contains("› keep this"))
        .expect("retained composer draft")
        - 1;
    assert!(rows[composer].trim().is_empty());
    // Docked: the panel's bottom border sits directly above the composer.
    assert_eq!(
        top + usize::from(connection_panel::API_KEY_PANEL_HEIGHT),
        composer,
        "{}",
        rows.join("\n")
    );
    let cursor = terminal.get_cursor_position().unwrap();
    assert_eq!(usize::from(cursor.y), top + 1);
    assert!(rows[top + 1].contains("› ••••••••"), "{}", rows.join("\n"));
}

fn panel_key() -> Input {
    Input::Key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL))
}

#[tokio::test]
async fn panel_key_follows_width() {
    let (writer, _receiver) = mpsc::channel(16);
    // Too narrow to dock: Ctrl+P lays the panel over the transcript, above the
    // composer and its draft, and Esc closes it.
    let mut ui = base();
    let mut terminal = Terminal::new(TestBackend::new(100, 32)).unwrap();
    draw(&mut ui, &mut terminal);
    assert!(!text(terminal.backend().buffer()).contains("↑↓ move · Enter open · Esc return"));
    ui.handle_input(panel_key(), &writer, 8192).await.unwrap();
    assert_eq!(ui.active_overlay(), Some(OverlayKind::SidePanel));
    draw(&mut ui, &mut terminal);
    let screen = text(terminal.backend().buffer());
    assert!(
        screen.contains("↑↓ move · Enter open · Esc return"),
        "{screen}"
    );
    assert!(screen.contains("keep this"), "{screen}");
    ui.handle_input(key(KeyCode::Esc), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(ui.active_overlay(), None);

    // Wide enough: the panel docks unasked, Ctrl+P hides it, and an overlay left
    // open by a narrow terminal docks when the terminal widens.
    let mut ui = base();
    let mut wide = Terminal::new(TestBackend::new(200, 32)).unwrap();
    draw(&mut ui, &mut wide);
    assert!(ui.side_panel.docked());
    assert!(text(wide.backend().buffer()).contains("Ctrl+P hide"));
    ui.handle_input(panel_key(), &writer, 8192).await.unwrap();
    draw(&mut ui, &mut wide);
    assert!(!ui.side_panel.docked());

    let mut ui = base();
    draw(&mut ui, &mut terminal);
    ui.handle_input(panel_key(), &writer, 8192).await.unwrap();
    draw(&mut ui, &mut wide);
    assert_eq!(ui.active_overlay(), None);
    assert!(text(wide.backend().buffer()).contains("Ctrl+P hide"));
}

#[tokio::test]
async fn panel_enter_opens_diff() {
    let (writer, _receiver) = mpsc::channel(16);
    let mut terminal = Terminal::new(TestBackend::new(100, 32)).unwrap();
    let mut ui = base();
    ui.state.git_diff.snapshot = Some(std::sync::Arc::new(reducer::git_diff::GitDiffSnapshot {
        generation: 1,
        head: "abc".into(),
        truncated: false,
        files: vec![reducer::git_diff::GitDiffFile {
            path: "src/lib.rs".into(),
            status: "modified".into(),
            before: "a\n".into(),
            after: "b\n".into(),
            notice: String::new(),
            ..Default::default()
        }],
    }));
    draw(&mut ui, &mut terminal);
    ui.handle_input(panel_key(), &writer, 8192).await.unwrap();
    draw(&mut ui, &mut terminal);
    // Typed keys go to the panel, not the composer.
    ui.handle_input(key(KeyCode::Char('x')), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(ui.active_overlay(), Some(OverlayKind::SidePanel));
    // Move off the disclosure heading onto the first file. Enter acts only on
    // a focus the user has seen drawn.
    ui.handle_input(key(KeyCode::Down), &writer, 8192)
        .await
        .unwrap();
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(ui.active_overlay(), Some(OverlayKind::SidePanel));
    // Once drawn, Enter on the file opens /diff and keeps the draft.
    draw(&mut ui, &mut terminal);
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(ui.active_overlay(), Some(OverlayKind::GitDiff));
    assert!(!ui.side_panel.overlay_open());
    assert!(
        ui.editor.text().starts_with("keep this"),
        "{}",
        ui.editor.text()
    );
}

#[tokio::test]
async fn panel_overlay_yields_to_ctrl_c_decisions_and_overlays() {
    let (writer, mut receiver) = mpsc::channel(16);
    let mut terminal = Terminal::new(TestBackend::new(100, 32)).unwrap();

    // Ctrl+C closes the overlay rather than quitting an idle session.
    let mut ui = base();
    draw(&mut ui, &mut terminal);
    ui.handle_input(panel_key(), &writer, 8192).await.unwrap();
    assert_eq!(
        ui.handle_input(ctrl_c(), &writer, 8192).await.unwrap(),
        LoopControl::Continue
    );
    assert_eq!(ui.active_overlay(), None);

    // An approval closes the overlay, and Ctrl+P cannot lay it over the decision.
    let mut ui = base();
    ui.state.current_command = Some(ActiveCommand {
        id: "prompt-1".into(),
        command_type: ActiveCommandType::Prompt,
    });
    ui.state.view_status = ViewStatus::Running;
    draw(&mut ui, &mut terminal);
    ui.handle_input(panel_key(), &writer, 8192).await.unwrap();
    ui.dispatch(
        UiAction::BackendEvent(BackendEvent::ToolApprovalRequested(PendingApproval {
            call_id: "call-1".into(),
            name: "read".into(),
            arguments: json!({}),
            detail_source: tool_detail::ToolDetailSource::None,
            safety: "read".into(),
            grants_allowed: true,
            session_only_yolo: false,
            command_prefix: None,
            prompt_reason: None,
            outside_sandbox: false,
            inspection: None,
        })),
        &writer,
        8192,
    )
    .await
    .unwrap();
    assert!(!ui.side_panel.overlay_open());
    ui.handle_input(panel_key(), &writer, 8192).await.unwrap();
    assert!(!ui.side_panel.overlay_open());
    while receiver.try_recv().is_ok() {}

    // Under another overlay, Ctrl+P does not open a hidden panel.
    let mut ui = base();
    open(&mut ui, OverlayKind::Context);
    draw(&mut ui, &mut terminal);
    ui.handle_input(panel_key(), &writer, 8192).await.unwrap();
    assert!(!ui.side_panel.overlay_open());
}

fn edited_snapshot() -> std::sync::Arc<reducer::git_diff::GitDiffSnapshot> {
    use reducer::git_diff::{GitDiffEdit, GitDiffFile, GitDiffSnapshot};
    std::sync::Arc::new(GitDiffSnapshot {
        generation: 1,
        head: "abc".into(),
        truncated: false,
        files: vec![GitDiffFile {
            path: "src/lib.rs".into(),
            status: "modified".into(),
            before: "a\n".into(),
            after: "b\n".into(),
            edits: vec![GitDiffEdit {
                call_id: "edit-1".into(),
                entry_id: String::new(),
                tool: "edit".into(),
            }],
            ..Default::default()
        }],
    })
}

#[tokio::test]
async fn changed_file_click_shows_diff() {
    use crossterm::event::{MouseButton, MouseEventKind};

    for (width, retained_card, target) in [
        (80, false, "lib.rs"),
        (160, true, "lib.rs"),
        (160, true, "src"),
    ] {
        let (writer, mut receiver) = mpsc::channel(16);
        let mut ui = base();
        ui.mouse_enabled = true;
        if retained_card {
            finished_edit(&mut ui, "edit-1");
        }
        let mut snapshot = (*edited_snapshot()).clone();
        snapshot.files[0].before = "old contents\n".into();
        snapshot.files[0].after = "new contents\n".into();
        let snapshot = std::sync::Arc::new(snapshot);
        ui.state.git_diff.snapshot = Some(snapshot.clone());
        ui.state.current_command = Some(ActiveCommand {
            id: "prompt-1".into(),
            command_type: ActiveCommandType::Prompt,
        });
        ui.state.view_status = ViewStatus::Running;
        let active_command = ui.state.current_command.clone();
        let draft = ui.editor.text().to_owned();
        let mut terminal = Terminal::new(TestBackend::new(width, 40)).unwrap();
        draw(&mut ui, &mut terminal);
        if !ui.side_panel.docked() {
            ui.side_panel.focus();
            draw(&mut ui, &mut terminal);
        }
        let buffer = terminal.backend().buffer();
        let panel = if ui.side_panel.docked() {
            ui.side_panel.split(buffer.area).1
        } else {
            side_panel::overlay_area(buffer.area)
        };
        let row = (panel.y..panel.bottom())
            .find(|row| {
                (panel.x..panel.right())
                    .map(|column| buffer[(column, *row)].symbol())
                    .collect::<String>()
                    .contains(target)
            })
            .expect("changed file row");
        ui.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: panel.x + 4,
                row,
                modifiers: KeyModifiers::NONE,
            },
            &writer,
            8192,
        )
        .await
        .unwrap();
        assert_eq!(ui.active_overlay(), Some(OverlayKind::GitDiff));
        assert!(ui.notice.is_none(), "{:?}", ui.notice);
        assert_eq!(ui.editor.text(), draft);
        assert_eq!(ui.state.current_command, active_command);
        // Opening the view requests a fresh snapshot; render its correlated result.
        let request = command(&mut receiver);
        assert_eq!(request["type"], "get_git_diff");
        let command_id = request["id"].as_str().unwrap().to_owned();
        for event in [
            BackendEvent::GitDiffReported {
                command_id: command_id.clone(),
                snapshot: Ok(snapshot),
            },
            BackendEvent::CommandFinished {
                command_id,
                command_type: "get_git_diff".into(),
                ok: true,
                error: None,
            },
        ] {
            ui.dispatch(UiAction::BackendEvent(event), &writer, 8192)
                .await
                .unwrap();
        }
        draw(&mut ui, &mut terminal);
        let mut shown = text(terminal.backend().buffer());
        if !shown.contains("old contents") {
            // Narrow terminals open /diff on the file list (folder row first);
            // Down selects the file and Enter opens its diff.
            for code in [KeyCode::Down, KeyCode::Enter] {
                ui.handle_input(key(code), &writer, 8192).await.unwrap();
                draw(&mut ui, &mut terminal);
            }
            shown = text(terminal.backend().buffer());
        }
        assert!(shown.contains("old contents"), "{shown}");
        assert!(shown.contains("new contents"), "{shown}");
    }
}

#[tokio::test]
async fn diff_enter_jumps_to_card() {
    let (writer, _receiver) = mpsc::channel(16);
    let mut terminal = Terminal::new(TestBackend::new(160, 32)).unwrap();
    let mut ui = base();
    let card = ui
        .state
        .transcript
        .observe_tool_call(tool_cards::ToolCallInput {
            call_id: "edit-1".into(),
            name: "edit".into(),
            arguments: json!({"path": "src/lib.rs", "edits": []}),
            detail_source: tool_detail::ToolDetailSource::None,
        });
    ui.state.git_diff.snapshot = Some(edited_snapshot());
    ui.git_diff_view = Some(git_diff_view::GitDiffView::default());
    draw(&mut ui, &mut terminal);
    // Tree focus: Enter opens the file in the diff pane; there, Enter jumps.
    ui.handle_input(key(KeyCode::Down), &writer, 8192)
        .await
        .unwrap();
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(ui.active_overlay(), Some(OverlayKind::GitDiff));
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(ui.active_overlay(), None);
    assert!(ui.transcript_row_cache.fold().is_expanded(card));
    assert_eq!(
        ui.transcript_viewport
            .scrolled_top()
            .map(|top| top.entry_id),
        Some(card)
    );
}

#[tokio::test]
async fn missing_card_opens_diff() {
    let (writer, _receiver) = mpsc::channel(16);
    let mut ui = base();
    ui.state.git_diff.snapshot = Some(edited_snapshot());
    ui.jump_to_edit(
        git_diff_view::EditCard {
            call_id: "gone".into(),
            entry_id: String::new(),
            path: "src/lib.rs".into(),
        },
        &writer,
        8192,
    )
    .await
    .unwrap();
    assert_eq!(ui.active_overlay(), Some(OverlayKind::GitDiff));
    assert!(
        ui.notice
            .as_deref()
            .unwrap()
            .contains("not in the transcript")
    );
}

fn finished_edit(ui: &mut LiveUi, call_id: &str) -> crate::transcript::TranscriptEntryId {
    let card = ui
        .state
        .transcript
        .observe_tool_call(tool_cards::ToolCallInput {
            call_id: call_id.into(),
            name: "edit".into(),
            arguments: json!({"path": "src/lib.rs", "edits": []}),
            detail_source: tool_detail::ToolDetailSource::None,
        });
    ui.state
        .transcript
        .observe_tool_result(tool_cards::ToolResultInput {
            nested: Default::default(),
            call_id: call_id.into(),
            name: "edit".into(),
            output: "Applied 1 edit(s) to src/lib.rs".into(),
            output_tail: None,
            output_source_bytes: 0,
            output_source_lines: 1,
            output_projection_cut_mid_line: false,
            is_error: false,
            failure_code: None,
            retryable: false,
            recovery_hint: None,
            exit_code: None,
            output_has_exit_status: false,
            before_text: None,
            created: false,
            summary: None,
            truncated: false,
            process_id: None,
            process_state: None,
            process_error: None,
            stdout: None,
            stdout_source_bytes: 0,
            stderr: None,
            stderr_source_bytes: 0,
            stdout_truncated: false,
            stderr_truncated: false,
            stdout_dropped_bytes: 0,
            stderr_dropped_bytes: 0,
            duration_ms: None,
            started_at_ms: None,
            process_started_at_ms: None,
            process_ended_at_ms: None,
            edit_locations: Vec::new(),
            images: Vec::new(),
            image_parts: Vec::new(),
        });
    card
}

#[tokio::test]
async fn jump_opens_folded_group() {
    let (writer, _receiver) = mpsc::channel(16);
    let mut terminal = Terminal::new(TestBackend::new(160, 32)).unwrap();
    let mut ui = base();
    ui.transcript_row_cache = TranscriptRowCache::medium();
    finished_edit(&mut ui, "edit-0");
    let card = finished_edit(&mut ui, "edit-1");
    let (_, members) =
        crate::transcript_view::card_run(&ui.state.transcript, card).expect("edits group");
    assert!(!ui.transcript_row_cache.fold().is_run_expanded(&members));
    draw(&mut ui, &mut terminal);
    ui.jump_to_edit(
        git_diff_view::EditCard {
            call_id: "edit-1".into(),
            entry_id: String::new(),
            path: "src/lib.rs".into(),
        },
        &writer,
        8192,
    )
    .await
    .unwrap();
    assert!(ui.transcript_row_cache.fold().is_run_expanded(&members));
    assert!(ui.transcript_row_cache.fold().is_expanded(card));
    draw(&mut ui, &mut terminal);
    assert_eq!(
        ui.transcript_viewport
            .scrolled_top()
            .map(|top| top.entry_id),
        Some(card)
    );
}

#[tokio::test]
async fn diff_keeps_open_without_card() {
    let (writer, _receiver) = mpsc::channel(16);
    let mut terminal = Terminal::new(TestBackend::new(160, 32)).unwrap();
    let mut ui = base();
    ui.state.git_diff.snapshot = Some(edited_snapshot());
    ui.git_diff_view = Some(git_diff_view::GitDiffView::default());
    draw(&mut ui, &mut terminal);
    for code in [KeyCode::Down, KeyCode::Enter, KeyCode::Enter] {
        ui.handle_input(key(code), &writer, 8192).await.unwrap();
    }
    assert_eq!(ui.active_overlay(), Some(OverlayKind::GitDiff));
    assert!(
        ui.notice
            .as_deref()
            .unwrap()
            .contains("not in the transcript")
    );
}

#[tokio::test]
async fn rewind_forks_selected_prompt() {
    let (writer, mut receiver) = mpsc::channel(16);
    let mut ui = base();
    ui.editor.clear();
    ui.state.input_ready = true;
    let session = reducer::SessionIdentity {
        session_id: "source".into(),
        session_path: "/source.jsonl".into(),
        session_name: None,
    };
    ui.state.selected_session = Some(session.clone());
    ui.state.history.active_leaf_id = Some("leaf-a".into());
    ui.handle_input(key(KeyCode::Esc), &writer, 8192)
        .await
        .unwrap();
    assert!(receiver.try_recv().is_err());
    ui.handle_input(key(KeyCode::Esc), &writer, 8192)
        .await
        .unwrap();
    let request = command(&mut receiver);
    assert_eq!(request["type"], "get_session_tree");
    assert_eq!(request["view"], "prompts");

    let mut page = tree("new prompt");
    page.nodes.push(tree("older prompt").nodes.remove(0));
    page.session = Some(session);
    page.active_leaf_id = Some("leaf-a".into());
    page.truncated = false;
    page.next_after_entry_id = None;
    let id = request["id"].as_str().unwrap();
    for event in [
        BackendEvent::SessionTreeReported {
            command_id: id.into(),
            page,
        },
        BackendEvent::CommandFinished {
            command_id: id.into(),
            command_type: "get_session_tree".into(),
            ok: true,
            error: None,
        },
    ] {
        ui.dispatch(UiAction::BackendEvent(event), &writer, 8192)
            .await
            .unwrap();
    }
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    draw(&mut ui, &mut terminal);
    let screen = text(terminal.backend().buffer());
    assert!(screen.contains("rewind to a prompt"));
    assert!(screen.contains("Keep current files."));
    assert!(screen.find("new prompt").unwrap() < screen.find("older prompt").unwrap());
    ui.handle_input(key(KeyCode::Down), &writer, 8192)
        .await
        .unwrap();
    draw(&mut ui, &mut terminal);
    ui.handle_input(key(KeyCode::Enter), &writer, 8192)
        .await
        .unwrap();
    let fork = command(&mut receiver);
    assert_eq!(fork["type"], "fork_session");
    assert_eq!(fork["entry_id"], "older prompt");
    assert_eq!(fork["expected_active_leaf_id"], "leaf-a");
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn rewind_requires_idle_empty_composer() {
    let (writer, mut receiver) = mpsc::channel(16);
    let mut ui = base();
    ui.state.input_ready = true;
    for _ in 0..2 {
        ui.handle_input(key(KeyCode::Esc), &writer, 8192)
            .await
            .unwrap();
    }
    assert!(ui.editor.text().starts_with("keep this"));
    assert!(ui.last_rewind_escape.is_none());
    ui.editor.clear();
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    let now = Instant::now();
    assert!(!ui.rewind_shortcut(esc, now));
    assert!(!ui.rewind_shortcut(esc, now + Duration::from_secs(1)));
    ui.handle_input(key(KeyCode::Char('a')), &writer, 8192)
        .await
        .unwrap();
    assert!(ui.last_rewind_escape.is_none());
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn ctrl_t_opens_tree() {
    let (writer, _receiver) = mpsc::channel(16);
    let mut ui = base();
    let theme = ui.theme.active.slug.clone();
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL)),
        &writer,
        8192,
    )
    .await
    .unwrap();
    // The tree's request ran: without a saved session it says so. The theme stays.
    assert_eq!(
        ui.notice.as_deref(),
        Some("No persisted session is selected.")
    );
    assert_eq!(ui.theme.active.slug, theme);
}

#[tokio::test]
async fn ctrl_t_keeps_draft() {
    let (writer, mut receiver) = mpsc::channel(16);
    let mut ui = base();
    ui.state.input_ready = true;
    ui.state.selected_session = Some(reducer::SessionIdentity {
        session_id: "session-1".into(),
        session_path: "/sessions/one.jsonl".into(),
        session_name: None,
    });
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL)),
        &writer,
        8192,
    )
    .await
    .unwrap();
    // The tree is requested, and unlike /tree the shortcut leaves the draft.
    assert!(matches!(
        ui.state.session_operation,
        Some(reducer::SessionOperation::LoadingTree { .. })
    ));
    assert!(receiver.try_recv().is_ok());
    assert!(
        ui.editor.text().starts_with("keep this"),
        "{}",
        ui.editor.text()
    );
}

#[tokio::test]
async fn jump_follows_result_entry() {
    // A provider reused a call ID: the edit names its result's entry, which picks
    // the card the call ID alone cannot.
    let (writer, _receiver) = mpsc::channel(16);
    let mut ui = base();
    let first = finished_edit(&mut ui, "edit-a");
    let second = finished_edit(&mut ui, "edit-b");
    ui.state.transcript.add_live_origin(second, "entry-b");
    ui.jump_to_edit(
        git_diff_view::EditCard {
            call_id: "edit-a".into(),
            entry_id: "entry-b".into(),
            path: "src/lib.rs".into(),
        },
        &writer,
        8192,
    )
    .await
    .unwrap();
    assert!(ui.transcript_row_cache.fold().is_expanded(second));
    assert!(!ui.transcript_row_cache.fold().is_expanded(first));
}

#[tokio::test]
async fn bound_queue_key_opens_queue_and_requests_its_state() {
    let mut ui = base();
    ui.bindings = Bindings::from_json(r#"{"queue.manage":["F5"]}"#).unwrap();
    ui.render_pending = false;
    let (writer, mut receiver) = mpsc::channel(8);
    ui.handle_input(key(KeyCode::F(5)), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(ui.active_overlay(), Some(OverlayKind::Queue));
    assert!(ui.render_pending);
    assert_eq!(command(&mut receiver)["type"], "get_queue_state");
}

#[tokio::test]
async fn r_reloads_context_and_help_overlays() {
    for (kind, command_type) in [
        (OverlayKind::Context, "get_session_stats"),
        (OverlayKind::Help, "get_commands"),
    ] {
        let mut ui = base();
        open(&mut ui, kind);
        ui.render_pending = false;
        let (writer, mut receiver) = mpsc::channel(8);
        ui.handle_input(key(KeyCode::Char('r')), &writer, 8192)
            .await
            .unwrap();
        assert_eq!(ui.active_overlay(), Some(kind));
        assert!(ui.render_pending, "{kind:?}");
        assert_eq!(command(&mut receiver)["type"], command_type, "{kind:?}");
    }
}

fn retained_edit(
    ui: &mut LiveUi,
    call_id: &str,
    edits: serde_json::Value,
) -> crate::transcript::TranscriptEntryId {
    let BackendEvent::ToolCall(call) = BackendEvent::from_projection_value(&json!({
        "type": "tool.call", "call_id": call_id, "name": "edit",
        "arguments": {"path": "file.txt", "edits": edits}
    }))
    .unwrap() else {
        panic!("tool call")
    };
    let id = ui.state.transcript.observe_tool_call(call);
    let BackendEvent::ToolResult(result) = BackendEvent::from_projection_value(&json!({
        "type": "tool.result", "message_entry_id": null, "call_id": call_id, "name": "edit",
        "output": "Applied edits", "is_error": false
    }))
    .unwrap() else {
        panic!("tool result")
    };
    ui.state.transcript.observe_tool_result(*result);
    id
}

fn open_detail(ui: &mut LiveUi, id: crate::transcript::TranscriptEntryId) {
    let detail = retained_detail(&ui.state, id).unwrap().clone();
    ui.detail_view.open(id, &detail);
    ui.browse_selected = Some(BrowseTarget::Entry(id));
}

async fn press(ui: &mut LiveUi, code: KeyCode) {
    let (writer, mut received) = mpsc::channel(8);
    ui.render_pending = false;
    ui.handle_input(key(code), &writer, 8192).await.unwrap();
    assert!(received.try_recv().is_err());
}

#[tokio::test]
async fn diff_keys_scroll_and_jump() {
    let mut ui = base();
    let lines = |prefix: &str| {
        (0..20)
            .map(|n| format!("{prefix} {n}\n"))
            .collect::<Vec<_>>()
            .concat()
    };
    let id = retained_edit(
        &mut ui,
        "edit-hunks",
        json!([
            {"oldText": lines("old a"), "newText": lines("new a")},
            {"oldText": lines("old b"), "newText": lines("new b")},
        ]),
    );
    open_detail(&mut ui, id);
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    draw(&mut ui, &mut terminal);
    let top = |ui: &LiveUi| ui.detail_view.review.top_key().unwrap();
    let first = top(&ui);

    press(&mut ui, KeyCode::Down).await;
    assert!(ui.render_pending);
    let second = top(&ui);
    assert!(second > first);
    press(&mut ui, KeyCode::Down).await;
    press(&mut ui, KeyCode::Up).await;
    assert_eq!(top(&ui), second);
    press(&mut ui, KeyCode::PageDown).await;
    let paged = top(&ui);
    assert!(paged > second);
    press(&mut ui, KeyCode::PageUp).await;
    assert_eq!(top(&ui), second);
    press(&mut ui, KeyCode::End).await;
    assert!(top(&ui) > paged);
    press(&mut ui, KeyCode::Home).await;
    assert_eq!(top(&ui), first);

    assert_eq!(ui.detail_view.review.hunk_position(), Some((1, 2)));
    press(&mut ui, KeyCode::Char(']')).await;
    assert_eq!(ui.detail_view.review.hunk_position(), Some((2, 2)));
    press(&mut ui, KeyCode::Char('[')).await;
    assert_eq!(ui.detail_view.review.hunk_position(), Some((1, 2)));

    press(&mut ui, KeyCode::Char('x')).await;
    assert!(!ui.render_pending);
    press(&mut ui, KeyCode::Esc).await;
    assert!(ui.render_pending);
    assert!(!ui.detail_view.is_open());
}

#[tokio::test]
async fn tab_cycles_retained_edits() {
    let mut ui = base();
    let edits = ["a", "b", "c"].map(|name| {
        retained_edit(
            &mut ui,
            &format!("edit-{name}"),
            json!([{"oldText": "old\n", "newText": format!("{name}\n")}]),
        )
    });
    open_detail(&mut ui, edits[1]);
    for (code, expected) in [
        (KeyCode::Tab, 2),
        (KeyCode::Tab, 0),
        (KeyCode::BackTab, 2),
        (KeyCode::BackTab, 1),
    ] {
        press(&mut ui, code).await;
        assert_eq!(ui.detail_view.selected_entry(), Some(edits[expected]));
        assert_eq!(
            ui.browse_selected,
            Some(BrowseTarget::Entry(edits[expected]))
        );
    }
}

#[tokio::test]
async fn plain_detail_keys_scroll() {
    let mut ui = base();
    let target = ui
        .state
        .transcript
        .observe_tool_call(tool_cards::ToolCallInput {
            call_id: "read-long".into(),
            name: "read".into(),
            arguments: json!({"path":"README.md"}),
            detail_source: tool_detail::ToolDetailSource::None,
        });
    let presentation = ToolDetailPresentation {
        kind: tool_detail::DetailPresentationKind::Read,
        title: "README.md".into(),
        summary: "retained detail".into(),
        additions: 0,
        deletions: 0,
        rows: (0..60)
            .map(|key| tool_detail::DetailRow {
                key,
                kind: tool_detail::DetailRowKind::ReadLine,
                text: format!("line {key}"),
                old_line: None,
                new_line: Some(key + 1),
                hidden_rows: 0,
                hidden_bytes: 0,
            })
            .collect(),
        truncated: false,
    };
    ui.detail_view.open(target, &presentation);
    ui.state.history.active_exact_detail = Some(reducer::ActiveExactDetail {
        target,
        presentation,
    });
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    draw(&mut ui, &mut terminal);
    let top = |ui: &mut LiveUi| {
        let presentation = &ui
            .state
            .history
            .active_exact_detail
            .as_ref()
            .unwrap()
            .presentation;
        ui.detail_view.visible_rows(presentation)[0].anchor.row_key
    };

    press(&mut ui, KeyCode::Down).await;
    assert!(ui.render_pending);
    assert_eq!(top(&mut ui), 1);
    press(&mut ui, KeyCode::Down).await;
    press(&mut ui, KeyCode::Up).await;
    assert_eq!(top(&mut ui), 1);
    press(&mut ui, KeyCode::PageDown).await;
    let paged = top(&mut ui);
    assert!(paged > 1);
    press(&mut ui, KeyCode::PageUp).await;
    assert_eq!(top(&mut ui), 1);
    press(&mut ui, KeyCode::End).await;
    assert!(top(&mut ui) > paged);
    press(&mut ui, KeyCode::Home).await;
    assert_eq!(top(&mut ui), 0);
    press(&mut ui, KeyCode::Char('x')).await;
    assert!(!ui.render_pending);
}

#[tokio::test]
async fn detail_closes_when_rows_vanish() {
    let mut ui = base();
    open(&mut ui, OverlayKind::Detail);
    ui.state.history.active_exact_detail = None;
    ui.browse_selected = ui.detail_view.selected_entry().map(BrowseTarget::Entry);

    press(&mut ui, KeyCode::Down).await;

    assert!(ui.render_pending);
    assert!(!ui.detail_view.is_open());
    assert_eq!(ui.browse_selected, None);
    assert_eq!(
        ui.notice.as_deref(),
        Some("Retained detail is no longer available.")
    );
}

fn with_alt(code: KeyCode) -> Input {
    Input::Key(KeyEvent::new(code, KeyModifiers::ALT))
}

#[tokio::test]
async fn diff_r_refreshes() {
    let (writer, _receiver) = mpsc::channel(16);
    let mut ui = base();
    ui.git_diff_view = Some(git_diff_view::GitDiffView::default());
    ui.handle_input(key(KeyCode::Char('r')), &writer, 8192)
        .await
        .unwrap();
    assert!(ui.state.git_diff.loading());
}

#[tokio::test]
async fn diff_ignores_modified_keys() {
    let (writer, _receiver) = mpsc::channel(16);
    let mut terminal = Terminal::new(TestBackend::new(160, 32)).unwrap();
    let mut ui = base();
    ui.state
        .transcript
        .observe_tool_call(tool_cards::ToolCallInput {
            call_id: "edit-1".into(),
            name: "edit".into(),
            arguments: json!({"path": "src/lib.rs", "edits": []}),
            detail_source: tool_detail::ToolDetailSource::None,
        });
    ui.state.git_diff.snapshot = Some(edited_snapshot());
    ui.git_diff_view = Some(git_diff_view::GitDiffView::default());
    draw(&mut ui, &mut terminal);
    // Unmodified, these keys open the file and jump to its card.
    for code in [KeyCode::Down, KeyCode::Enter, KeyCode::Enter] {
        ui.handle_input(with_alt(code), &writer, 8192)
            .await
            .unwrap();
    }
    assert_eq!(ui.active_overlay(), Some(OverlayKind::GitDiff));
}

#[tokio::test]
async fn context_arrows_do_not_reload() {
    let (writer, mut receiver) = mpsc::channel(16);
    let mut ui = base();
    ui.context_view = Some(context_view::ContextView::default());
    ui.handle_input(key(KeyCode::Down), &writer, 8192)
        .await
        .unwrap();
    assert!(receiver.try_recv().is_err());
    ui.handle_input(key(KeyCode::Char('r')), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(command(&mut receiver)["type"], "get_session_stats");
}

#[tokio::test]
async fn panel_ignores_modified_escape() {
    let (writer, _receiver) = mpsc::channel(16);
    let mut ui = base();
    open(&mut ui, OverlayKind::SidePanel);
    ui.handle_input(with_alt(KeyCode::Esc), &writer, 8192)
        .await
        .unwrap();
    assert!(ui.side_panel.overlay_open());
    ui.handle_input(key(KeyCode::Esc), &writer, 8192)
        .await
        .unwrap();
    assert!(!ui.side_panel.overlay_open());
}

#[tokio::test]
async fn idle_queue_ctrl_c_quits() {
    let (writer, _receiver) = mpsc::channel(16);
    let mut ui = base();
    open(&mut ui, OverlayKind::Queue);
    let control = ui.handle_input(ctrl_c(), &writer, 8192).await.unwrap();
    assert_eq!(control, LoopControl::Exit);
}

#[tokio::test]
async fn effects_request_a_frame() {
    let (writer, _receiver) = mpsc::channel(8);
    let idle: fn(&mut LiveUi) = |_| {};
    let connection: fn(&mut LiveUi) = |ui| open(ui, OverlayKind::Connection);
    let device_code: fn(&mut LiveUi) = |ui| {
        open(ui, OverlayKind::Connection);
        let panel = ui.connection_panel.as_mut().unwrap();
        panel.begin_device_code("openai".into());
    };
    let prompt_history: fn(&mut LiveUi) = |ui| open(ui, OverlayKind::PromptHistory);
    let cases = [
        (
            "show connection",
            idle,
            UiEffect::ShowConnectionPanel(catalog("openai")),
        ),
        (
            "connection catalog",
            connection,
            UiEffect::ConnectionCatalogUpdated(catalog("anthropic")),
        ),
        ("show model picker", idle, UiEffect::ShowModelPicker),
        (
            "model catalog",
            idle,
            UiEffect::ModelCatalogUpdated(model_picker::tests::catalog()),
        ),
        ("project files", idle, UiEffect::ProjectFilesChanged),
        ("mode applied", idle, UiEffect::ModeConfigurationApplied),
        ("model applied", idle, UiEffect::ModelConfigurationApplied),
        (
            "device code",
            device_code,
            UiEffect::ShowDeviceCode(wisp_protocol::events::DeviceCodeChallenge {
                provider: "openai".into(),
                verification_uri: "https://example.invalid/device".into(),
                user_code: "CODE".into(),
            }),
        ),
        (
            "device progress",
            connection,
            UiEffect::DeviceCodeProgress(wisp_protocol::events::DeviceCodeProgress {
                provider: "openai".into(),
                attempt: 2,
            }),
        ),
        ("finish device code", connection, UiEffect::FinishDeviceCode),
        (
            "catalog started",
            idle,
            UiEffect::SessionCatalogStarted("get_sessions-1".into()),
        ),
        (
            "catalog failed",
            idle,
            UiEffect::SessionCatalogFailed {
                command_id: "get_sessions-1".into(),
                error: "failed".into(),
            },
        ),
        (
            "session picker",
            idle,
            UiEffect::ShowSessionPicker {
                command_id: "get_sessions-1".into(),
                navigation: reducer::CatalogNavigation::default(),
                sessions: vec![session("one")],
                selected_session_id: None,
            },
        ),
        (
            "tree page",
            idle,
            UiEffect::ShowSessionTreePage {
                view: SessionTreeView::Tree,
                page: tree("entry-1"),
                append: false,
            },
        ),
        ("close tree", idle, UiEffect::CloseSessionTree),
        (
            "history window",
            idle,
            UiEffect::HistoryWindowChanged { older: true },
        ),
        ("history failed", idle, UiEffect::HistoryRequestFailed),
        ("notice", idle, UiEffect::Notice("note".into())),
        ("diagnostic", idle, UiEffect::Diagnostic("warning".into())),
        (
            "oversized stats",
            idle,
            UiEffect::SendCommand(
                WispTypedClientRpcCommands::get_session_stats("get_session_stats-1").unwrap(),
            ),
        ),
        (
            "prompt history",
            prompt_history,
            UiEffect::RecordPromptHistory("newer prompt".into()),
        ),
        (
            "queued draft",
            idle,
            UiEffect::RestoreDraft {
                content: "queued".into(),
                local_order: None,
                images: Default::default(),
            },
        ),
        (
            "session draft",
            idle,
            UiEffect::RestoreSessionDraft("restored".into()),
        ),
    ];
    for (name, prepare, effect) in cases {
        let mut ui = base();
        prepare(&mut ui);
        ui.render_pending = false;
        // Only the stats command is sent, and this limit makes it oversized.
        ui.apply_effects(vec![effect], &writer, 8).await.unwrap();
        assert!(ui.render_pending, "{name}");
    }
}

#[tokio::test]
async fn overlay_keys_request_a_frame() {
    let (writer, _receiver) = mpsc::channel(16);
    let paste = || Input::Paste("text".into());
    let cases = [
        ("unpainted enter", OverlayKind::Session, key(KeyCode::Enter)),
        ("history paste", OverlayKind::PromptHistory, paste()),
        ("connection paste", OverlayKind::Connection, paste()),
        ("queue", OverlayKind::Queue, key(KeyCode::Down)),
        ("logo", OverlayKind::Logo, key(KeyCode::Down)),
        ("discovery", OverlayKind::Discovery, key(KeyCode::Down)),
        ("diff", OverlayKind::GitDiff, key(KeyCode::Down)),
        ("context scroll", OverlayKind::Context, key(KeyCode::Down)),
        ("help scroll", OverlayKind::Help, key(KeyCode::Down)),
        ("panel ctrl+c", OverlayKind::SidePanel, ctrl_c()),
        ("panel escape", OverlayKind::SidePanel, key(KeyCode::Esc)),
    ];
    for (name, kind, input) in cases {
        let mut ui = base();
        open(&mut ui, kind);
        ui.render_pending = false;
        ui.handle_input(input, &writer, 8192).await.unwrap();
        assert!(ui.render_pending, "{name}");
    }
}

#[tokio::test]
async fn help_reload_while_loading_renders() {
    let (writer, _receiver) = mpsc::channel(8);
    let mut ui = base();
    open(&mut ui, OverlayKind::Help);
    reducer::reduce(&mut ui.state, UiAction::LoadCommandCatalog, &mut ui.ids).unwrap();
    ui.render_pending = false;
    ui.handle_input(key(KeyCode::Char('r')), &writer, 8192)
        .await
        .unwrap();
    assert!(ui.render_pending);
}

fn find_cell(terminal: &Terminal<TestBackend>, needle: &str) -> (u16, u16) {
    let buffer = terminal.backend().buffer();
    for y in (0..buffer.area.height).rev() {
        let row: String = (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect();
        if let Some(byte) = row.find(needle) {
            return (u16::try_from(row[..byte].chars().count()).unwrap(), y);
        }
    }
    panic!("missing {needle:?} on screen");
}

#[tokio::test]
async fn moved_overlays_render_shared_frame_and_clickable_close_hint() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let (writer, _receiver) = mpsc::channel(16);
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();

    enum Target {
        Kind(OverlayKind),
        Discovery(fn() -> DiscoveryView),
        ScriptDetail,
    }

    let cases: [(&str, Target, &str, &str); 18] = [
        (
            "theme",
            Target::Kind(OverlayKind::Theme),
            "─ Themes · Dark ─",
            "Esc cancel",
        ),
        (
            "logo",
            Target::Kind(OverlayKind::Logo),
            "─ Startup logo ─",
            "Esc cancel",
        ),
        (
            "prompt_history",
            Target::Kind(OverlayKind::PromptHistory),
            "─ Prompt history ─",
            "Esc close",
        ),
        (
            "session_tree",
            Target::Kind(OverlayKind::SessionTree),
            "─ session tree ─",
            "Esc close",
        ),
        (
            "queue",
            Target::Kind(OverlayKind::Queue),
            "─ Steering: 0 · ",
            "Esc close",
        ),
        (
            "skills",
            Target::Discovery(|| DiscoveryView::skills(None)),
            "─ Skills ─",
            "Esc close",
        ),
        (
            "plugins",
            Target::Discovery(DiscoveryView::plugins),
            "─ Plugins ─",
            "Esc close",
        ),
        (
            "permissions",
            Target::Discovery(DiscoveryView::permissions),
            "─ Project permissions ─",
            "Esc close",
        ),
        (
            "codemode",
            Target::Discovery(DiscoveryView::codemode),
            "─ Codemode ─",
            "Esc close",
        ),
        (
            "subagents",
            Target::Discovery(DiscoveryView::subagents),
            "─ Subagents ─",
            "Esc close",
        ),
        (
            "mcp",
            Target::Discovery(DiscoveryView::mcp),
            "─ MCP servers ─",
            "Esc close",
        ),
        (
            "context",
            Target::Kind(OverlayKind::Context),
            "─ Context ─",
            "Esc close",
        ),
        (
            "connection",
            Target::Kind(OverlayKind::Connection),
            "─ connect provider ─",
            "Esc close",
        ),
        (
            "help",
            Target::Kind(OverlayKind::Help),
            "─ Commands ─",
            "Esc close",
        ),
        (
            "detail",
            Target::Kind(OverlayKind::Detail),
            "─ live retained detail ─",
            "Esc close",
        ),
        (
            "script_detail",
            Target::ScriptDetail,
            "─ script details ─",
            "Esc close",
        ),
        (
            "diff",
            Target::Kind(OverlayKind::GitDiff),
            "focus: diff",
            "Esc close",
        ),
        (
            "model",
            Target::Kind(OverlayKind::Model),
            "─ model ─",
            "Esc close",
        ),
    ];

    for (name, target, expected_marker, esc_label) in cases {
        let mut ui = base();
        ui.mouse_enabled = true;
        match target {
            Target::Kind(kind) => open(&mut ui, kind),
            Target::Discovery(make) => ui.discovery_view = Some(make()),
            Target::ScriptDetail => {
                let target = ui
                    .state
                    .transcript
                    .observe_tool_call(tool_cards::ToolCallInput {
                        call_id: "script-1".into(),
                        name: "codemode".into(),
                        arguments: json!({"code": "print('hi')"}),
                        detail_source: tool_detail::ToolDetailSource::None,
                    });
                let presentation = ToolDetailPresentation {
                    kind: tool_detail::DetailPresentationKind::Read,
                    title: "codemode".into(),
                    summary: String::new(),
                    additions: 0,
                    deletions: 0,
                    rows: vec![],
                    truncated: false,
                };
                ui.detail_view.open(target, &presentation);
            }
        }
        draw(&mut ui, &mut terminal);
        let text = terminal.backend().to_string();
        assert!(text.contains(expected_marker), "{name}: {text}");

        let (x, y) = find_cell(&terminal, esc_label);
        let esc_key = ui
            .mouse_frame
            .as_ref()
            .expect("mouse frame")
            .dialog_controls
            .key_at(x, y);
        assert_eq!(
            esc_key,
            Some(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            "{name} missing Esc control at {x},{y}"
        );
        ui.handle_input(
            Input::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: x,
                row: y,
                modifiers: KeyModifiers::NONE,
            }),
            &writer,
            8192,
        )
        .await
        .unwrap();
        assert!(ui.active_overlay().is_none(), "{name} stayed open");
    }
}

#[tokio::test]
async fn key_help_footer_and_outside_clicks_close_without_answering_decision() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    for trust in [false, true] {
        let (writer, mut received) = mpsc::channel(16);
        let mut ui = base();
        ui.mouse_enabled = true;
        if trust {
            ui.state.view_status = ViewStatus::WaitingForTrust;
            ui.state.pending_trust_request_id = Some("trust-1".into());
            ui.state.pending_trust_project_path = Some("/repo".into());
        } else {
            ui.state.view_status = ViewStatus::WaitingForApproval;
            ui.state.pending_approval = Some(reducer::PendingApproval {
                call_id: "call-1".into(),
                name: "bash".into(),
                arguments: json!({"command": "echo hi"}),
                detail_source: tool_detail::ToolDetailSource::None,
                safety: "ask".into(),
                grants_allowed: true,
                session_only_yolo: false,
                command_prefix: None,
                prompt_reason: None,
                outside_sandbox: false,
                inspection: None,
            });
        }
        let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
        draw(&mut ui, &mut terminal);

        ui.handle_input(
            Input::Key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL)),
            &writer,
            8192,
        )
        .await
        .unwrap();
        draw(&mut ui, &mut terminal);
        assert!(terminal.backend().to_string().contains("─ Keys ─"));

        let (x, y) = find_cell(&terminal, "Esc close");
        ui.handle_input(
            Input::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: x,
                row: y,
                modifiers: KeyModifiers::NONE,
            }),
            &writer,
            8192,
        )
        .await
        .unwrap();
        assert!(ui.key_help.is_none());
        assert!(received.try_recv().is_err());
        assert_eq!(
            ui.state.view_status,
            if trust {
                ViewStatus::WaitingForTrust
            } else {
                ViewStatus::WaitingForApproval
            }
        );

        // Outside click also closes KeyHelp without touching the pending decision.
        ui.handle_input(
            Input::Key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL)),
            &writer,
            8192,
        )
        .await
        .unwrap();
        draw(&mut ui, &mut terminal);
        ui.handle_input(
            Input::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            &writer,
            8192,
        )
        .await
        .unwrap();
        assert!(ui.key_help.is_none());
        assert!(received.try_recv().is_err());
        assert_eq!(
            ui.state.view_status,
            if trust {
                ViewStatus::WaitingForTrust
            } else {
                ViewStatus::WaitingForApproval
            }
        );
    }
}

#[tokio::test]
async fn file_picker_footer_hints_switch_modes_and_close() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use std::sync::Arc;
    use wisp_protocol::events::{ProjectFileEntry, ProjectFileKind, ProjectFileSnapshot};

    let (writer, mut received) = mpsc::channel(16);
    let mut ui = LiveUi {
        state: UiState::new("fake".into(), None, None),
        mouse_enabled: true,
        ..LiveUi::default()
    };
    ui.editor.insert_paste("@");
    ui.handle_input(Input::Redraw, &writer, 8192).await.unwrap();
    let WriterMessage::Frame { payload, .. } = received.try_recv().unwrap() else {
        panic!("expected snapshot command");
    };
    let value: serde_json::Value = serde_json::from_slice(&payload).unwrap();
    let command_id = value["id"].as_str().unwrap().to_owned();
    let snapshot = Arc::new(ProjectFileSnapshot {
        generation: 1,
        entries: vec![ProjectFileEntry {
            path: "src/lib.rs".into(),
            kind: ProjectFileKind::File,
        }],
        truncated: false,
    });
    ui.dispatch(
        UiAction::BackendEvent(reducer::BackendEvent::ProjectFilesReported {
            command_id: command_id.clone(),
            directory: None,
            in_progress: false,
            snapshot: Ok(snapshot),
        }),
        &writer,
        8192,
    )
    .await
    .unwrap();
    ui.dispatch(
        UiAction::BackendEvent(reducer::BackendEvent::CommandFinished {
            command_id,
            command_type: "get_project_files".into(),
            ok: true,
            error: None,
        }),
        &writer,
        8192,
    )
    .await
    .unwrap();

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    draw(&mut ui, &mut terminal);
    assert!(
        terminal
            .backend()
            .to_string()
            .contains("─ @ files: fuzzy ─")
    );

    let (tx, ty) = find_cell(&terminal, "Tab mode");
    ui.handle_input(
        Input::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: tx,
            row: ty,
            modifiers: KeyModifiers::NONE,
        }),
        &writer,
        8192,
    )
    .await
    .unwrap();
    draw(&mut ui, &mut terminal);
    assert!(terminal.backend().to_string().contains("─ @ files: tree ─"));

    let (ex, ey) = find_cell(&terminal, "Esc close");
    ui.handle_input(
        Input::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: ex,
            row: ey,
            modifiers: KeyModifiers::NONE,
        }),
        &writer,
        8192,
    )
    .await
    .unwrap();
    assert!(!ui.file_picker.is_open());
    assert_eq!(ui.editor.text(), "@");
}

#[tokio::test]
async fn esc_closing_key_help_clears_stale_mouse_frame_and_diff_detail_keeps_esc_on_narrow_width() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use std::sync::Arc;
    use wisp_protocol::events::{ProjectFileEntry, ProjectFileKind, ProjectFileSnapshot};

    let (writer, mut received) = mpsc::channel(16);
    let mut ui = LiveUi {
        state: UiState::new("fake".into(), None, None),
        mouse_enabled: true,
        ..LiveUi::default()
    };
    ui.editor.insert_paste("@");
    ui.handle_input(Input::Redraw, &writer, 8192).await.unwrap();
    let WriterMessage::Frame { payload, .. } = received.try_recv().unwrap() else {
        panic!("expected snapshot command");
    };
    let value: serde_json::Value = serde_json::from_slice(&payload).unwrap();
    let command_id = value["id"].as_str().unwrap().to_owned();
    let snapshot = Arc::new(ProjectFileSnapshot {
        generation: 1,
        entries: vec![ProjectFileEntry {
            path: "src/lib.rs".into(),
            kind: ProjectFileKind::File,
        }],
        truncated: false,
    });
    ui.dispatch(
        UiAction::BackendEvent(reducer::BackendEvent::ProjectFilesReported {
            command_id: command_id.clone(),
            directory: None,
            in_progress: false,
            snapshot: Ok(snapshot),
        }),
        &writer,
        8192,
    )
    .await
    .unwrap();
    ui.dispatch(
        UiAction::BackendEvent(reducer::BackendEvent::CommandFinished {
            command_id,
            command_type: "get_project_files".into(),
            ok: true,
            error: None,
        }),
        &writer,
        8192,
    )
    .await
    .unwrap();

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    draw(&mut ui, &mut terminal);
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL)),
        &writer,
        8192,
    )
    .await
    .unwrap();
    draw(&mut ui, &mut terminal);
    let (ex, ey) = find_cell(&terminal, "Esc close");

    ui.handle_input(key(KeyCode::Esc), &writer, 8192)
        .await
        .unwrap();
    assert!(ui.key_help.is_none());
    assert!(ui.mouse_frame.is_none());

    // Clicking before the next draw must not activate KeyHelp's stale Esc control on Layer::Files.
    ui.handle_input(
        Input::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: ex,
            row: ey,
            modifiers: KeyModifiers::NONE,
        }),
        &writer,
        8192,
    )
    .await
    .unwrap();
    assert!(ui.file_picker.is_open());

    // Diff detail overlay on a 30-column screen still paints and registers Esc close.
    let target = ui
        .state
        .transcript
        .observe_tool_call(tool_cards::ToolCallInput {
            call_id: "edit-1".into(),
            name: "edit".into(),
            arguments: json!({"path": "README.md"}),
            detail_source: tool_detail::ToolDetailSource::None,
        });
    let presentation = ToolDetailPresentation {
        kind: tool_detail::DetailPresentationKind::DiffModify,
        title: "README.md".into(),
        summary: "+1 -1".into(),
        additions: 1,
        deletions: 1,
        rows: vec![],
        truncated: false,
    };
    ui.detail_view.open(target, &presentation);
    ui.state.history.active_exact_detail = Some(reducer::ActiveExactDetail {
        target,
        presentation,
    });
    let mut narrow = Terminal::new(TestBackend::new(30, 12)).unwrap();
    draw(&mut ui, &mut narrow);
    assert!(narrow.backend().to_string().contains("Esc close"));
    let (nx, ny) = find_cell(&narrow, "Esc close");
    assert_eq!(
        ui.mouse_frame
            .as_ref()
            .unwrap()
            .dialog_controls
            .key_at(nx, ny),
        Some(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
    );
}

#[tokio::test]
async fn turn_row_click_reveals_turn_and_keeps_draft() {
    let mut ui = LiveUi {
        state: UiState::new("fake".into(), None, None),
        ..LiveUi::default()
    };
    ui.mouse_enabled = true;
    let draft = "keep this\ndraft 👩‍💻";
    ui.editor.insert_paste(draft);
    ui.state.transcript.append_prompt("first turn".into());
    let _ = ui.state.transcript.start_message(1);
    let _ = ui
        .state
        .transcript
        .complete_message(1, "older line\n".repeat(60));
    ui.state.transcript.append_prompt("second turn".into());
    let _ = ui.state.transcript.start_message(2);
    let _ = ui
        .state
        .transcript
        .complete_message(2, "newer line\n".repeat(40));

    assert!(ui.transcript_viewport.follows_tail());

    let (writer, _receiver) = mpsc::channel(WRITER_CHANNEL_CAPACITY);
    let mut terminal = Terminal::new(TestBackend::new(160, 42)).unwrap();
    draw(&mut ui, &mut terminal);
    assert!(ui.side_panel.docked());
    ui.side_panel.focus();
    ui.side_panel.key(KeyCode::Char('t'), &ui.state);
    ui.side_panel.key(KeyCode::Char('<'), &ui.state);
    draw(&mut ui, &mut terminal);
    let buffer = terminal.backend().buffer();
    let panel = ui.side_panel.split(buffer.area).1;
    let row = (panel.y..panel.bottom())
        .find(|row| {
            (panel.x..panel.right())
                .map(|column| buffer[(column, *row)].symbol())
                .collect::<String>()
                .contains("TURN #1")
        })
        .expect("first turn row in side panel");

    ui.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: panel.x + 4,
            row,
            modifiers: KeyModifiers::NONE,
        },
        &writer,
        8192,
    )
    .await
    .unwrap();

    assert!(ui.notice.is_none(), "{:?}", ui.notice);
    assert_eq!(ui.editor.text(), draft);
    assert!(
        !ui.transcript_viewport.follows_tail(),
        "clicking an older turn row should scroll the transcript away from the tail"
    );

    // Clicking or opening a turn whose entry has been evicted/missing surfaces a clear notice.
    let mut other = crate::transcript::Transcript::default();
    let _ = other.append_prompt("a".into());
    let _ = other.append_prompt("b".into());
    let _ = other.append_prompt("c".into());
    let _ = other.append_prompt("d".into());
    let missing_id = other.append_prompt("missing".into());
    ui.open_from_panel(side_panel::Target::Turn(missing_id), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(
        ui.notice.as_deref(),
        Some("That turn is not in the transcript.")
    );
    assert_eq!(ui.editor.text(), draft);
}
