//! The top bar's title and side-panel tabs, painted by the real frame and clicked
//! through the real input routing.

use super::*;
use crate::side_panel::PanelMode;
use crossterm::event::MouseButton;
use ratatui::{backend::TestBackend, buffer::Buffer, style::Modifier};

/// Wide enough to dock the side panel.
const DOCKED: u16 = 200;
/// Too narrow to dock it, so the panel opens as an overlay.
const NARROW: u16 = 100;
const HEIGHT: u16 = 30;

fn ui() -> LiveUi {
    let mut ui = LiveUi {
        mouse_enabled: true,
        ..LiveUi::default()
    };
    ui.state
        .transcript
        .append_prompt("fix-login-redirect\nand keep the session".into());
    ui
}

fn draw(ui: &mut LiveUi, width: u16) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(width, HEIGHT)).unwrap();
    ui.draw(
        &mut terminal,
        &ConnectionInfo {
            backend_version: "test".into(),
        },
    )
    .unwrap();
    terminal.backend().buffer().clone()
}

fn row_text(buffer: &Buffer, y: u16) -> String {
    (0..buffer.area.width)
        .map(|x| buffer[(x, y)].symbol())
        .collect()
}

/// The column where `label` starts on the top bar's row.
fn tab_column(buffer: &Buffer, label: &str) -> u16 {
    let row = row_text(buffer, 0);
    let byte = row
        .find(&format!(" {label} "))
        .unwrap_or_else(|| panic!("no {label} tab in {row:?}"));
    u16::try_from(row[..byte].chars().count()).unwrap() + 1
}

/// Whether the `label` tab is painted as the active one.
fn tab_active(ui: &LiveUi, buffer: &Buffer, label: &str) -> bool {
    let cell = &buffer[(tab_column(buffer, label), 0)];
    cell.modifier.contains(Modifier::BOLD) && cell.fg == ui.palette().primary
}

fn click(x: u16, y: u16) -> Input {
    Input::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: x,
        row: y,
        modifiers: KeyModifiers::NONE,
    })
}

async fn click_tab(ui: &mut LiveUi, width: u16, label: &str) {
    let (writer, _receiver) = mpsc::channel(16);
    let buffer = draw(ui, width);
    ui.handle_input(click(tab_column(&buffer, label), 0), &writer, 8192)
        .await
        .unwrap();
}

/// A panel closed on either terminal: hidden when docked, never opened when narrow.
fn closed(width: u16) -> LiveUi {
    let mut ui = ui();
    draw(&mut ui, width);
    if ui.side_panel.docked() {
        ui.side_panel.toggle();
    }
    assert!(!ui.side_panel.visible());
    ui
}

#[test]
fn closed_panel_shows_bar() {
    for width in [NARROW, DOCKED] {
        let mut ui = closed(width);
        let buffer = draw(&mut ui, width);
        let row = row_text(&buffer, 0);
        assert!(row.starts_with(" fix-login-redirect "), "{row:?}");
        assert!(row.ends_with(" Session   Files  "), "{row:?}");
        assert!(!tab_active(&ui, &buffer, "Session"));
        assert!(!tab_active(&ui, &buffer, "Files"));
        assert!(!row_text(&buffer, 0).contains("Shortcuts"));
        // The conversation starts beneath the bar.
        assert!(!row.contains("and keep the session"));
    }
}

#[test]
fn active_tab_follows_panel() {
    let mut docked = ui();
    let buffer = draw(&mut docked, DOCKED);
    assert!(tab_active(&docked, &buffer, "Session"));
    assert!(!tab_active(&docked, &buffer, "Files"));
    assert!(!row_text(&buffer, 0).contains("Shortcuts"));
    let x = tab_column(&buffer, "Session");
    assert!(!buffer[(x, 0)].modifier.contains(Modifier::REVERSED));
    docked.side_panel.focus();
    let focused = draw(&mut docked, DOCKED);
    assert!(focused[(x, 0)].modifier.contains(Modifier::REVERSED));
    docked.side_panel.show(PanelMode::Files);
    let buffer = draw(&mut docked, DOCKED);
    assert!(!tab_active(&docked, &buffer, "Session"));
    assert!(tab_active(&docked, &buffer, "Files"));
    assert!(!row_text(&buffer, 0).contains("Shortcuts"));
    docked.side_panel.show(PanelMode::Shortcuts);
    let buffer = draw(&mut docked, DOCKED);
    assert!(!tab_active(&docked, &buffer, "Session"));
    assert!(!row_text(&buffer, 0).contains("Shortcuts"));
    docked.side_panel.toggle();
    let buffer = draw(&mut docked, DOCKED);
    assert!(!row_text(&buffer, 0).contains("Shortcuts"));

    let mut narrow = closed(NARROW);
    narrow.side_panel.toggle();
    let buffer = draw(&mut narrow, NARROW);
    assert!(tab_active(&narrow, &buffer, "Session"));
    assert!(!row_text(&buffer, 0).contains("Shortcuts"));
}

