//! Read-only view of a pending request. Never fetch file contents or infer
//! arguments from a transcript card: it may be clipped or belong to another run.

use super::{Error, Input, LiveUi, LoopControl, is_escape, mouse};
use crate::{
    detail_view::wrap_one_row,
    dialog::{Controls, Dialog, Hint},
    reducer::PendingApproval,
    theme::Palette,
    tool_detail::ToolDetailSource,
    ui,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEventKind};
use ratatui::{
    Frame,
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::Paragraph,
};
use similar::{ChangeTag, TextDiff};

/// The dock and the reader must agree when even the expanded request is partial.
pub(super) fn warning(pending: &PendingApproval) -> Option<&'static str> {
    if let ToolDetailSource::Unavailable(reason) = pending.detail_source {
        return Some(reason.label());
    }
    let Some(args) = &pending.inspection else {
        return Some("Arguments truncated · request exceeds retained limits");
    };
    let fields = args.fields();
    let text = |key: &str| fields.get(key).and_then(serde_json::Value::as_str);
    match pending.name.as_str() {
        "edit" | "write" if text("path").is_none_or(str::is_empty) => Some("File path unavailable"),
        "bash"
            if text("command").is_none_or(str::is_empty)
                && !matches!(text("operation"), Some("poll" | "cancel")) =>
        {
            Some("Command unavailable")
        }
        _ => None,
    }
}

impl LiveUi {
    pub(super) fn inspect_approval(&mut self) {
        let Some(pending) = &self.state.pending_approval else {
            return;
        };
        if !pending.grants_allowed
            || !self.rendered_approval_matches(pending)
            || self.unsendable_current_response()
        {
            return;
        }
        self.inspection = Some(Inspection::new(pending));
        self.invalidate_rendered_frame();
    }

