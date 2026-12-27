//! Bounded FIFO turns: transport outcomes, eight events, one input, one due paint.

use crate::{
    ACTIVITY_INTERVAL, BackendEvent, CommandKind, ConnectionInfo, DIFF_AGE_INTERVAL, Error,
    FRAME_INTERVAL, Input, LiveUi, LoopControl, OverlayKind, PEEK_POLL_INTERVAL, QueuedEvent,
    ReaderTermination, RenderedDecisionContext, UiAction, UiState, WriterMessage, is_ctrl_c,
    is_escape, mouse, printable_char, receive_reader_outcome, terminal::FrameBackend,
};
use ratatui::Terminal;
use std::sync::Arc;
use tokio::{
    sync::{mpsc, oneshot},
    time::Instant,
};

const EVENTS_PER_TURN: usize = 8;
type ReaderOutcome = Option<oneshot::Receiver<Result<ReaderTermination, Error>>>;
type WriterOutcome = Option<oneshot::Receiver<Result<(), Error>>>;

pub(super) enum Exit {
    User,
    Eof,
}

pub(super) struct Sources<'a> {
    pub events: &'a mut mpsc::Receiver<QueuedEvent>,
    pub ready_event: &'a mut Option<QueuedEvent>,
    pub inputs: &'a mut mpsc::Receiver<QueuedInput>,
    pub reader: &'a mut ReaderOutcome,
    pub writer: &'a mut WriterOutcome,
}

/// Stamp input before a full channel can block its producer. A new decision may
/// be painted between reading a key or click and taking it off the queue.
pub(super) struct QueuedInput {
    pub input: Input,
    pub read_at: std::time::Instant,
}

#[derive(Default)]
struct DecisionBoundary {
    leaving_approval_view: bool,
    painted_at: Option<std::time::Instant>,
}

impl DecisionBoundary {
    fn capture(&self, queued: QueuedInput, ui: &LiveUi, remaining: usize) -> Option<PendingInput> {
        if self.leaving_approval_view || self.painted_at.is_some_and(|at| queued.read_at <= at) {
            match &queued.input {
                Input::Key(key) if !is_ctrl_c(*key) => return None,
                Input::Mouse(event)
                    if matches!(event.kind, crossterm::event::MouseEventKind::Down(_)) =>
                {
                    return None;
                }
                Input::Paste(_) => return None,
                _ => {}
            }
        }
        Some(PendingInput::capture(queued.input, ui, remaining))
    }
}

fn captured_event_prefix(sources: &Sources<'_>) -> usize {
    // Queue capacity is consumed at reserve(), before the reader decodes the
    // frame. len() alone would let input overtake that admitted event.
    sources.events.max_capacity() - sources.events.capacity()
        + usize::from(sources.ready_event.is_some())
}

// No input is processed between capture and apply. A workflow revision therefore
// identifies its selection as well as its owner, including remove/recreate cycles.
// Never snapshot the connection panel or its secret input buffer.
#[derive(PartialEq)]
struct ActivationTarget {
    revision: u64,
    feedback: Option<FeedbackTarget>,
    command_id: Option<String>,
    decision: Option<RenderedDecisionContext>,
    overlay: Option<OverlayKind>,
    help_owner: Option<crate::key_help::Owner>,
    in_approval_view: bool,
    editor_revision: u64,
    editor_editable: bool,
    browse_entry: Option<crate::BrowseTarget>,
    detail_entry: Option<crate::TranscriptEntryId>,
    rendered_decision: Option<RenderedDecisionContext>,
    rendered_decision_choice: Option<usize>,
    rendered_prefix_visible: bool,
    rendered_overlay: Option<OverlayKind>,
    rendered_model: bool,
    rendered_file: Option<usize>,
    rendered_completion: Option<String>,
    rendered_theme: Option<&'static str>,
    rendered_logo: Option<usize>,
    rendered_history: Option<u64>,
    rendered_skill: Option<String>,
    rendered_session: Option<String>,
    session_query: Option<(String, String)>,
    composer_copy: bool,
    mouse_frame: Option<mouse::Frame>,
}

#[derive(PartialEq)]
enum FeedbackTarget {
    Open(u64),
    Edit { request: u64, editor: u64 },
}

