//! Backend-catalog-driven model and effort selection UI adapter.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::widgets::Paragraph;
use wisp_protocol::events::ModelLifecycle;

#[cfg(test)]
pub use wisp_client::model_picker::command;
pub use wisp_client::model_picker::{ModelCommand, ModelPicker, ModelPickerAction, ModelPickerRow};

use crate::dialog::{self, Dialog, Hint, PickerRow};
use crate::mouse::Rows;
use crate::session_picker::terminal_row;
use crate::theme::Palette;

pub fn handle_key(picker: &mut ModelPicker, key: KeyEvent, applying: bool) -> ModelPickerAction {
    if key.code == KeyCode::Esc
        || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
    {
        return ModelPickerAction::Close;
    }
    if applying || key.modifiers != KeyModifiers::NONE {
        return ModelPickerAction::None;
    }
    if key.code == KeyCode::Char('r') {
        return ModelPickerAction::Refresh;
    }
    if picker.is_loading() {
        return ModelPickerAction::None;
    }
    match key.code {
        KeyCode::Up => picker.move_by(-1),
        KeyCode::Down => picker.move_by(1),
        KeyCode::PageUp => picker.move_by(-10),
        KeyCode::PageDown => picker.move_by(10),
        KeyCode::Home => picker.move_by(isize::MIN),
        KeyCode::End => picker.move_by(isize::MAX),
        KeyCode::Left => picker.change_effort(-1),
        KeyCode::Right => picker.change_effort(1),
        KeyCode::Enter => return picker.apply_selected(),
        _ => {}
    }
    ModelPickerAction::None
}