    pub(super) fn handle_inspection_input(&mut self, input: Input) -> Result<LoopControl, Error> {
        let key = match input {
            Input::Key(key) => Some(key),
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
        if let Some(key) = key {
            if is_escape(key) {
                self.inspection = None;
                self.invalidate_rendered_frame();
            } else if let Some(reader) = &mut self.inspection {
                reader.navigate(key.code);
                self.render_pending = true;
            }
        }
        Ok(LoopControl::Continue)
    }

    fn scroll_inspection(&mut self, scroll: mouse::Scroll) {
        if let Some(reader) = &mut self.inspection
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

struct Row {
    line: usize,
    number: usize,
    offset: usize,
    text: String,
}

#[derive(Default)]
pub(super) struct Inspection {
    title: &'static str,
    warning: Option<&'static str>,
    // Notes have no change tag or line number, even in monochrome.
    lines: Vec<(Option<ChangeTag>, String)>,
    rows: Vec<Row>,
    width: usize,
    height: usize,
    top: usize,
}

impl Inspection {
    fn new(pending: &PendingApproval) -> Self {
        let mut view = Self {
            warning: warning(pending),
            ..Self::default()
        };
        let mut rest = pending
            .inspection
            .as_ref()
            .map(|args| args.fields())
            .or_else(|| match pending.name.as_str() {
                "bash" | "edit" | "write" => pending.arguments.as_object(),
                _ => None,
            })
            .cloned()
            .unwrap_or_default();
        if matches!(pending.name.as_str(), "edit" | "write")
            && let Some(path) = rest.remove("path")
        {
            view.note(format!("Path: {path}"));
        }
        match &pending.detail_source {
            ToolDetailSource::Edit(_) => {
                view.title = "Proposed edit";
                if let Some(serde_json::Value::Array(edits)) = rest.remove("edits") {
                    view.edits(&edits);
                }
            }
            ToolDetailSource::Write(_) => {
                view.title = "File contents";
                if let Some(serde_json::Value::String(content)) = rest.remove("content") {
                    view.file_contents(&content);
                }
            }
            ToolDetailSource::Unavailable(_) => {
                view.title = "Request";
            }
            _ if pending.name == "bash" => {
                view.title = "Shell command";
                if pending.outside_sandbox {
                    view.note("Outside sandbox");
                }
                if let Some(cwd) = rest.remove("cwd") {
                    view.note(format!("cwd: {cwd}"));
                }
                if let Some(serde_json::Value::String(command)) = rest.get("command") {
                    let [command] = view.visible_endings([command]);
                    for line in format!("$ {command}").split('\n') {
                        view.plain(line);
                    }
                    rest.remove("command");
                }
            }
            _ => {
                view.title = "Tool request";
                view.note(format!("Tool: {}", pending.name));
            }
        }
        if !rest.is_empty() {
            view.note("Arguments");
            for (key, value) in rest {
                view.plain(format!("{key:?}: {value}"));
            }
        } else if view.lines.is_empty() {
            view.note("No details available");
        }
        view
    }

    fn edits(&mut self, edits: &[serde_json::Value]) {
        for (i, edit) in edits.iter().enumerate() {
            self.note(format!("@@ edit {} @@", i + 1));
            // The structured source validated each pair but normalized CR and
            // CRLF. Diff the original arguments, including unchanged context.
            let (Some(old), Some(new)) = (edit["oldText"].as_str(), edit["newText"].as_str())
            else {
                self.warning = Some("Edit unavailable");
                continue;
            };
            let [old, new] = self.visible_endings([old, new]);
            for change in TextDiff::from_lines(&old, &new).iter_all_changes() {
                let line = change.value();
                self.lines
                    .push((Some(change.tag()), line.trim_end_matches('\n').to_owned()));
                if !line.ends_with('\n') {
                    self.note("No final newline");
                }
            }
            if let Some(fields) = edit.as_object() {
                for (key, value) in fields {
                    if !matches!(key.as_str(), "oldText" | "newText") {
                        self.note(format!("{key:?}: {value}"));
                    }
                }
            }
        }
    }

    fn file_contents(&mut self, content: &str) {
        if content.is_empty() {
            self.note("(empty file)");
            return;
        }
        let [text] = self.visible_endings([content]);
        for line in text.lines() {
            self.plain(line);
        }
        if !text.ends_with('\n') {
            self.note("No final newline");
        }
    }

    fn visible_endings<const N: usize>(&mut self, texts: [&str; N]) -> [String; N] {
        if texts.iter().any(|text| text.contains('\r')) {
            self.note(r"Escaped: \r = carriage return, \\ = backslash");
            texts.map(|text| text.replace('\\', "\\\\").replace('\r', "\\r"))
        } else {
            texts.map(str::to_owned)
        }
    }

    fn note(&mut self, text: impl Into<String>) {
        self.lines.push((None, text.into()));
    }

    fn plain(&mut self, text: impl Into<String>) {
        self.lines.push((Some(ChangeTag::Equal), text.into()));
    }

    fn navigate(&mut self, key: KeyCode) {
        let page = self.height.saturating_sub(1).max(1) as isize;
        match key {
            KeyCode::Home => self.top = 0,
            KeyCode::End => self.top = self.rows.len().saturating_sub(self.height),
            KeyCode::Up => self.scroll(-1),
            KeyCode::Down => self.scroll(1),
            KeyCode::PageUp => self.scroll(-page),
            KeyCode::PageDown => self.scroll(page),
            _ => {}
        }
    }

    fn scroll(&mut self, delta: isize) {
        self.top = self
            .top
            .saturating_add_signed(delta)
            .min(self.rows.len().saturating_sub(self.height));
    }

    fn layout(&mut self, width: usize, height: usize) {
        self.height = height;
        if self.width != width {
            let anchor = self
                .rows
                .get(self.top)
                .map_or((0, 0), |r| (r.line, r.offset));
            self.width = width;
            self.rows.clear();
            let mut number = 0;
            for (line, (tag, text)) in self.lines.iter().enumerate() {
                number += usize::from(tag.is_some());
                let mut start = 0;
                loop {
                    let (part, end) = wrap_one_row(text, start, width);
                    if line == anchor.0 && start <= anchor.1 {
                        self.top = self.rows.len();
                    }
                    self.rows.push(Row {
                        line,
                        number,
                        offset: start,
                        text: part,
                    });
                    if end >= text.len() {
                        break;
                    }
                    start = end;
                }
            }
        }
        self.scroll(0);
    }

    pub(super) fn render(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        palette: Palette,
    ) -> Controls {
        ui::clear_overlay(frame, area, palette);
        let title = if area.width < 33 {
            format!("{}: Read only", self.title)
        } else {
            format!("{} · Read only", self.title)
        };
        let back = if area.width >= 48 {
            "Back to approval"
        } else {
            "back"
        };
        let hint = |label, description, code| Hint {
            label,
            description,
            key: KeyEvent::new(code, KeyModifiers::NONE),
        };
        let hints = [
            hint("Esc", back, KeyCode::Esc),
            hint("↑", "up", KeyCode::Up),
            hint("↓", "down", KeyCode::Down),
            hint("PgUp", "page", KeyCode::PageUp),
            hint("PgDn", "page", KeyCode::PageDown),
        ];
        let layout = Dialog {
            title: &title,
            tabs: &[],
            filter: None,
            hints: if area.width >= 68 {
                &hints
            } else {
                &hints[..3]
            },
        }
        .render_with_border(frame, area, palette, Style::default().fg(palette.warning));
        let body = layout.body;
        let width = usize::from(body.width);
        let height =
            usize::from(body.height).saturating_sub(1 + usize::from(self.warning.is_some()));
        let digits = self.lines.len().to_string().len().max(2);
        self.layout(width.saturating_sub(digits + 3).max(1), height);
        let mut lines = Vec::new();
        if let Some(warning) = self.warning {
            lines.push(Line::styled(
                crate::session_picker::terminal_row(warning, width),
                Style::default().fg(palette.warning),
            ));
        }
        let end = (self.top + height).min(self.rows.len());
        for row in &self.rows[self.top..end] {
            let (sign, style) = match self.lines[row.line].0 {
                Some(ChangeTag::Insert) => ('+', palette.diff_line(false)),
                Some(ChangeTag::Delete) => ('-', palette.diff_line(true)),
                Some(ChangeTag::Equal) => (' ', Style::default()),
                None => ('·', Style::default().fg(palette.muted)),
            };
            let gutter = if row.offset != 0 {
                " ".repeat(digits + 3)
            } else if self.lines[row.line].0.is_none() {
                format!("{:digits$} {sign} ", "")
            } else {
                format!("{:>digits$} {sign} ", row.number)
            };
            lines.push(
                Line::from(vec![
                    Span::styled(gutter, Style::default().fg(palette.muted)),
                    Span::raw(row.text.as_str()),
                ])
                .style(style),
            );
        }
        lines.resize(usize::from(body.height).saturating_sub(1), Line::default());
        // A single shell command can wrap over many screens.
        let unit = if self.rows.len() == self.lines.len() {
            "Lines"
        } else {
            "Rows"
        };
        lines.push(Line::styled(
            format!("{unit} {}–{end} of {}", self.top + 1, self.rows.len()),
            Style::default().fg(palette.muted),
        ));
        frame.render_widget(Paragraph::new(lines), body);
        layout.controls
    }
}