impl FeedbackTarget {
    fn capture(ui: &LiveUi, input: &Input) -> Option<Self> {
        let request = ui.approval_revision;
        if let Some(crate::ApprovalView::Feedback(feedback)) = &ui.approval_view {
            return matches!(input, Input::Key(_) | Input::Paste(_)).then_some(Self::Edit {
                request,
                editor: feedback.editor.revision(),
            });
        }
        if !ui.rendered_approval_matches(ui.state.pending_approval.as_ref()?) {
            return None;
        }
        let opens = match input {
            Input::Key(key) => printable_char(*key) == Some('f'),
            Input::Mouse(event) => ui
                .mouse_frame
                .as_ref()?
                .conversation
                .decision_choices
                .iter()
                .any(|row| {
                    row.feedback
                        .is_some_and(|area| mouse::contains(area, *event))
                }),
            _ => false,
        };
        opens.then_some(Self::Open(request))
    }
}

impl ActivationTarget {
    fn capture(ui: &LiveUi, input: &Input) -> Self {
        Self {
            revision: ui.activation_revision,
            feedback: FeedbackTarget::capture(ui, input),
            command_id: ui
                .state
                .current_command
                .as_ref()
                .map(|command| command.id.clone()),
            decision: ui.current_decision_context(),
            overlay: ui.active_overlay(),
            help_owner: ui.key_help.as_ref().map(|help| help.owner.clone()),
            in_approval_view: ui.approval_view.is_some(),
            editor_revision: ui.editor.revision(),
            editor_editable: ui.editor_editable(),
            browse_entry: ui.browse_selected,
            detail_entry: ui.detail_view.selected_entry(),
            rendered_decision: ui.rendered_decision_context.clone(),
            rendered_decision_choice: ui.rendered_decision_choice,
            rendered_prefix_visible: ui.rendered_prefix_visible,
            rendered_overlay: ui.rendered_overlay,
            rendered_model: ui.rendered_model_picker,
            rendered_file: ui.file_picker.rendered_selection(),
            rendered_completion: ui.completion.rendered_selection().map(str::to_owned),
            rendered_theme: ui
                .theme_picker
                .as_ref()
                .and_then(|view| view.rendered_selection()),
            rendered_logo: ui
                .logo_picker
                .as_ref()
                .and_then(|view| view.rendered_selection()),
            rendered_history: ui
                .prompt_history_view
                .as_ref()
                .and_then(|view| view.rendered_selection()),
            rendered_skill: ui
                .discovery_view
                .as_ref()
                .and_then(|view| view.rendered_selection())
                .map(str::to_owned),
            rendered_session: ui
                .session_picker
                .as_ref()
                .and_then(|picker| picker.rendered_selection())
                .map(str::to_owned),
            session_query: ui
                .session_picker
                .as_ref()
                .and_then(|picker| picker.editing_identity()),
            composer_copy: matches!(input, Input::Key(key) if is_ctrl_c(*key)
                && ui.composer_clipboard_action(*key)
                    == Some(crate::clipboard::ClipboardAction::Copy)),
            mouse_frame: matches!(input, Input::Mouse(_) | Input::Scroll(_))
                .then(|| ui.mouse_frame.clone())
                .flatten(),
        }
    }
}

pub(super) struct PendingInput {
    input: Input,
    target: ActivationTarget,
    remaining: usize,
    editor_input: bool,
    catalog_input: bool,
    wheel_input: bool,
    selection_input: bool,
    hover_input: bool,
    stop_click: bool,
    decision_highlight: bool,
}

