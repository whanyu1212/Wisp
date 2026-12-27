//! Temporary views tied to the currently displayed approval. Both leave the
//! composer, its undo history and its attachments alone.

use super::{
    EditorAction, Error, Input, LiveUi, LoopControl, PromptEditor, UiAction, WriterMessage,
    approval_inspection::Inspection, is_escape, mouse,
};
use crossterm::event::{MouseButton, MouseEventKind};
use tokio::sync::mpsc;

// The backend sends the reason as the tool error text, capped at 2,000 characters.
const DENIED: &str = "User denied this call: ";
const MAX_FEEDBACK: usize = 2_000 - DENIED.len();

pub(super) enum ApprovalView {
    Inspect(Inspection),
    Feedback(Feedback),
}

#[derive(Default)]
pub(super) struct Feedback {
    pub editor: PromptEditor,
    pub warning: Option<&'static str>,
}

impl LiveUi {
    pub(super) fn inspect_approval(&mut self) {
        if let Some(pending) = &self.state.pending_approval
            && pending.grants_allowed
            && self.rendered_approval_matches(pending)
            && !self.unsendable_current_response()
        {
            self.approval_view = Some(ApprovalView::Inspect(Inspection::new(pending)));
            self.invalidate_rendered_frame();
        }
    }

    pub(super) fn open_feedback(&mut self) {
        if let Some(pending) = &self.state.pending_approval
            && self.rendered_approval_matches(pending)
            && !self.unsendable_current_response()
        {
            self.approval_view = Some(ApprovalView::Feedback(Feedback::default()));
            self.invalidate_rendered_frame();
        }
    }

    pub(super) async fn handle_approval_view_input(
        &mut self,
        input: Input,
        writer: &mpsc::Sender<WriterMessage>,
        limit: usize,
    ) -> Result<LoopControl, Error> {
        let key = match input {
            Input::Key(key) => Some(key),
            Input::Paste(text) => {
                if let Some(ApprovalView::Feedback(feedback)) = &mut self.approval_view {
                    if text.chars().count() > MAX_FEEDBACK {
                        feedback.warning = Some("Paste too long. Try less.");
                    } else {
                        feedback.editor.insert_paste(&text);
                        feedback.warning = None;
                    }
                    self.render_pending = true;
                }
                None
            }
            Input::Redraw => {
                self.refresh_on_redraw();
                None
            }
            Input::Error(error) => return Err(Error::Io(error)),
            Input::Mouse(event) if self.mouse_enabled && mouse::supported(event) => {
                if event.kind == MouseEventKind::Down(MouseButton::Left)
                    && event.modifiers.is_empty()
                {
                    self.mouse_frame
                        .as_ref()
                        .and_then(|frame| frame.dialog_controls.key_at(event.column, event.row))
                } else {
                    if let Some(scroll) = mouse::Scroll::from_event(event) {
                        self.scroll_inspection(scroll);
                    }
                    None
                }
            }
            Input::Scroll(scroll) if self.mouse_enabled => {
                self.scroll_inspection(scroll);
                None
            }
            _ => None,
        };
        let Some(key) = key else {
            return Ok(LoopControl::Continue);
        };
        self.render_pending = true;
        if is_escape(key) {
            self.approval_view = None;
            self.invalidate_rendered_frame();
            return Ok(LoopControl::Continue);
        }
        match &mut self.approval_view {
            Some(ApprovalView::Inspect(reader)) => reader.navigate(key.code),
            Some(ApprovalView::Feedback(feedback)) => match feedback.editor.handle_key(key) {
                EditorAction::Submit => {
                    let reason = feedback.editor.text().trim();
                    if reason.is_empty() {
                        feedback.warning = Some("Enter a reason first.");
                    } else if reason.chars().count() > MAX_FEEDBACK {
                        feedback.warning = Some("Too long. Shorten feedback.");
                    } else if let Some(pending) = &self.state.pending_approval {
                        let action = UiAction::ApprovalDecision {
                            call_id: pending.call_id.clone(),
                            approved: false,
                            reason: Some(format!("{DENIED}{reason}")),
                            scope: None,
                        };
                        return self.dispatch_decision(action, writer, limit).await;
                    }
                }
                EditorAction::Edit(_) => feedback.warning = None,
                EditorAction::Ignored => {}
            },
            None => {}
        }
        Ok(LoopControl::Continue)
    }

    fn scroll_inspection(&mut self, scroll: mouse::Scroll) {
        if let Some(ApprovalView::Inspect(reader)) = &mut self.approval_view
            && self
                .mouse_frame
                .as_ref()
                .and_then(|frame| frame.popup)
                .is_some_and(|area| mouse::contains(area, scroll.event))
        {
            reader.scroll(scroll.lines as isize);
            self.render_pending = true;
        }
    }
}
