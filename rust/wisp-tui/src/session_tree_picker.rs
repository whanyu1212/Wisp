//! Bounded session-tree picker with keyboard activation and pointer selection.

use crate::dialog::{self, Dialog, Hint};
use crate::mouse::Rows;
use crate::reducer::{SessionTreeNode, SessionTreeView};
use crate::session_picker::terminal_row;
use crate::theme::Palette;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};

#[cfg(test)]
pub use wisp_client::session_tree_picker::PAGE_STEP;
pub use wisp_client::session_tree_picker::{
    SessionTreePicker, SessionTreePickerAction, compact_id,
};

pub fn handle_key(picker: &mut SessionTreePicker, key: KeyEvent) -> SessionTreePickerAction {
    if key.modifiers != KeyModifiers::NONE {
        return SessionTreePickerAction::None;
    }
    match key.code {
        KeyCode::Esc => SessionTreePickerAction::Cancelled,
        KeyCode::Enter => picker.confirm(),
        KeyCode::Char('f') if picker.view() == SessionTreeView::Tree => picker.fork_selected(),
        KeyCode::Up => {
            picker.move_by(-1);
            SessionTreePickerAction::None
        }
        KeyCode::Down => {
            picker.move_by(1);
            SessionTreePickerAction::None
        }
        KeyCode::PageUp => {
            picker.move_by(-(wisp_client::session_tree_picker::PAGE_STEP as isize));
            SessionTreePickerAction::None
        }
        KeyCode::PageDown => picker.page_down(),
        KeyCode::Home => {
            picker.select_first();
            SessionTreePickerAction::None
        }
        KeyCode::End => {
            picker.select_last();
            SessionTreePickerAction::None
        }
        _ => SessionTreePickerAction::None,
    }
}

pub fn render(
    frame: &mut Frame<'_>,
    area: Rect,
    picker: &SessionTreePicker,
    palette: Palette,
) -> dialog::Rendered {
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let prompts = picker.view() == SessionTreeView::Prompts;
    let mut hints = vec![
        Hint {
            label: "Enter",
            description: if prompts { "fork and edit" } else { "navigate" },
            key: key(KeyCode::Enter),
        },
        Hint {
            label: "Esc",
            description: "close",
            key: key(KeyCode::Esc),
        },
    ];
    if !prompts {
        hints.insert(
            1,
            Hint {
                label: "f",
                description: "fork user",
                key: key(KeyCode::Char('f')),
            },
        );
    }
    if area.width >= 56 {
        hints.extend([
            Hint {
                label: "↑",
                description: "prev",
                key: key(KeyCode::Up),
            },
            Hint {
                label: "↓",
                description: "next",
                key: key(KeyCode::Down),
            },
            Hint {
                label: "PgUp",
                description: "page",
                key: key(KeyCode::PageUp),
            },
            Hint {
                label: "PgDn",
                description: "page",
                key: key(KeyCode::PageDown),
            },
        ]);
    }
    let layout = Dialog {
        title: if prompts {
            "rewind to a prompt"
        } else {
            "session tree"
        },
        tabs: &[],
        filter: None,
        hints: &hints,
    }
    .render(frame, area, palette);
    let mut inner = layout.body;
    if prompts && inner.height > 0 {
        let note = if inner.width >= 38 {
            "Fork before prompt. Keep current files."
        } else {
            "Keep current files."
        };
        let row = Rect { height: 1, ..inner };
        frame.render_widget(Paragraph::new(note).style(palette.base()), row);
        inner.y += 1;
        inner.height -= 1;
    }
    if inner.width == 0 || inner.height == 0 {
        return dialog::Rendered {
            rows: Rows::default(),
            controls: layout.controls,
        };
    }
    let height = usize::from(inner.height);
    let marker_rows = usize::from(picker.earlier_nodes_omitted());
    let visible_nodes = height.saturating_sub(marker_rows).max(1);
    let start = picker
        .selected()
        .map(|selected| selected.saturating_sub(visible_nodes.saturating_sub(1)))
        .unwrap_or(0);
    let mut next_y = inner.y;
    if picker.earlier_nodes_omitted() {
        let marker_area = Rect::new(inner.x + 1, next_y, inner.width.saturating_sub(2), 1);
        frame.render_widget(
            Paragraph::new(terminal_row(
                if prompts {
                    "… newer prompts omitted; reopen rewind to restart"
                } else {
                    "… earlier nodes omitted; reopen /tree to restart"
                },
                usize::from(marker_area.width),
            ))
            .style(Style::default().fg(palette.muted)),
            marker_area,
        );
        next_y += 1;
    }
    if picker.node_count() == 0 {
        let empty_area = Rect::new(inner.x + 1, next_y, inner.width.saturating_sub(2), 1);
        frame.render_widget(
            Paragraph::new(terminal_row(
                if prompts {
                    "No prompts on this branch."
                } else {
                    "No persisted tree nodes."
                },
                usize::from(empty_area.width),
            ))
            .style(Style::default().fg(palette.muted)),
            empty_area,
        );
    } else if usize::from(next_y) < usize::from(inner.bottom()) {
        let active_leaf_id = picker.active_leaf_id();
        let rows_available = usize::from(inner.bottom() - next_y);
        for (visible_index, (index, node)) in picker
            .nodes()
            .enumerate()
            .skip(start)
            .take(rows_available)
            .enumerate()
        {
            let selected = picker.selected() == Some(index);
            let active = active_leaf_id == Some(node.entry_id.as_str());
            let row = Rect::new(inner.x, next_y + visible_index as u16, inner.width, 1);
            let base = if selected {
                palette.selection()
            } else {
                palette.base()
            };
            frame.render_widget(Block::default().style(base), row);
            let content = Rect::new(row.x + 1, row.y, row.width.saturating_sub(2), 1);
            if content.width > 0 {
                frame.render_widget(
                    Paragraph::new(if prompts {
                        let preview = if node.preview.is_empty() {
                            "[Empty prompt]"
                        } else {
                            &node.preview
                        };
                        Line::raw(terminal_row(preview, usize::from(content.width)))
                    } else {
                        tree_line(node, selected, active, usize::from(content.width), palette)
                    }),
                    content,
                );
            }
        }
    }
    dialog::Rendered {
        rows: Rows::new(
            Rect {
                y: inner.y.saturating_add(marker_rows as u16),
                height: inner.height.saturating_sub(marker_rows as u16),
                ..inner
            },
            start,
            picker.node_count(),
            1,
        ),
        controls: layout.controls,
    }
}