impl PendingInput {
    pub fn capture(input: Input, ui: &LiveUi, remaining: usize) -> Self {
        let target = ActivationTarget::capture(ui, &input);
        // Ordinary draft editing must survive tool output and status changes.
        // Submission and rendered selections retain the stronger activation guard.
        let editor_input = target.help_owner.is_none()
            && target.overlay.is_none()
            && target.decision.is_none()
            && target.browse_entry.is_none()
            && match &input {
                Input::Paste(_) => true,
                Input::Key(key) if crate::prompt_editor::is_extended_edit_key(*key) => true,
                Input::Key(key) => {
                    let activates = matches!(
                        ui.bindings.action(*key),
                        Some(
                            crate::KeyAction::Submit
                                | crate::KeyAction::AlternateSubmit
                                | crate::KeyAction::RestoreQueue
                                | crate::KeyAction::Browse
                        )
                    ) || matches!(
                        key.code,
                        crossterm::event::KeyCode::Enter | crossterm::event::KeyCode::Tab
                    ) || (ui.file_picker.is_open()
                        && key.code == crossterm::event::KeyCode::Right);
                    !activates
                }
                _ => false,
            };
        let catalog_input = target.overlay == Some(OverlayKind::Session)
            && target.help_owner.is_none()
            && target.decision.is_none()
            && match &input {
                Input::Paste(_) => true,
                Input::Key(key)
                    if key.code == crossterm::event::KeyCode::Char('u')
                        && key.modifiers == crossterm::event::KeyModifiers::CONTROL =>
                {
                    true
                }
                Input::Key(key) => {
                    matches!(
                        key.code,
                        crossterm::event::KeyCode::Char(_) | crossterm::event::KeyCode::Backspace
                    ) && !key.modifiers.intersects(
                        crossterm::event::KeyModifiers::CONTROL
                            | crossterm::event::KeyModifiers::ALT
                            | crossterm::event::KeyModifiers::SUPER,
                    )
                }
                _ => false,
            };
        // A wheel gesture activates nothing. Routing it against the current
        // frame at apply time is safe, so tool output must not swallow it.
        let wheel_input = match &input {
            Input::Scroll(_) => true,
            Input::Mouse(event) => mouse::Scroll::from_event(*event).is_some(),
            _ => false,
        };
        // Dragging and releasing only extend or finish a transcript selection, and a release
        // copies the frame the user saw, so a repaint must not swallow them either.
        let selection_input = matches!(&input, Input::Mouse(event) if matches!(
            event.kind,
            crossterm::event::MouseEventKind::Drag(_) | crossterm::event::MouseEventKind::Up(_)
        ));
        // Pointer motion updates hover state only, so backend output must not drop it or
        // trigger an unrelated repaint.
        let hover_input = matches!(
            &input,
            Input::Mouse(event) if event.kind == crossterm::event::MouseEventKind::Moved
        );
        // Clicking `[stop]` cancels the active command directly, so live tool output or
        // completions must not swallow it unless a decision, overlay, resize, or command
        // transition invalidated the target.
        let stop_click = ui.mouse_enabled
            && target.overlay.is_none()
            && target.help_owner.is_none()
            && target.decision.is_none()
            && target.command_id.is_some()
            && matches!(
                &input,
                Input::Mouse(event)
                    if event.kind
                        == crossterm::event::MouseEventKind::Down(
                            crossterm::event::MouseButton::Left
                        )
                        && mouse::supported(*event)
                        && target.mouse_frame.as_ref().is_some_and(|frame| {
                            frame.layer == mouse::Layer::Conversation
                                && frame
                                    .conversation
                                    .stop_button
                                    .is_some_and(|area| area.contains((event.column, event.row).into()))
                        })
            );
        // Up/Down only move a decision's highlight; Enter is guarded separately by
        // the painted highlight, so tool output must not swallow the arrow keys.
        let decision_highlight = target.decision.is_some()
            && matches!(&input, Input::Key(key) if key.modifiers == crossterm::event::KeyModifiers::NONE
                && matches!(key.code, crossterm::event::KeyCode::Up | crossterm::event::KeyCode::Down));
        Self {
            input,
            target,
            remaining,
            editor_input,
            catalog_input,
            wheel_input,
            selection_input,
            hover_input,
            stop_click,
            decision_highlight,
        }
    }