#[tokio::test]
async fn inactive_tab_opens_panel() {
    for width in [NARROW, DOCKED] {
        let mut ui = closed(width);
        click_tab(&mut ui, width, "Files").await;
        assert!(ui.side_panel.visible(), "width {width}");
        assert_eq!(ui.side_panel.mode(), PanelMode::Files);
        assert_eq!(ui.side_panel.overlay_open(), width == NARROW);
        let buffer = draw(&mut ui, width);
        assert!(tab_active(&ui, &buffer, "Files"));
        click_tab(&mut ui, width, "Session").await;
        assert!(ui.side_panel.visible(), "width {width}");
        assert_eq!(ui.side_panel.mode(), PanelMode::LiveWork);
        assert_eq!(ui.side_panel.overlay_open(), width == NARROW);
        let buffer = draw(&mut ui, width);
        assert!(tab_active(&ui, &buffer, "Session"));
    }
}

#[tokio::test]
async fn active_tab_closes_panel() {
    for (width, expanded) in [
        (NARROW, false),
        (DOCKED, false),
        (NARROW, true),
        (DOCKED, true),
    ] {
        let mut ui = closed(width);
        click_tab(&mut ui, width, "Session").await;
        if expanded {
            ui.side_panel.toggle_expanded();
        }
        assert!(ui.side_panel.visible());
        click_tab(&mut ui, width, "Session").await;
        assert!(
            !ui.side_panel.visible(),
            "width {width}, expanded {expanded}"
        );
        assert!(!ui.side_panel.expanded());
        let buffer = draw(&mut ui, width);
        assert!(!tab_active(&ui, &buffer, "Session"));
    }
}

#[test]
fn long_title_keeps_tabs() {
    let mut ui = LiveUi::default();
    ui.state
        .transcript
        .append_prompt(format!("{}\u{1b}]52;c;secret\u{7}", "x".repeat(120)));
    let mut terminal = Terminal::new(TestBackend::new(30, 9)).unwrap();
    ui.draw(
        &mut terminal,
        &ConnectionInfo {
            backend_version: "test".into(),
        },
    )
    .unwrap();
    let row = row_text(terminal.backend().buffer(), 0);
    assert!(row.ends_with(" Session   Files  "), "{row:?}");
    assert!(!row.contains('\u{1b}'));
    assert_eq!(row.chars().count(), 30);
}

