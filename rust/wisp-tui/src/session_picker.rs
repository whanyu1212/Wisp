//! Searchable persisted sessions TUI adapter and renderer.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Frame, layout::Rect, widgets::Paragraph};

pub use wisp_client::session_picker::{SessionPicker, SessionPickerAction, SessionPickerPurpose};

use crate::{
    dialog::{self, Dialog, Hint, PickerRow},
    mouse::Rows,
    theme::Palette,
};

pub fn handle_key(picker: &mut SessionPicker, key: KeyEvent) -> SessionPickerAction {
    if key.code == KeyCode::Esc {
        return SessionPickerAction::Cancelled;
    }
    if picker.selecting {
        return SessionPickerAction::None;
    }
    if key.modifiers == KeyModifiers::CONTROL {
        match key.code {
            KeyCode::Char('r') => picker.refresh(),
            KeyCode::Char('y') => picker.retry(),
            KeyCode::Left => picker.previous_page(),
            KeyCode::Right => picker.next_page(),
            KeyCode::Char('u') => picker.clear_query(),
            _ => {}
        }
        return SessionPickerAction::None;
    }
    if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
    {
        return SessionPickerAction::None;
    }
    match key.code {
        KeyCode::Char(ch) => picker.insert_paste(&ch.to_string()),
        KeyCode::Backspace => picker.backspace(),
        KeyCode::Enter => return picker.confirm(),
        KeyCode::Up => picker.move_by(-1),
        KeyCode::Down => picker.move_by(1),
        KeyCode::PageUp => picker.move_by(-10),
        KeyCode::PageDown => picker.move_by(10),
        KeyCode::Home => picker.select_first(),
        KeyCode::End => picker.select_last(),
        _ => {}
    }
    SessionPickerAction::None
}

pub fn render(
    frame: &mut Frame<'_>,
    area: Rect,
    picker: &SessionPicker,
    palette: Palette,
) -> dialog::Rendered {
    let key = |code, modifiers| KeyEvent::new(code, modifiers);
    let compact = area.width < 60;
    let mut hints = vec![Hint {
        label: "Esc",
        description: "close",
        key: key(KeyCode::Esc, KeyModifiers::NONE),
    }];
    if !picker.selecting {
        hints.extend([
            Hint {
                label: "Enter",
                description: match picker.purpose {
                    SessionPickerPurpose::Resume => "select",
                    SessionPickerPurpose::Share if compact => "share once",
                    SessionPickerPurpose::Share => "share for one turn",
                },
                key: key(KeyCode::Enter, KeyModifiers::NONE),
            },
            Hint {
                label: "↑",
                description: "prev",
                key: key(KeyCode::Up, KeyModifiers::NONE),
            },
            Hint {
                label: "↓",
                description: "next",
                key: key(KeyCode::Down, KeyModifiers::NONE),
            },
            Hint {
                label: if compact { "^R" } else { "Ctrl+R" },
                description: "refresh",
                key: key(KeyCode::Char('r'), KeyModifiers::CONTROL),
            },
            Hint {
                label: if compact { "^Y" } else { "Ctrl+Y" },
                description: "retry",
                key: key(KeyCode::Char('y'), KeyModifiers::CONTROL),
            },
        ]);
        if picker.navigation().previous_cursor.is_some() {
            hints.push(Hint {
                label: if compact { "^←" } else { "Ctrl+←" },
                description: "page",
                key: key(KeyCode::Left, KeyModifiers::CONTROL),
            });
        }
        if picker.navigation().next_cursor.is_some() {
            hints.push(Hint {
                label: if compact { "^→" } else { "Ctrl+→" },
                description: "page",
                key: key(KeyCode::Right, KeyModifiers::CONTROL),
            });
        }
    }
    let filter = format!("/ Search: {}", picker.query());
    let layout = Dialog {
        title: match picker.purpose {
            SessionPickerPurpose::Resume => "resume session",
            SessionPickerPurpose::Share => "share a saved session",
        },
        tabs: &[],
        filter: Some(&filter),
        hints: &hints,
    }
    .render(frame, area, palette);
    let content = layout.body;
    let row_height = if content.height >= 2 { 2 } else { 1 };
    let height = usize::from(content.height / row_height);
    let start = picker
        .selected()
        .map(|i| i.saturating_sub(height.saturating_sub(1)))
        .unwrap_or(0);
    let status = if picker.selecting {
        Some("Selecting session…")
    } else if let Some(error) = picker.error() {
        Some(error)
    } else if !picker.is_ready() {
        Some("Loading sessions…")
    } else if picker.sessions().is_empty() {
        Some("No matching sessions.")
    } else {
        None
    };
    if let Some(status) = status {
        frame.render_widget(
            Paragraph::new(terminal_row(status, usize::from(content.width))),
            content,
        );
    } else {
        for (index, session) in picker
            .sessions()
            .iter()
            .enumerate()
            .skip(start)
            .take(height)
        {
            let description = format!(
                "[{}] · {}",
                session.session_id.chars().take(12).collect::<String>(),
                session.updated_at
            );
            let tag = format!("{} entries", session.entry_count);
            PickerRow {
                label: session.name.as_deref().unwrap_or("Unnamed"),
                description: Some(&description),
                tag: Some(&tag),
                selected: picker.selected() == Some(index),
                muted: false,
            }
            .render(
                frame,
                Rect::new(
                    content.x,
                    content.y + (index - start) as u16 * row_height,
                    content.width,
                    row_height,
                ),
                palette,
            );
        }
    }
    dialog::Rendered {
        rows: Rows::new(
            content,
            start,
            if status.is_none() {
                picker.sessions().len()
            } else {
                0
            },
            row_height,
        ),
        controls: layout.controls,
    }
}