    pub async fn apply(
        self,
        ui: &mut LiveUi,
        writer: &mpsc::Sender<WriterMessage>,
        limit: usize,
    ) -> Result<LoopControl, Error> {
        let current = ActivationTarget::capture(ui, &self.input);
        // Esc and n belong to the reader or editor that captured them.
        if self.target.in_approval_view
            && !current.in_approval_view
            && matches!(&self.input, Input::Key(key) if !is_ctrl_c(*key))
        {
            return Ok(LoopControl::Continue);
        }
        // A negative decision may deny a replacement decision, but must never
        // become literal text after the waiting workflow has finished.
        let recovery = matches!(&self.input, Input::Key(key) if (is_ctrl_c(*key)
                && !self.target.composer_copy) || is_escape(*key)
                || (self.target.decision.is_some() && current.decision.is_some()
                    && printable_char(*key).is_some_and(|c| c.eq_ignore_ascii_case(&'n'))));
        let same_editor = self.editor_input
            && self.target.help_owner == current.help_owner
            && self.target.overlay == current.overlay
            && self.target.decision == current.decision
            && self.target.browse_entry == current.browse_entry
            && self.target.editor_revision == current.editor_revision
            && self.target.editor_editable == current.editor_editable;
        // A catalog result may replace rows, but must not swallow ordinary
        // search editing captured before it. The first request ID identifies
        // this picker instance across pages and prevents close/reopen ABA.
        let same_catalog = self.catalog_input
            && self.target.session_query.is_some()
            && self.target.session_query == current.session_query
            && self.target.help_owner == current.help_owner
            && self.target.decision == current.decision
            && self.target.overlay == current.overlay;
        let same_stop_click = self.stop_click
            && self.target.overlay == current.overlay
            && self.target.help_owner == current.help_owner
            && self.target.decision == current.decision
            && self.target.mouse_frame == current.mouse_frame
            && self.target.command_id == current.command_id;
        if recovery
            // Dropping the opener could turn the first letter of a reason into
            // an approval. Keep it and edits across unrelated tool output.
            || (self.target.feedback.is_some() && self.target.feedback == current.feedback)
            || same_catalog
            // Focus belongs to no view, so no event between capture and apply makes it stale.
            || matches!(self.input, Input::Redraw | Input::Focus(_) | Input::Error(_))
            || same_editor
            || self.wheel_input
            || self.selection_input
            || self.hover_input
            || same_stop_click
            || (self.decision_highlight && self.target.decision == current.decision)
            || self.target == current
        {
            ui.handle_input(self.input, writer, limit).await
        } else {
            ui.render_pending = true;
            Ok(LoopControl::Continue)
        }
    }
}

/// Events that can replace a workflow, its catalog/selection, or draft policy.
/// Text streaming and telemetry leave those targets intact and must not starve input.
pub(super) fn changes_activation_target(action: &UiAction, state: &UiState) -> bool {
    let UiAction::BackendEvent(event) = action else {
        return false;
    };
    match event {
        // A finished statistics read commits its report and may start the
        // post-prompt history read, which refreshes only session metadata.
        // Neither replaces a picker, decision or draft.
        BackendEvent::CommandFinished { command_type, .. }
            if command_type == CommandKind::GetSessionStats.prefix() =>
        {
            false
        }
        BackendEvent::HistoryPageReceived { command_id, .. }
        | BackendEvent::MessagesReported { command_id, .. }
        | BackendEvent::CommandFinished { command_id, .. } => {
            !state.is_post_prompt_sync(command_id)
        }
        _ => !matches!(
            event,
            BackendEvent::MessageStarted { .. }
                | BackendEvent::MessageDelta { .. }
                | BackendEvent::Diagnostic(_)
                | BackendEvent::ContextEstimated(_)
                | BackendEvent::SessionStatsReported { .. }
                | BackendEvent::DeviceCodeProgress { .. }
                | BackendEvent::RunCompleted(_)
                | BackendEvent::WorkspaceReported { .. }
                | BackendEvent::Other { .. }
        ),
    }
}

pub(super) async fn finish_writer(outcome: &mut WriterOutcome) -> Result<(), Error> {
    wisp_client::transport::finish_writer(outcome).await
}

async fn receive_writer(outcome: &mut WriterOutcome) -> Result<(), Error> {
    match outcome {
        Some(outcome) => outcome.await.map_err(|_| Error::WriterStopped)?,
        None => std::future::pending().await,
    }
}

pub(super) trait InterruptSource {
    async fn receive(&mut self) -> Result<(), Error>;
}

impl InterruptSource for tokio::signal::unix::Signal {
    async fn receive(&mut self) -> Result<(), Error> {
        self.recv()
            .await
            .ok_or_else(|| Error::Io(std::io::Error::other("terminal signal stream ended")))
    }
}

