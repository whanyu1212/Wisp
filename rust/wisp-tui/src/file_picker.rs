//! Composer-local `@` file picker UI adapter and overlay renderer.

use crate::dialog::{self, Dialog, Hint, PickerRow};
use crate::mouse::Rows;
use crate::prompt_editor::PromptEditor;
use crate::reducer::project_files::ProjectFiles;
use crate::theme::Palette;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::Rect,
    style::Style,
    widgets::{Paragraph, Wrap},
};
use wisp_protocol::events::ProjectFileKind;

pub(crate) use wisp_client::file_picker::{FilePicker, PickerAction, entry_path, format_reference};

#[cfg(test)]
#[path = "file_picker_tests.rs"]
mod tests;

pub(crate) fn sync_editor(picker: &mut FilePicker, editor: &PromptEditor) {
    picker.sync_text(
        editor.text(),
        editor.cursor_offset(),
        editor.selection_range().is_some(),
    );
}

pub(crate) fn handle_key(picker: &mut FilePicker, key: KeyEvent) -> PickerAction {
    if key.code == KeyCode::Tab
        && key.modifiers == KeyModifiers::NONE
        && picker.reopen_if_dismissed()
    {
        return PickerAction::Consumed;
    }
    if !picker.is_open() || key.modifiers != KeyModifiers::NONE {
        return PickerAction::Ignored;
    }
    match key.code {
        KeyCode::Esc => picker.dismiss(),
        KeyCode::Tab => picker.toggle_tree(),
        KeyCode::Up => picker.move_up(),
        KeyCode::Down => picker.move_down(),
        KeyCode::Left if picker.is_tree() => picker.collapse_or_parent(),
        KeyCode::Right if picker.is_tree() => picker.expand(),
        KeyCode::Enter => return picker.confirm(),
        _ => return PickerAction::Ignored,
    }
    PickerAction::Consumed
}

pub(crate) fn render(
    picker: &mut FilePicker,
    frame: &mut Frame<'_>,
    area: Rect,
    files: &ProjectFiles,
    palette: Palette,
) -> dialog::Rendered {
    picker.invalidate();
    crate::ui::clear_overlay(frame, area, palette);
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let mut hints = vec![Hint {
        label: "Enter",
        description: "insert",
        key: key(KeyCode::Enter),
    }];
    if area.width >= 38 {
        hints.push(Hint {
            label: "Tab",
            description: "mode",
            key: key(KeyCode::Tab),
        });
    }
    hints.push(Hint {
        label: "Esc",
        description: "close",
        key: key(KeyCode::Esc),
    });
    if area.width >= 48 {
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
        ]);
    }
    let layout = Dialog {
        title: if picker.is_tree() {
            "@ files: tree"
        } else {
            "@ files: fuzzy"
        },
        tabs: &[],
        filter: None,
        hints: &hints,
    }
    .render(frame, area, palette);
    let inner = layout.body;
    if inner.height == 0 || inner.width == 0 {
        return dialog::Rendered {
            rows: Rows::default(),
            controls: layout.controls,
        };
    }
    let limited = files.snapshot().is_some_and(|snapshot| snapshot.truncated);
    let status = if files.loading() {
        Some(if files.snapshot.is_some() {
            "Refreshing project files…"
        } else if files.partial() {
            "Indexing · showing available matches"
        } else {
            "Loading project files…"
        })
    } else if files.error.is_some() {
        Some("Index unavailable · reopen to retry")
    } else if limited {
        Some("Limited snapshot • paths omitted")
    } else {
        None
    };
    let rows = picker.rows();
    let message = if picker.is_overlong() {
        Some("Reference query exceeds 4096 bytes; shorten it to browse.".into())
    } else if rows.is_empty()
        && !files.loading()
        && let Some(error) = &files.error
    {
        Some(format!(
            "{} Close/reopen to retry.",
            crate::ui::sanitize_for_terminal(error)
        ))
    } else if rows.is_empty() {
        let message = if limited && !files.loading() && files.error.is_none() {
            "No matches in limited snapshot."
        } else {
            status.unwrap_or("No matching project files.")
        };
        Some(message.to_owned())
    } else {
        None
    };
    if let Some(message) = message {
        frame.render_widget(Paragraph::new(message).wrap(Wrap { trim: true }), inner);
        return dialog::Rendered {
            rows: Rows::default(),
            controls: layout.controls,
        };
    }
    let list_area = if inner.height >= 2 {
        frame.render_widget(
            Paragraph::new(status.unwrap_or(if picker.is_tree() {
                "←/→ folders • Tab fuzzy"
            } else {
                "Top 30 matches • Tab tree"
            }))
            .style(Style::default().fg(palette.muted)),
            Rect { height: 1, ..inner },
        );
        Rect {
            y: inner.y + 1,
            height: inner.height - 1,
            ..inner
        }
    } else {
        inner
    };
    if list_area.height == 0 {
        return dialog::Rendered {
            rows: Rows::default(),
            controls: layout.controls,
        };
    }
    let snapshot = picker.snapshot().expect("rows have snapshot");
    let offset = picker
        .selected()
        .saturating_sub(usize::from(list_area.height) - 1);
    for (row_idx, &index) in rows
        .iter()
        .enumerate()
        .skip(offset)
        .take(usize::from(list_area.height))
    {
        let entry = &snapshot.entries[index];
        let label = if picker.is_tree() {
            let depth = entry.path.matches('/').count().min(12);
            let marker = if entry.kind == ProjectFileKind::Directory {
                if picker.is_expanded(index) {
                    "▾ "
                } else {
                    "▸ "
                }
            } else {
                "  "
            };
            format!(
                "{}{marker}{}",
                " ".repeat(depth * 2),
                entry.path.rsplit('/').next().unwrap_or(&entry.path)
            )
        } else {
            entry_path(entry).into_owned()
        };
        let row_area = Rect::new(
            list_area.x,
            list_area.y + (row_idx - offset) as u16,
            list_area.width,
            1,
        );
        PickerRow {
            label: &label,
            description: None,
            tag: None,
            selected: row_idx == picker.selected(),
            muted: false,
        }
        .render(frame, row_area, palette);
    }
    let rendered = rows.get(picker.selected()).copied();
    let row_count = rows.len();
    picker.mark_rendered(rendered);
    dialog::Rendered {
        rows: Rows::new(list_area, offset, row_count, 1),
        controls: layout.controls,
    }
}