#[tokio::test]
async fn blocked_tab_click_ignored() {
    let (writer, _receiver) = mpsc::channel(16);
    for blocker in ["approval", "popup"] {
        let mut ui = closed(NARROW);
        if blocker == "approval" {
            ui.dispatch(
                UiAction::BackendEvent(BackendEvent::ToolApprovalRequested(PendingApproval {
                    call_id: "approval".into(),
                    name: "bash".into(),
                    arguments: serde_json::json!({}),
                    detail_source: tool_detail::ToolDetailSource::None,
                    safety: "command".into(),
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
        } else {
            ui.theme_picker = Some(ThemePicker::new(ui.theme.active));
        }
        let buffer = draw(&mut ui, NARROW);
        ui.handle_input(click(tab_column(&buffer, "Files"), 0), &writer, 8192)
            .await
            .unwrap();
        assert!(!ui.side_panel.visible(), "{blocker}");
        assert_eq!(ui.side_panel.mode(), PanelMode::LiveWork, "{blocker}");
    }
}

#[tokio::test]
async fn panel_starts_below_bar() {
    let (writer, _receiver) = mpsc::channel(16);
    let mut ui = ui();
    let buffer = draw(&mut ui, DOCKED);
    let border = ui.mouse_frame.as_ref().unwrap().panel_border.unwrap();
    assert_eq!((border.y, border.bottom()), (1, HEIGHT));
    // The panel's surface begins on the row under the bar.
    let panel_x = DOCKED - side_panel::PANEL_WIDTH + 3;
    assert_ne!(buffer[(panel_x, 0)].bg, buffer[(panel_x, 1)].bg);
    // A press on the bar above the border neither resizes the panel nor selects text.
    ui.handle_input(click(border.x, 0), &writer, 8192)
        .await
        .unwrap();
    assert!(!ui.side_panel.resizing());
    assert!(ui.transcript_selection.is_none());

    ui.side_panel.toggle_expanded();
    draw(&mut ui, DOCKED);
    let popup = ui.mouse_frame.as_ref().unwrap().popup.unwrap();
    assert!(popup.y >= 1, "{popup:?}");
}

async fn open_reference(ui: &mut LiveUi, width: u16) {
    let (writer, _receiver) = mpsc::channel(16);
    draw(ui, width);
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL)),
        &writer,
        8192,
    )
    .await
    .unwrap();
    ui.handle_input(Input::Key(KeyCode::Char('k').into()), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(ui.side_panel.mode(), PanelMode::Shortcuts);
}

#[tokio::test]
async fn shortcuts_preserve_composer_draft() {
    let (writer, _receiver) = mpsc::channel(16);
    for width in [DOCKED, NARROW] {
        let mut ui = ui();
        ui.handle_input(Input::Paste("keep this draft".into()), &writer, 8192)
            .await
            .unwrap();
        open_reference(&mut ui, width).await;
        let buffer = draw(&mut ui, width);
        assert!(!row_text(&buffer, 0).contains("Shortcuts"));
        for input in [
            Input::Key(KeyCode::Char('/').into()),
            Input::Paste("copy last".into()),
        ] {
            ui.handle_input(input, &writer, 8192).await.unwrap();
        }
        let b = draw(&mut ui, width);
        assert!((1..HEIGHT).any(|y| row_text(&b, y).contains("Alt+Y")));
        ui.handle_input(Input::Key(KeyCode::Esc.into()), &writer, 8192)
            .await
            .unwrap();
        let b = draw(&mut ui, width);
        assert!((1..HEIGHT).any(|y| row_text(&b, y).contains("Essentials")));
        ui.handle_input(Input::Key(KeyCode::Esc.into()), &writer, 8192)
            .await
            .unwrap();
        assert_eq!(ui.active_overlay(), None);
        assert!(!ui.side_panel.visible());
        assert_eq!(ui.editor.text(), "keep this draft");
    }
}

#[tokio::test]
async fn help_opens_shortcuts() {
    let (writer, _receiver) = mpsc::channel(16);
    let mut ui = ui();
    draw(&mut ui, DOCKED);
    let help = || Input::Key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL));
    ui.handle_input(help(), &writer, 8192).await.unwrap();
    assert!(ui.key_help.as_ref().unwrap().offers_shortcuts());
    ui.handle_input(Input::Key(KeyCode::Char('k').into()), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(ui.side_panel.active_tab(), Some(PanelMode::Shortcuts));
    assert!(ui.key_help.is_none());
    draw(&mut ui, NARROW);
    ui.handle_input(help(), &writer, 8192).await.unwrap();
    assert_eq!(
        ui.key_help.as_ref().unwrap().owner,
        key_help::Owner::Shortcuts
    );
    ui.handle_input(Input::Key(KeyCode::Esc.into()), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(ui.active_overlay(), Some(OverlayKind::SidePanel));
}

#[tokio::test]
async fn dock_keeps_reference_visible() {
    let (writer, _receiver) = mpsc::channel(16);
    let mut ui = ui();
    open_reference(&mut ui, DOCKED).await;
    draw(&mut ui, DOCKED);
    // Click the conversation to give the composer focus, then type an ordinary slash.
    ui.handle_input(click(2, HEIGHT - 2), &writer, 8192)
        .await
        .unwrap();
    ui.handle_input(Input::Key(KeyCode::Char('/').into()), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(ui.editor.text(), "/");
    assert!(ui.side_panel.docked());
    assert!(!ui.side_panel.overlay_open());
    assert_eq!(ui.side_panel.active_tab(), Some(PanelMode::Shortcuts));
}

#[tokio::test]
async fn resize_preserves_composer_focus() {
    let (writer, _receiver) = mpsc::channel(16);
    let mut ui = ui();
    open_reference(&mut ui, DOCKED).await;
    draw(&mut ui, DOCKED);
    ui.handle_input(
        Input::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        &writer,
        8192,
    )
    .await
    .unwrap();
    assert!(ui.side_panel.docked());
    assert_eq!(ui.active_overlay(), None);
    draw(&mut ui, NARROW);
    ui.handle_input(Input::Paste("keep typing".into()), &writer, 8192)
        .await
        .unwrap();
    assert_eq!(ui.editor.text(), "keep typing");
    draw(&mut ui, DOCKED);
    assert_eq!(ui.side_panel.active_tab(), Some(PanelMode::Shortcuts));
    assert_eq!(ui.active_overlay(), None);
}

#[tokio::test]
async fn filter_accepts_immediate_enter() {
    let (writer, _receiver) = mpsc::channel(16);
    let mut ui = ui();
    open_reference(&mut ui, DOCKED).await;
    draw(&mut ui, DOCKED);
    for input in [
        Input::Key(KeyCode::Char('/').into()),
        Input::Paste("copy".into()),
        Input::Key(KeyCode::Enter.into()),
        Input::Key(KeyCode::Char('f').into()),
    ] {
        ui.handle_input(input, &writer, 8192).await.unwrap();
    }
    assert!(ui.side_panel.expanded());
    let frame = draw(&mut ui, DOCKED);
    assert!((1..HEIGHT).any(|row| row_text(&frame, row).contains("Copy last response")));
}

#[tokio::test]
async fn close_button_closes_every_tab() {
    let (writer, _receiver) = mpsc::channel(16);
    for width in [DOCKED, NARROW] {
        for tab in ["Session", "Files"] {
            let mut ui = closed(width);
            click_tab(&mut ui, width, tab).await;
            assert!(ui.side_panel.visible(), "{width} {tab}");
            let buffer = draw(&mut ui, width);
            let row = row_text(&buffer, 0);
            assert!(row.ends_with(" ×  "), "{width} {tab}: {row:?}");

            let close_x = tab_column(&buffer, "×");
            ui.handle_input(click(close_x, 0), &writer, 8192)
                .await
                .unwrap();
            assert!(!ui.side_panel.visible(), "{width} {tab}");
            let closed_row = row_text(&draw(&mut ui, width), 0);
            assert!(!closed_row.contains(" × "), "{width} {tab}: {closed_row:?}");
        }
    }
}

#[test]
fn docked_active_tab_connects_to_surface() {
    let mut ui = ui();
    let palette = ui.palette();
    let buffer = draw(&mut ui, DOCKED);
    let col = tab_column(&buffer, "Session");
    assert_eq!(buffer[(col, 0)].bg, palette.surface);

    // When closed or expanded as an overlay, the tab uses the bar background.
    ui.side_panel.toggle();
    let closed_buf = draw(&mut ui, DOCKED);
    assert_eq!(
        closed_buf[(tab_column(&closed_buf, "Session"), 0)].bg,
        palette.background
    );
}

#[tokio::test]
async fn automatic_dock_width_tracks_the_tab_on_its_first_frame() {
    let mut app = ui();
    draw(&mut app, DOCKED);
    assert_eq!(app.side_panel.current_docked_width(), 40);
    for mode in [PanelMode::Files, PanelMode::LiveWork] {
        click_tab(&mut app, DOCKED, mode.label()).await;
        let buffer = draw(&mut app, DOCKED);
        let width = app.side_panel.current_docked_width();
        if mode == PanelMode::Files {
            assert!(width > 40);
        } else {
            assert_eq!(width, 40);
        }
        assert_eq!(app.side_panel.split(buffer.area).1.width, width);
        assert!(!app.panel_slide_active());
    }
}

#[tokio::test]
async fn switching_docked_tabs_preserves_a_manual_width() {
    let mut app = ui();
    app.side_panel = side_panel::SidePanel::with_preferences(Some(54), Default::default());
    assert!(app.panel_slide_motion_enabled());
    draw(&mut app, DOCKED);
    let geometry = |app: &LiveUi| {
        let frame = app.mouse_frame.as_ref().unwrap();
        (
            frame.panel_border,
            frame.conversation.transcript,
            frame.conversation.editor.as_ref().unwrap().area,
        )
    };
    let before = geometry(&app);
    assert!(before.0.is_some());

    for mode in [PanelMode::Files, PanelMode::LiveWork, PanelMode::Files] {
        click_tab(&mut app, DOCKED, mode.label()).await;
        draw(&mut app, DOCKED);
        assert_eq!(geometry(&app), before, "{} first frame", mode.label());
        assert!(!app.panel_slide_active());
        assert_eq!(app.side_panel.active_tab(), Some(mode));
        assert_eq!(app.active_overlay(), None);
    }
}

#[tokio::test]
async fn docked_slide_animates_without_reflow_and_respects_motion() {
    let (writer, _receiver) = mpsc::channel(16);
    let mut app = ui();
    app.state.transcript.complete_message(1, "word ".repeat(30));
    let buffer = draw(&mut app, DOCKED);
    let close_x = tab_column(&buffer, "×");

    app.handle_input(click(close_x, 0), &writer, 8192)
        .await
        .unwrap();
    assert!(!app.side_panel.visible());
    assert!(app.panel_slide_active());

    let mid = draw(&mut app, DOCKED);
    assert!(mid.area.width == DOCKED);
    // Settled transcript + sliding panel seam appears in the frame.
    let seam_count = (1..HEIGHT)
        .filter(|&y| row_text(&mid, y).contains('│'))
        .count();
    assert!(seam_count > 1, "{seam_count}");

    // Advancing past SLIDE_DURATION finishes the slide cleanly.
    app.advance_panel_slide(std::time::Instant::now() + side_panel::SLIDE_DURATION);
    assert!(!app.panel_slide_active());

    // Reopening starts an Opening slide and clears unshifted panel hit-testing while sliding.
    click_tab(&mut app, DOCKED, "Session").await;
    assert!(app.side_panel.visible());
    assert!(app.panel_slide_active());
    draw(&mut app, DOCKED);
    let panel_left = DOCKED - side_panel::PANEL_WIDTH;
    assert!(!app.side_panel.contains(panel_left + 1, 5));

    // Losing terminal focus mid-slide snaps it immediately.
    app.handle_input(Input::Focus(false), &writer, 8192)
        .await
        .unwrap();
    assert!(!app.panel_slide_active());

    // Opening Shortcuts from help does not trigger a docked slide behind the overlay.
    app.handle_input(Input::Focus(true), &writer, 8192)
        .await
        .unwrap();
    app.side_panel.close();
    draw(&mut app, DOCKED);
    open_reference(&mut app, DOCKED).await;
    assert_eq!(app.side_panel.mode(), PanelMode::Shortcuts);
    assert!(!app.panel_slide_active());

    // With motion_allowed = false, toggling snaps immediately with no slide.
    let mut no_motion = ui();
    no_motion.motion_allowed = false;
    draw(&mut no_motion, DOCKED);
    no_motion
        .handle_input(
            Input::Key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            &writer,
            8192,
        )
        .await
        .unwrap();
    assert!(!no_motion.side_panel.visible());
    assert!(!no_motion.panel_slide_active());
}

#[tokio::test]
async fn sliding_panel_blocks_clicks_over_covered_stop_button() {
    let (writer, mut receiver) = mpsc::channel(16);
    let mut app = ui();
    app.state.view_status = reducer::ViewStatus::Running;
    app.state.interaction_status = reducer::InteractionStatus::Running;
    app.state.current_command = Some(reducer::ActiveCommand {
        id: "prompt-1".into(),
        command_type: reducer::ActiveCommandType::Prompt,
    });
    let buffer = draw(&mut app, DOCKED);
    let close_x = tab_column(&buffer, "×");
    let stop_y = app
        .mouse_frame
        .as_ref()
        .unwrap()
        .conversation
        .stop_button
        .expect("docked stop button")
        .y;

    // Closing starts a right-edge slide over the right side of the full-width status row
    // where `[stop]` sits. Clicking inside that sliding panel must not trigger cancel.
    app.handle_input(click(close_x, 0), &writer, 8192)
        .await
        .unwrap();
    let _mid = draw(&mut app, DOCKED);
    assert!(
        app.mouse_frame
            .as_ref()
            .unwrap()
            .conversation
            .stop_button
            .is_none()
    );
    let slide_rect = app.mouse_frame.as_ref().unwrap().sliding_panel.unwrap();
    app.handle_input(click(slide_rect.right() - 2, stop_y), &writer, 8192)
        .await
        .unwrap();
    assert!(receiver.try_recv().is_err());
    assert!(!app.state.cancel_requested);

    // Once the slide finishes, `[stop]` on the uncovered status row becomes clickable again.
    app.advance_panel_slide(std::time::Instant::now() + side_panel::SLIDE_DURATION);
    let settled = draw(&mut app, DOCKED);
    assert!(row_text(&settled, stop_y).contains("[stop]"));
    let stop_rect = app
        .mouse_frame
        .as_ref()
        .unwrap()
        .conversation
        .stop_button
        .expect("stop button");
    app.handle_input(click(stop_rect.x, stop_rect.y), &writer, 8192)
        .await
        .unwrap();
    assert!(app.state.cancel_requested);
}