fn poll_outcomes(sources: &mut Sources<'_>, eof: &mut bool) -> Result<(), Error> {
    use oneshot::error::TryRecvError;
    if let Some(writer) = sources.writer.as_mut() {
        match writer.try_recv() {
            Ok(result) => {
                *sources.writer = None;
                result?;
                return Err(Error::WriterStopped);
            }
            Err(TryRecvError::Closed) => {
                *sources.writer = None;
                return Err(Error::WriterStopped);
            }
            Err(TryRecvError::Empty) => {}
        }
    }
    if let Some(reader) = sources.reader.as_mut() {
        match reader.try_recv() {
            Ok(result) => {
                *sources.reader = None;
                result?;
                *eof = true;
            }
            Err(TryRecvError::Closed) => {
                *sources.reader = None;
                return Err(Error::ReaderStopped);
            }
            Err(TryRecvError::Empty) => {}
        }
    }
    Ok(())
}

pub(super) async fn run<B: FrameBackend>(
    ui: &mut LiveUi,
    terminal: &mut Terminal<B>,
    connection: &ConnectionInfo,
    sources: Sources<'_>,
    writer: &mpsc::Sender<WriterMessage>,
    limit: usize,
) -> Result<Exit, Error> {
    // Keep the registration alive while dispatch awaits writes. Recreating a
    // ctrl_c() future leaves a listener gap until its next poll.
    let mut signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    run_with_interrupts(
        ui,
        terminal,
        connection,
        sources,
        writer,
        limit,
        &mut signal,
    )
    .await
}