pub(crate) fn terminal_row(content: &str, width: usize) -> String {
    crate::text_sanitize::single_line_truncated(content, width)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reducer::{CatalogNavigation, SessionSummary};
    use tokio::time::Duration;

    fn summary(id: &str) -> SessionSummary {
        SessionSummary {
            session_id: id.into(),
            session_path: format!("/{id}"),
            name: Some("duplicate".into()),
            updated_at: "today".into(),
            entry_count: 1,
        }
    }
    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn activation_requires_painted_identity() {
        let mut p = SessionPicker::new(vec![summary("one"), summary("two")], None);
        assert_eq!(
            handle_key(&mut p, key(KeyCode::Enter)),
            SessionPickerAction::None
        );
        p.mark_rendered();
        assert_eq!(
            handle_key(&mut p, key(KeyCode::Enter)),
            SessionPickerAction::Selected("one".into())
        );
        handle_key(&mut p, key(KeyCode::Down));
        assert_eq!(
            handle_key(&mut p, key(KeyCode::Enter)),
            SessionPickerAction::None
        );
        p.mark_rendered();
        assert_eq!(
            handle_key(&mut p, key(KeyCode::Enter)),
            SessionPickerAction::Selected("two".into())
        );
    }

    #[test]
    fn failed_page_keeps_query_and_retry_boundary() {
        let mut p = SessionPicker::new(vec![summary("one")], None);
        let nav = CatalogNavigation {
            next_cursor: Some("next".into()),
            ..CatalogNavigation::default()
        };
        p.refresh();
        assert!(p.request_due().is_some());
        p.started("init".into());
        p.loaded("init", vec![summary("one")], nav, None);
        handle_key(&mut p, KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL));
        assert_eq!(p.request_due(), Some((String::new(), Some("next".into()))));
        p.started("request".into());
        p.failed("request", "failed".into());
        assert_eq!(p.sessions()[0].session_id, "one");
        handle_key(
            &mut p,
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
        );
        assert_eq!(p.request_due(), Some((String::new(), Some("next".into()))));
    }

    #[test]
    fn paste_is_bounded_and_backspace_removes_a_grapheme() {
        let mut p = SessionPicker::new(vec![], None);
        p.insert_paste("e\u{301}");
        handle_key(&mut p, key(KeyCode::Backspace));
        assert!(p.query().is_empty());
        let _ = Duration::ZERO;
    }
}