fn tree_line(
    node: &SessionTreeNode,
    selected: bool,
    active: bool,
    width: usize,
    palette: Palette,
) -> Line<'static> {
    let role_or_kind = node.role.as_deref().unwrap_or_else(|| node.kind.as_str());
    let parent = node
        .parent_id
        .as_deref()
        .map(compact_id)
        .unwrap_or("root".into());
    let preview = if node.preview_truncated {
        format!("{}…", node.preview)
    } else {
        node.preview.clone()
    };
    let content = terminal_row(
        &format!(
            "{} {:<10} {} · id {} · parent {}",
            if active { "*" } else { " " },
            role_or_kind,
            preview,
            compact_id(&node.entry_id),
            parent,
        ),
        width,
    );
    let style = if selected {
        palette
            .selected_row(Style::default().fg(if active {
                palette.success
            } else {
                palette.foreground
            }))
            .add_modifier(Modifier::BOLD)
    } else if active {
        Style::default().fg(palette.success)
    } else {
        Style::default().fg(palette.foreground)
    };
    Line::from(Span::styled(content, style))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reducer::{SessionIdentity, SessionTreeNodeKind, SessionTreePage};

    fn page(start: usize, count: usize, truncated: bool) -> SessionTreePage {
        let nodes = (start..start + count)
            .map(|index| SessionTreeNode {
                entry_id: format!("entry-{index}"),
                parent_id: index.checked_sub(1).map(|parent| format!("entry-{parent}")),
                created_at: "2026-01-02T03:04:05Z".into(),
                kind: SessionTreeNodeKind::Message,
                role: Some(if index % 2 == 0 { "user" } else { "assistant" }.into()),
                preview: format!("node {index}"),
                preview_truncated: false,
            })
            .collect::<Vec<_>>();
        SessionTreePage {
            session: Some(SessionIdentity {
                session_id: "session-1".into(),
                session_path: "session-1.jsonl".into(),
                session_name: None,
            }),
            active_leaf_id: Some("entry-399".into()),
            total_node_count: 600,
            next_after_entry_id: truncated.then(|| format!("entry-{}", start + count - 1)),
            nodes,
            truncated,
        }
    }

    #[test]
    fn only_user_messages_can_fork() {
        let mut picker = SessionTreePicker::new(page(0, 2, false), SessionTreeView::Tree);
        assert_eq!(
            handle_key(
                &mut picker,
                KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE)
            ),
            SessionTreePickerAction::Fork("entry-0".into())
        );
        handle_key(
            &mut picker,
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
        );
        assert_eq!(
            handle_key(
                &mut picker,
                KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE)
            ),
            SessionTreePickerAction::ForkUnavailable
        );
    }

    #[test]
    fn final_page_down_requests_the_next_cursor_and_rows_are_terminal_safe() {
        let mut picker = SessionTreePicker::new(page(0, 2, true), SessionTreeView::Tree);
        handle_key(&mut picker, KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        assert_eq!(
            handle_key(
                &mut picker,
                KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE)
            ),
            SessionTreePickerAction::LoadNext("entry-1".into())
        );
        assert_eq!(
            handle_key(
                &mut picker,
                KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE)
            ),
            SessionTreePickerAction::LoadNext("entry-1".into())
        );

        let mut node = picker.selected_node().unwrap().clone();
        node.preview = "unsafe\u{1b}[2J界界界界".into();
        let line = tree_line(&node, true, true, 16, Palette::default());
        let content = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert!(!content.contains('\u{1b}'));
        assert!(content.contains('*'));
        assert!(unicode_width::UnicodeWidthStr::width(content.as_str()) <= 16);
    }

    #[test]
    fn navigation_and_tiny_terminal_render_are_bounded() {
        let mut picker = SessionTreePicker::new(page(0, 30, false), SessionTreeView::Tree);
        handle_key(
            &mut picker,
            KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
        );
        assert_eq!(picker.selected(), Some(PAGE_STEP));
        handle_key(
            &mut picker,
            KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
        );
        assert_eq!(picker.selected(), Some(0));
        handle_key(&mut picker, KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        assert_eq!(picker.selected(), Some(29));
        handle_key(
            &mut picker,
            KeyEvent::new(KeyCode::Home, KeyModifiers::NONE),
        );
        assert_eq!(picker.selected(), Some(0));

        let backend = ratatui::backend::TestBackend::new(1, 1);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                render(frame, frame.area(), &picker, Palette::default());
            })
            .unwrap();
    }
}