pub(super) async fn run_with_interrupts<B: FrameBackend>(
    ui: &mut LiveUi,
    terminal: &mut Terminal<B>,
    connection: &ConnectionInfo,
    mut sources: Sources<'_>,
    writer: &mpsc::Sender<WriterMessage>,
    limit: usize,
    signal: &mut impl InterruptSource,
) -> Result<Exit, Error> {
    let mut pending_input: Option<PendingInput> = None;
    let mut boundary = DecisionBoundary::default();
    let mut pending_interrupt: Option<usize> = None;
    let mut eof = false;
    let mut events_open = true;
    let mut next_paint = Instant::now();
    let mut next_activity = Instant::now() + ACTIVITY_INTERVAL;
    let mut next_age_tick = Instant::now() + DIFF_AGE_INTERVAL;
    let mut next_peek_poll = Instant::now() + PEEK_POLL_INTERVAL;
    loop {
        poll_outcomes(&mut sources, &mut eof)?;
        let in_approval_view = ui.approval_view.is_some();
        let mut progressed = false;
        if pending_interrupt.is_none()
            && tokio::select! {
                biased;
                result = signal.receive() => { result?; true }
                _ = std::future::ready(()) => false,
            }
        {
            pending_interrupt = Some(captured_event_prefix(&sources));
            progressed = true;
        }
        let handled_signal = pending_interrupt.is_some();
        if pending_input.is_none() && !eof && !handled_signal {
            match sources.inputs.try_recv() {
                Ok(input) => {
                    pending_input = boundary.capture(input, ui, captured_event_prefix(&sources));
                    progressed = true;
                }
                Err(mpsc::error::TryRecvError::Disconnected) => return Ok(Exit::User),
                Err(mpsc::error::TryRecvError::Empty) => {}
            }
        }
        for _ in 0..EVENTS_PER_TURN {
            poll_outcomes(&mut sources, &mut eof)?;
            // Stop at the captured prefix boundary. Later output belongs after
            // this input even if it was admitted while dispatch awaited a write.
            if !eof
                && pending_interrupt.or_else(|| pending_input.as_ref().map(|input| input.remaining))
                    == Some(0)
            {
                break;
            }
            let event = sources
                .ready_event
                .take()
                .or_else(|| sources.events.try_recv().ok());
            let Some(event) = event else { break };
            if let Some(input) = &mut pending_input {
                input.remaining = input.remaining.saturating_sub(1);
            }
            if let Some(remaining) = &mut pending_interrupt {
                *remaining = remaining.saturating_sub(1);
            }
            progressed = true;
            if ui
                .dispatch(UiAction::BackendEvent(event.event), writer, limit)
                .await?
                == LoopControl::Exit
            {
                return Ok(Exit::User);
            }
            // The remaining field retains the wire permit through dispatch.
        }
        poll_outcomes(&mut sources, &mut eof)?;
        if !eof && pending_interrupt == Some(0) {
            pending_interrupt = None;
            progressed = true;
            if ui.interrupt(writer, limit, true).await? == LoopControl::Exit {
                return Ok(Exit::User);
            }
        }
        if !eof
            && !handled_signal
            && pending_input
                .as_ref()
                .is_some_and(|input| input.remaining == 0)
        {
            let input = pending_input.take().expect("ready input");
            progressed = true;
            if input.apply(ui, writer, limit).await? == LoopControl::Exit {
                return Ok(Exit::User);
            }
            // Opening the editor needs the terminal, which only the loop holds.
            if let Some(request) = ui.editor_request.take()
                && run_editor(ui, terminal, &mut sources, writer, limit, request).await?
                    == LoopControl::Exit
            {
                return Ok(Exit::User);
            }
        }
        if !eof {
            ui.poll_session_catalog(writer, limit).await?;
        }
        // Until the next paint, input still belongs to the visible reader or editor.
        boundary.leaving_approval_view |= in_approval_view && ui.approval_view.is_none();
        let now = Instant::now();
        ui.expire_notice(now.into_std());
        if now >= next_activity {
            ui.advance_activity_animation();
            ui.advance_notice_ticker();
            // Keep a fixed cadence so wake-up lag does not build up and make the
            // notice ticker skip a column; restart it after a long stall.
            next_activity += ACTIVITY_INTERVAL;
            if next_activity <= now {
                next_activity = now + ACTIVITY_INTERVAL;
            }
        }
        if now >= next_age_tick {
            // `/diff` counts its snapshot's age in seconds.
            if ui.diff_age_shown() {
                ui.render_pending = true;
            }
            next_age_tick = now + DIFF_AGE_INTERVAL;
        }
        if now >= next_peek_poll {
            if !eof && ui.poll_process_peek(writer, limit).await? == LoopControl::Exit {
                return Ok(Exit::User);
            }
            next_peek_poll = now + PEEK_POLL_INTERVAL;
        }
        if now >= next_paint {
            ui.advance_stream_reveal(now.into_std());
            ui.advance_panel_slide(now.into_std());
            let painted = ui.render_pending;
            if painted {
                let armed = ui.rendered_decision_context.is_some();
                ui.draw(terminal, connection)?;
                if boundary.leaving_approval_view
                    || (!armed && ui.rendered_decision_context.is_some())
                {
                    boundary.painted_at = Some(std::time::Instant::now());
                    boundary.leaving_approval_view = false;
                }
            }
            next_paint = now + FRAME_INTERVAL;
            // A frame learns the terminal's width, which decides whether the panel
            // is on screen; the reducer hears of a change before the loop waits.
            if !eof {
                ui.sync_side_panel(writer, limit).await?;
                if painted && ui.sync_files_view(writer, limit).await? == LoopControl::Exit {
                    return Ok(Exit::User);
                }
            }
        }
        if eof && sources.ready_event.is_none() && sources.events.is_empty() {
            return Ok(Exit::Eof);
        }
        if progressed {
            tokio::task::yield_now().await;
            continue;
        }
        let catalog_deadline = ui
            .session_picker
            .as_ref()
            .and_then(|picker| picker.request_deadline())
            .filter(|_| {
                ui.state.session_operation.is_none()
                    && ui.state.input_ready
                    && !ui.state.configuration_active()
            });
        let notice_deadline = ui.notice_deadline().map(Instant::from_std);
        tokio::select! {
            biased;
            result = receive_writer(sources.writer) => {
                *sources.writer = None;
                result?;
                return Err(Error::WriterStopped);
            }
            result = receive_reader_outcome(sources.reader) => {
                *sources.reader = None;
                result?;
                eof = true;
            }
            result = signal.receive(), if pending_interrupt.is_none() => {
                result?;
                pending_interrupt = Some(captured_event_prefix(&sources));
            }
            input = sources.inputs.recv(), if pending_input.is_none() && pending_interrupt.is_none() && !eof => {
                match input {
                    Some(input) => pending_input = boundary.capture(input, ui, captured_event_prefix(&sources)),
                    None => return Ok(Exit::User),
                }
            }
            event = sources.events.recv(), if events_open => {
                match event { Some(event) => *sources.ready_event = Some(event), None => events_open = false }
            }
            _ = tokio::time::sleep_until(next_paint), if ui.render_pending || ui.stream_reveal_pending() || ui.panel_slide_active() => {}
            _ = tokio::time::sleep_until(next_activity), if ui.activity_animation_active() || ui.notice_scrolling => {}
            // An idle UI has no other timer, so a notice's deadline needs its own.
            _ = tokio::time::sleep_until(notice_deadline.unwrap_or(next_paint)), if notice_deadline.is_some() => {}
            _ = tokio::time::sleep_until(next_age_tick), if ui.diff_age_shown() => {}
            _ = tokio::time::sleep_until(next_peek_poll), if ui.state.background_processes.peek_polling() => {}
            _ = tokio::time::sleep_until(catalog_deadline.unwrap_or(next_paint).max(Instant::now() + FRAME_INTERVAL)), if catalog_deadline.is_some() => {}
        }
    }
}

