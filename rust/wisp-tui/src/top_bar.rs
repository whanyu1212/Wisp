//! Session title and bottom-right side-panel controls.

use crate::reducer::UiState;
use crate::side_panel::{self, PanelMode, SidePanel};
use crate::theme::Palette;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

/// Blank columns at each end of the bar.
const MARGIN: u16 = 1;

/// What clicking a painted tab or close button does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TabAction {
    Mode(PanelMode),
    Close,
}

/// A painted tab or close button, which a left click on `area` activates.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Tab {
    pub area: Rect,
    pub action: TabAction,
}

// Below this width, let the status line keep its full permission and context budget.
const SHARED_FOOTER_WIDTH: u16 = 60;

fn separate_row(frame: Rect) -> bool {
    frame.width < SHARED_FOOTER_WIDTH && frame.height >= crate::ui::MIN_TERMINAL_HEIGHT + 2
}

/// Split a frame into the top bar's row and the body beneath it, where the
/// conversation, the side panel, and popups lay out.
pub(crate) fn split(frame: Rect) -> (Rect, Rect) {
    let height = frame.height.min(1);
    (
        Rect { height, ..frame },
        Rect {
            y: frame.y + height,
            height: frame.height - height - u16::from(separate_row(frame)),
            ..frame
        },
    )
}

pub(crate) fn render_title(frame: &mut Frame<'_>, area: Rect, state: &UiState, palette: Palette) {
    frame.render_widget(Paragraph::default().style(palette.base()), area);
    if separate_row(frame.area()) {
        let frame_area = frame.area();
        frame.render_widget(
            Paragraph::default().style(palette.base()),
            Rect::new(frame_area.x, frame_area.bottom() - 1, frame_area.width, 1),
        );
    }
    let title = Span::styled(
        side_panel::session_title(state),
        Style::default().add_modifier(Modifier::BOLD),
    );
    frame.render_widget(
        Paragraph::new(side_panel::spread(
            vec![title],
            vec![],
            usize::from(area.width.saturating_sub(2 * MARGIN)),
        ))
        .style(palette.base()),
        area.inner(ratatui::layout::Margin::new(MARGIN, 0)),
    );
}

/// One rectangle drives both status-line reservation and pointer coordinates.
/// At minimum height a narrow decision surface takes priority over mouse shortcuts.
pub(crate) fn tabs_area(frame: Rect, panel: &SidePanel) -> Rect {
    if frame.width < SHARED_FOOTER_WIDTH && !separate_row(frame) {
        return Rect::default();
    }
    let labels = PanelMode::ALL.map(|mode| mode.label().width() as u16 + 2);
    let width = labels.iter().sum::<u16>() + 1 + if panel.visible() { 4 } else { 0 };
    Rect::new(
        frame.right().saturating_sub(width + MARGIN),
        frame.bottom().saturating_sub(1),
        width,
        1,
    )
}

pub(crate) fn render_tabs(frame: &mut Frame<'_>, panel: &SidePanel, palette: Palette) -> Vec<Tab> {
    let inner = tabs_area(frame.area(), panel);
    if inner.is_empty() {
        return Vec::new();
    }
    let active = panel.active_tab();
    // Each tab pads its label by a column on both sides, which its click target
    // includes, and tabs sit a column apart against the right margin.
    let mut spans = Vec::new();
    let mut targets = Vec::new();
    let mut offset = 0u16;
    for mode in PanelMode::ALL {
        if !spans.is_empty() {
            spans.push(Span::raw(" "));
            offset += 1;
        }
        let label = format!(" {} ", mode.label());
        let width = label.width() as u16;
        let style = if active == Some(mode) {
            let mut style = Style::default()
                .fg(palette.primary)
                .add_modifier(Modifier::BOLD);
            if panel.overlay_open() {
                style = style.add_modifier(Modifier::REVERSED);
            } else if panel.docked() && palette.shows_bands() {
                style = style.bg(palette.surface);
            }
            style
        } else {
            Style::default().fg(palette.muted)
        };
        spans.push(Span::styled(label, style));
        targets.push((offset, width, TabAction::Mode(mode)));
        offset += width;
    }
    if active.is_some() {
        spans.push(Span::raw(" "));
        offset += 1;
        let close = " × ";
        let width = close.width() as u16;
        spans.push(Span::styled(close, Style::default().fg(palette.muted)));
        targets.push((offset, width, TabAction::Close));
        offset += width;
    }
    debug_assert_eq!(offset, inner.width);
    let base = if panel.docked() && palette.shows_bands() {
        palette.base().bg(palette.surface)
    } else {
        palette.base()
    };
    frame.render_widget(Paragraph::new(Line::from(spans)).style(base), inner);
    targets
        .into_iter()
        .map(|(offset, width, action)| Tab {
            area: Rect {
                x: inner.x + offset,
                width,
                ..inner
            },
            action,
        })
        .filter(|tab| !tab.area.is_empty())
        .collect()
}