pub fn render(
    frame: &mut Frame<'_>,
    area: Rect,
    picker: &ModelPicker,
    applying: bool,
    notice: Option<&str>,
    palette: Palette,
) -> dialog::Rendered {
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let hints = if applying {
        vec![Hint {
            label: "Esc",
            description: "close",
            key: key(KeyCode::Esc),
        }]
    } else {
        vec![
            Hint {
                label: "Enter",
                description: "apply",
                key: key(KeyCode::Enter),
            },
            Hint {
                label: "Esc",
                description: "close",
                key: key(KeyCode::Esc),
            },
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
                label: "r",
                description: "refresh",
                key: key(KeyCode::Char('r')),
            },
        ]
    };
    let layout = Dialog {
        title: "model",
        tabs: &[],
        filter: None,
        hints: &hints,
    }
    .render(frame, area, palette);
    let mut content = layout.body;
    let current = picker
        .catalog()
        .map(|catalog| {
            format!(
                "Current: {} / {} · {}",
                catalog.selection.provider,
                catalog
                    .selection
                    .effective_model
                    .as_deref()
                    .unwrap_or("provider default"),
                catalog
                    .selection
                    .effort
                    .as_deref()
                    .unwrap_or("default effort")
            )
        })
        .unwrap_or_else(|| "Select a model".into());
    // Reserve notices before the current-selection caption so failures stay visible
    // even when the list must use compact one-line rows.
    let notice_height = u16::from(notice.is_some() && content.height >= 3);
    if content.height >= 4 {
        frame.render_widget(
            Paragraph::new(terminal_row(&current, usize::from(content.width)))
                .style(Style::default().fg(palette.muted)),
            Rect {
                height: 1,
                ..content
            },
        );
        content.y += 1;
        content.height -= 1;
    }
    let effort_area = Rect::new(
        content.x,
        content.bottom().saturating_sub(notice_height + 1),
        content.width,
        u16::from(content.height > 0),
    );
    if notice_height > 0 {
        frame.render_widget(
            Paragraph::new(terminal_row(
                notice.unwrap_or(""),
                usize::from(content.width),
            )),
            Rect::new(content.x, content.bottom() - 1, content.width, 1),
        );
    }
    content.height = content
        .height
        .saturating_sub(notice_height + effort_area.height);
    let row_height = if content.height >= 2 { 2 } else { 1 };
    let height = usize::from(content.height / row_height);
    let start = picker.selected().map_or(0, |selected| {
        selected.saturating_sub(height.saturating_sub(1))
    });
    let status = if picker.is_loading() {
        Some("Loading model catalog…")
    } else if picker.catalog().is_none() {
        Some("Catalog unavailable. Press r to retry.")
    } else if picker.rows().is_empty() {
        Some("No models available.")
    } else {
        None
    };
    if let Some(status) = status {
        frame.render_widget(
            Paragraph::new(terminal_row(status, usize::from(content.width))),
            content,
        );
    } else if let Some(catalog) = picker.catalog() {
        for (index, row) in picker.rows().iter().enumerate().skip(start).take(height) {
            let (label, description, tag, muted) = match row {
                ModelPickerRow::Provider(provider) => {
                    let provider = &catalog.providers[*provider];
                    (
                        provider.display_name.clone(),
                        None,
                        Some(if provider.available {
                            "Available"
                        } else {
                            "Unavailable"
                        }),
                        true,
                    )
                }
                ModelPickerRow::Model { provider, model } => {
                    let provider = &catalog.providers[*provider];
                    let model = &provider.models[*model];
                    let tag = if !provider.available {
                        Some("Unavailable")
                    } else {
                        match model.lifecycle {
                            Some(ModelLifecycle::Preview) => Some("Preview"),
                            Some(ModelLifecycle::Legacy) => Some("Legacy"),
                            _ => None,
                        }
                    };
                    let description = if model.effort_levels.is_empty() {
                        "Effort: provider default".into()
                    } else {
                        format!("Effort levels: {}", model.effort_levels.join(", "))
                    };
                    (
                        format!("{}::{}", provider.name, model.id),
                        Some(description),
                        tag,
                        !provider.available,
                    )
                }
            };
            PickerRow {
                label: &label,
                description: description.as_deref(),
                tag,
                selected: picker.selected() == Some(index),
                muted,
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
    let effort = picker
        .selected_model()
        .map(|(provider, model)| {
            let chosen = picker
                .staged_effort(&provider.name, &model.id)
                .unwrap_or("Default");
            if model.effort_levels.is_empty() {
                "Effort: provider default".into()
            } else {
                format!("Effort: {chosen}  ←/→ change")
            }
        })
        .unwrap_or_default();
    let effort = if applying { "Applying…" } else { &effort };
    frame.render_widget(
        Paragraph::new(terminal_row(effort, usize::from(effort_area.width)))
            .style(Style::default().fg(palette.muted)),
        effort_area,
    );
    dialog::Rendered {
        rows: if status.is_some() || applying {
            Rows::default()
        } else {
            Rows::new(content, start, picker.rows().len(), row_height)
        },
        controls: layout.controls,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};
    use serde_json::json;
    use wisp_protocol::events::ModelCatalogSnapshot;

    pub(crate) fn catalog() -> ModelCatalogSnapshot {
        serde_json::from_value(json!({
            "selection": {"provider":"alpha", "model":"alias", "effective_model":"one",
                "catalog_model":"one", "effort":"high"},
            "providers": [
                {"name":"fake", "display_name":"Development", "default_model":"fake",
                    "available":true, "models":[{"id":"fake", "effort_levels":[]}]},
                {"name":"alpha", "display_name":"Alpha", "default_model":"one",
                    "available":true, "models":[
                        {"id":"one", "effort_levels":["low", "high"]},
                        {"id":"two", "lifecycle":"preview", "effort_levels":[]}]},
                {"name":"missing", "display_name":"Missing", "default_model":"one",
                    "available":false, "models":[{"id":"one", "effort_levels":[]}]},
                {"name":"beta", "display_name":"Beta", "default_model":"one",
                    "available":true, "models":[{"id":"one", "lifecycle":"legacy", "effort_levels":["medium"]}]}
            ]
        }))
        .unwrap()
    }

    fn press(picker: &mut ModelPicker, code: KeyCode) -> ModelPickerAction {
        handle_key(picker, KeyEvent::new(code, KeyModifiers::NONE), false)
    }

    #[test]
    fn alias_initial_selection_navigation_and_effort_are_staged() {
        let mut picker = ModelPicker::loading();
        picker.update_catalog(catalog());
        assert_eq!(picker.selected_key(), Some(("alpha".into(), "one".into())));
        assert!(
            matches!(press(&mut picker, KeyCode::Enter), ModelPickerAction::Apply(value) if value.effort.as_deref() == Some("high"))
        );
        press(&mut picker, KeyCode::Left);
        press(&mut picker, KeyCode::Down);
        press(&mut picker, KeyCode::Down); // Skips unavailable provider.
        assert_eq!(picker.selected_key(), Some(("beta".into(), "one".into())));
        press(&mut picker, KeyCode::PageDown); // Clamps; never wraps.
        assert_eq!(picker.selected_key(), Some(("beta".into(), "one".into())));
        press(&mut picker, KeyCode::Home); // Skips development provider.
        assert!(
            matches!(press(&mut picker, KeyCode::Enter), ModelPickerAction::Apply(value) if value.effort.as_deref() == Some("low"))
        );
        picker.update_catalog(catalog()); // Refresh preserves staged effort.
        press(&mut picker, KeyCode::Left);
        press(&mut picker, KeyCode::Left);
        assert!(
            matches!(press(&mut picker, KeyCode::Enter), ModelPickerAction::Apply(value) if value.clear_effort && value.effort.is_none())
        );
        press(&mut picker, KeyCode::End);
        press(&mut picker, KeyCode::PageUp);
        assert_eq!(picker.selected_key(), Some(("alpha".into(), "one".into())));
    }

    #[test]
    fn loading_and_applying_are_dismissible_but_cannot_apply() {
        let mut picker = ModelPicker::loading();
        assert_eq!(press(&mut picker, KeyCode::Enter), ModelPickerAction::None);
        assert_eq!(press(&mut picker, KeyCode::Esc), ModelPickerAction::Close);
        picker.update_catalog(catalog());
        for code in [KeyCode::Enter, KeyCode::Down, KeyCode::Char('r')] {
            assert_eq!(
                handle_key(&mut picker, KeyEvent::new(code, KeyModifiers::NONE), true),
                ModelPickerAction::None
            );
        }
        assert_eq!(
            handle_key(
                &mut picker,
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                true
            ),
            ModelPickerAction::Close
        );
        let mut unavailable = catalog();
        for provider in &mut unavailable.providers {
            provider.available = false;
        }
        picker.update_catalog(unavailable);
        assert_eq!(press(&mut picker, KeyCode::Enter), ModelPickerAction::None);
    }

    #[test]
    fn short_dialog_keeps_notices_effort_and_the_selected_model_visible() {
        let mut picker = ModelPicker::loading();
        picker.update_catalog(catalog());
        let mut terminal = Terminal::new(TestBackend::new(30, 8)).unwrap();
        let mut painted = dialog::Rendered::default();
        terminal
            .draw(|frame| {
                painted = render(
                    frame,
                    frame.area(),
                    &picker,
                    false,
                    Some("Could not apply model"),
                    Palette::default(),
                );
            })
            .unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        for expected in [
            "alpha::one",
            "Effort: high",
            "Could not apply model",
            "Enter apply",
            "Esc close",
        ] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
        assert!(!painted.rows.is_empty());
    }

    #[test]
    fn narrow_and_large_catalog_rendering_is_bounded_and_sanitized() {
        let mut catalog = catalog();
        catalog.providers[1].models[0].id = "unsafe\n\u{1b}[31m\t".repeat(1000);
        catalog.selection.catalog_model = Some(catalog.providers[1].models[0].id.clone());
        let row = catalog.providers[1].models[0].clone();
        catalog.providers[1]
            .models
            .extend(std::iter::repeat_n(row, 500));
        let mut picker = ModelPicker::loading();
        picker.update_catalog(catalog);
        for (width, height) in [(30, 8), (80, 24)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| {
                    render(
                        frame,
                        frame.area(),
                        &picker,
                        false,
                        None,
                        Palette::default(),
                    );
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            assert_eq!(buffer.content.len(), usize::from(width * height));
            assert!(
                buffer
                    .content
                    .iter()
                    .all(|cell| !cell.symbol().chars().any(char::is_control))
            );
            assert!(
                buffer
                    .content
                    .iter()
                    .any(|cell| cell.bg == Palette::default().selected)
            );
            let effort_row = (0..height)
                .find(|&y| {
                    (0..width)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                        .contains("Effort:")
                })
                .expect("effort control should remain visible");
            assert_eq!(buffer[(0, effort_row)].symbol(), "│");
            assert_eq!(buffer[(width - 1, effort_row)].symbol(), "│");
        }
    }
}