/// Runs the user's editor for `request`, keeping backend events flowing until it exits.
///
/// The input task is parked and the terminal suspended first. While the editor runs,
/// backend events are still dispatched, without drawing, because the reader gives up
/// on a backend whose events go unread for a few seconds. The terminal and the input
/// task are taken back before this returns, whatever happened: if handling an event
/// failed or asked to exit, that outcome waits for the editor to close, so the editor
/// is never left holding the terminal of an exited TUI.
///
/// Returns:
///     LoopControl: `Exit` when an event handled during the edit asked to exit.
pub(super) async fn run_editor<B: FrameBackend>(
    ui: &mut LiveUi,
    terminal: &mut Terminal<B>,
    sources: &mut Sources<'_>,
    writer: &mpsc::Sender<WriterMessage>,
    limit: usize,
    request: crate::external_editor::EditorRequest,
) -> Result<LoopControl, Error> {
    let draft = ui.editor.text().to_owned();
    let command = ui.editor_command.clone();
    let gate = ui.input_gate.clone();
    if let Some(gate) = &gate {
        let gate = Arc::clone(gate);
        tokio::task::spawn_blocking(move || gate.pause())
            .await
            .map_err(Error::Task)?;
    }
    let suspended = match terminal.backend_mut().suspend() {
        Ok(suspended) => suspended,
        Err(error) => {
            if let Some(gate) = &gate {
                gate.resume();
            }
            return Err(error.into());
        }
    };
    let mut editor =
        tokio::task::spawn_blocking(move || crate::external_editor::run(&command, request, &draft));
    let mut stopped: Option<Result<LoopControl, Error>> = None;
    let mut events_open = true;
    let outcome = loop {
        if stopped.is_none() {
            if let Some(event) = sources.ready_event.take() {
                match ui
                    .dispatch(UiAction::BackendEvent(event.event), writer, limit)
                    .await
                {
                    Ok(LoopControl::Continue) => {}
                    outcome => stopped = Some(outcome),
                }
                continue;
            }
        }
        tokio::select! {
            biased;
            outcome = &mut editor => break outcome,
            event = sources.events.recv(), if events_open && stopped.is_none() => match event {
                Some(event) => *sources.ready_event = Some(event),
                None => events_open = false,
            },
        }
    };
    let restored = terminal
        .backend_mut()
        .resume(suspended)
        .and_then(|()| crate::terminal::repaint_all(terminal));
    ui.image_placements.invalidate();
    // Suspending reset the pointer, so hovering the border must send its shape again.
    ui.pointer_shape.forget();
    if let Some(gate) = &gate {
        gate.resume();
    }
    restored?;
    let outcome = outcome.map_err(Error::Task)?;
    if let Some(stopped) = stopped {
        return stopped;
    }
    let refresh_diff = matches!(&outcome, crate::external_editor::EditorOutcome::File(..))
        && ui.side_panel.active_tab() == Some(crate::side_panel::PanelMode::Files);
    ui.apply_editor_outcome(outcome);
    if refresh_diff {
        return ui.dispatch(UiAction::RefreshGitDiff, writer, limit).await;
    }
    Ok(LoopControl::Continue)
}

#[cfg(test)]
mod tests;
