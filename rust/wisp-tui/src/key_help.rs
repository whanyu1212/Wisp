//! Read-only contextual help layered over, without closing, the focused workflow.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Frame, layout::Rect, text::Line, widgets::Paragraph};

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::{
    OverlayKind, RenderedDecisionContext,
    commands::Help,
    dialog::{self, Dialog, Hint},
    keybindings::Bindings,
    theme::Palette,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Owner {
    Composer,
    Browse,
    Rewind,
    Shortcuts,
    Files,
    Completion,
    Overlay(OverlayKind),
    Decision(RenderedDecisionContext),
}

pub(crate) struct KeyHelp {
    pub owner: Owner,
    pub scroll: Help,
    update_guidance: bool,
    notices: Vec<String>,
    showing_notices: bool,
    pub rendered_rows: usize,
}

impl KeyHelp {
    pub fn new(owner: Owner) -> Self {
        Self {
            owner,
            scroll: Help::default(),
            update_guidance: false,
            notices: Vec::new(),
            showing_notices: false,
            rendered_rows: 0,
        }
    }

    /// Freeze the list while reading so a new notice cannot move the scroll position.
    pub fn with_notices(mut self, notices: &std::collections::VecDeque<String>) -> Self {
        if self.owner == Owner::Composer {
            self.notices.extend(notices.iter().cloned());
        }
        self
    }

    pub fn navigate(&mut self, key: KeyEvent) {
        if !self.notices.is_empty() && key.code == KeyCode::Char('h') && key.modifiers.is_empty() {
            self.showing_notices = !self.showing_notices;
            self.scroll.offset = 0;
        } else {
            self.scroll.scroll(key.code, self.rendered_rows);
        }
    }

    pub fn updates(owner: Owner) -> Self {
        Self {
            update_guidance: true,
            ..Self::new(owner)
        }
    }

    /// The reference can replace the panel while the composer or panel owns focus.
    /// Other dialogs keep their contextual help and their original focus.
    pub(crate) fn offers_shortcuts(&self) -> bool {
        !self.update_guidance
            && !self.showing_notices
            && matches!(
                self.owner,
                Owner::Composer | Owner::Overlay(OverlayKind::SidePanel) | Owner::Shortcuts
            )
    }

    pub fn rows(&self, bindings: &Bindings, prefix_visible: bool) -> Vec<Line<'static>> {
        if self.showing_notices {
            return self
                .notices
                .iter()
                .map(|text| Line::raw(format!("• {text}")))
                .collect();
        }
        if self.update_guidance {
            return [
                "External update only; this command preserves your draft and runs no update.",
                "1. Finish your work and quit Wisp.",
                "2. Run `wisp update --check` in your shell to check availability.",
                "3. Eligible uv tool installations can run `wisp update` to install.",
                "4. Source installations: follow the development guide's update/build steps.",
                "5. Rebuild or select a Rust TUI binary matching the updated Python version before relaunching.",
                "The Rust TUI never installs updates or restarts itself. Binary distribution and rollback remain separate work.",
                "Up/Down/Page/Home/End scroll. Ctrl+G / Esc closes; Ctrl+C retains cancellation behavior.",
            ].into_iter().map(Line::raw).collect();
        }
        let mut rows = vec![Line::raw(
            "Ctrl+G / Esc closes help; Ctrl+C retains cancellation behavior.",
        )];
        let fixed: &[&str] = match &self.owner {
            Owner::Decision(RenderedDecisionContext::Approval(_, choices)) => {
                rows.push(Line::raw(format!(
                    "Approval: {}; or ↑↓ then Enter.",
                    crate::approval::shortcuts(choices, prefix_visible)
                )));
                rows.push(Line::raw(
                    "f opens denial feedback. Enter denies and sends the reason; Esc goes back.",
                ));
                if !choices.contains(&crate::approval::Choice::Confirm) {
                    rows.push(Line::raw("i inspects the request. Scroll with ↑↓ or PgUp/PgDn; Esc returns to approval."));
                }
                if choices.contains(&crate::approval::Choice::SavePrefix) {
                    rows.push(Line::raw(
                        "A saved prefix covers simple commands with other arguments in this project.",
                    ));
                    rows.push(Line::raw(
                        "Matches run outside the sandbox even in Ask. Revoke in /permissions.",
                    ));
                } else if choices.contains(&crate::approval::Choice::ToolSession) {
                    rows.push(Line::raw(
                        "A session grant covers all calls to this tool, including other arguments.",
                    ));
                }
                &[
                    "Positive decisions are disabled while this help covers the request.",
                    "n denies immediately; close help to read and approve the request.",
                ]
            }
            Owner::Decision(RenderedDecisionContext::Trust(_)) => &[
                "Project trust: y trusts, n denies, or ↑↓ then Enter. Close help before trusting.",
                "n denies immediately; Ctrl+C cancels the waiting operation.",
            ],
            Owner::Files => &[
                "Files: Up/Down select, Enter inserts, Tab switches fuzzy/tree.",
                "Tree: Left/Right navigate folders. Esc dismisses; modified submit keeps its meaning.",
            ],
            Owner::Completion => &[
                "Completion: Up/Down select, Tab or submit fills a partial command.",
                "Enter activates an exact command; Escape dismisses suggestions.",
            ],
            Owner::Browse => &[
                "Browse: Tab/Shift+Tab or ↑↓/jk select messages, code blocks, and cards; y copies.",
                "Right expands, Left collapses, Enter opens retained detail, s attaches ! shell output. Esc returns to the prompt.",
            ],
            Owner::Overlay(OverlayKind::GitDiff) => &[
                "Diff: Tab switches focus, Enter expands/opens, [] hunks across files, a turn/all filter, <> step turns.",
                "s split, c context, r refresh, Esc closes. Enter on a ◆ file jumps to its edit card.",
            ],
            Owner::Overlay(OverlayKind::Connection) => &[
                "Connections: Up/Down select, Enter starts/submits, d disconnects, r refreshes.",
                "API-key input is masked. Escape closes/cancels the connection workflow.",
            ],
            Owner::Overlay(OverlayKind::Model) => &[
                "Models: Up/Down/Page/Home/End select; Left/Right choose effort.",
                "Enter applies, r refreshes, Esc/Ctrl+C closes.",
            ],
            Owner::Overlay(OverlayKind::Theme) => &[
                "Themes: Up/Down browse families. Left previews light, Right previews dark.",
                "Page Up/Down skips five families. Home/End jumps to the first or last family.",
                "Enter applies. Esc or Ctrl+C cancels. The theme toggle is ignored during preview.",
            ],
            Owner::Overlay(OverlayKind::Logo) => &[
                "Startup logos: Up/Down/Page/Home/End preview; Enter applies.",
                "Esc/Ctrl+C restores the committed logo choice.",
            ],
            Owner::Overlay(OverlayKind::TranscriptFind) => {
                &["Find: type a phrase, Up/Down select a match, Enter jumps, Esc closes."]
            }
            Owner::Overlay(OverlayKind::PromptHistory) => &[
                "History: type to search; Up/Down/Page/Home/End select.",
                "Enter restores without submitting; Esc/Ctrl+C closes.",
            ],
            Owner::Shortcuts => &[
                "Keyboard shortcuts: / filters by action or key. Enter toggles the selected group.",
                "Esc clears the filter, then closes the reference. With the reference docked, Ctrl+C or a click in the composer returns to your draft and leaves the reference visible.",
            ],
            Owner::Rewind => &[
                "Up/Down select a prompt. PgDn at the last row loads older prompts.",
                "Enter forks before the prompt and opens it for editing. Files keep their current contents.",
                "Esc closes the picker.",
            ],
            Owner::Overlay(OverlayKind::SessionTree) => &[
                "Tree: Up/Down/Page/Home/End select; Enter navigates; f forks; Esc closes.",
                "Ctrl+C retains normal cancellation/exit behavior.",
            ],
            Owner::Overlay(OverlayKind::Session) => &[
                "Sessions: type/paste to search names or IDs; Ctrl+U clears the query.",
                "Up/Down/Page/Home/End select; Ctrl+Left/Right changes page.",
                "Ctrl+R refreshes from the first page; Ctrl+Y retries the current page.",
                "Enter resumes or shares the painted choice as shown. Esc closes.",
            ],
            Owner::Overlay(OverlayKind::Discovery) => &[
                "Skills/MCP: arrows and Page/Home/End navigate; r refreshes.",
                "Enter inserts a selected skill without submitting. Esc/Ctrl+C closes.",
            ],
            Owner::Overlay(OverlayKind::Queue) => &[
                "Queues: Up/Down/Home/End select; Enter activates; Esc closes.",
                "Clear requires confirmation. Queue changes invalidate old choices.",
                "Retained queues are read-only; mutations require an active run.",
            ],
            Owner::Overlay(OverlayKind::Context | OverlayKind::Help) => {
                &["Up/Down/Page/Home/End scroll; r refreshes; Esc/Ctrl+C closes."]
            }
            Owner::Overlay(OverlayKind::SidePanel) => &[
                "Side panel: Session (status, context, turns), Files (repo tree & preview), and Shortcuts.",
                "Press [ or ] to switch tabs; Tab/Shift+Tab move sections; Up/Down/Home/End select.",
                "In Files: click or Enter previews, e opens your editor, / filters, @ attaches path to prompt.",
                "Files: d opens /diff, f expands/restores, r refreshes.",
                "In Session: f/t open turn waterfall (< > turns, ←/→ fold, Enter inspects); Enter opens /queue, /diff, or /mcp.",
                "Ctrl+P or Esc closes it; on a wide terminal it stays docked beside the transcript.",
            ],
            Owner::Overlay(OverlayKind::Detail) => &[
                "Details: arrows/Page/Home/End scroll; Esc returns to card browse.",
                "Diff review: [ / ] previous/next hunk; Tab / Shift+Tab next/previous retained edit.",
                "s toggles side-by-side (wide terminals); c shows/hides retained context.",
                "Review compares one tool edit's before/after, not the working tree against HEAD.",
                "Ctrl+C retains normal cancellation/exit behavior.",
            ],
            Owner::Composer => &[
                "Editor: arrows move; Home/End or Ctrl+A/E move to line edges.",
                "Selection: Shift+arrows/Home/End; Ctrl+Shift+Home/End extends to document edges; Alt+A selects all.",
                "Words: Ctrl/Alt+Left/Right or Alt+B/F move; add Shift to extend selection.",
                "Delete: Ctrl+W / Alt+Backspace backward word, Alt+D / Ctrl+Delete forward word, Ctrl+U/K to line edges.",
                "Undo: Ctrl+Z. Redo: Ctrl+Y or Ctrl+Shift+Z.",
                "Clipboard: Ctrl+C/X/V copy, cut, or paste; Ctrl+Insert, Shift+Insert, and Shift+Delete are alternatives.",
                "Images: Ctrl+V attaches a clipboard image; pasting or dropping an image file attaches it; Backspace on an empty draft removes the last one.",
                "Shell: !<command> runs locally without sending to the model; Alt+S attaches its output to your next prompt.",
                "Typing, paste, Tab, newline and deletion replace selected text. Plain arrows collapse selection.",
                "Large-paste markers expand on first cursor/edit interaction; an explicit selection replaces its raw text.",
                "Press Esc twice in an empty, idle composer to rewind to an earlier prompt.",
                "Esc cancels active work; Ctrl+C cancels or exits when no composer text is selected.",
            ],
        };
        rows.extend(fixed.iter().map(|text| Line::raw(*text)));
        if !matches!(self.owner, Owner::Decision(_)) {
            rows.push(Line::raw(
                "Application shortcuts (focused popup controls take precedence):",
            ));
            rows.extend(
                bindings
                    .help_entries()
                    .into_iter()
                    .map(|entry| Line::raw(format!("{} — {}", entry.label, entry.description))),
            );
        }
        rows
    }

    pub fn render(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        bindings: &Bindings,
        palette: Palette,
        connection: Option<&crate::ui::ConnectionInfo>,
        approval: Option<(&crate::reducer::PendingApproval, bool)>,
    ) -> dialog::Controls {
        crate::ui::clear_overlay(frame, area, palette);
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let mut hints = vec![
            Hint {
                label: "Esc",
                description: "close",
                key: key(KeyCode::Esc),
            },
            Hint {
                label: "↑",
                description: "up",
                key: key(KeyCode::Up),
            },
            Hint {
                label: "↓",
                description: "down",
                key: key(KeyCode::Down),
            },
        ];
        if self.offers_shortcuts() {
            hints.insert(
                1,
                Hint {
                    label: "k",
                    description: "shortcuts",
                    key: key(KeyCode::Char('k')),
                },
            );
        }
        if !self.notices.is_empty() {
            hints.insert(
                1,
                Hint {
                    label: "h",
                    description: if self.showing_notices {
                        "keys"
                    } else {
                        "notices"
                    },
                    key: key(KeyCode::Char('h')),
                },
            );
        }
        if area.width >= 56 {
            hints.extend([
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
            title: if self.update_guidance {
                "Update instructions"
            } else if self.showing_notices {
                "Recent notices"
            } else {
                "Keys"
            },
            tabs: &[],
            filter: None,
            hints: &hints,
        }
        .render(frame, area, palette);
        let inner = layout.body;
        if inner.width == 0 || inner.height == 0 {
            self.rendered_rows = 0;
            return layout.controls;
        }
        // Materialize visual rows so even a long configured alias list can be
        // scrolled a row at a time at the minimum supported terminal size.
        let mut rows = Vec::new();
        let mut lines = self.rows(bindings, approval.is_some_and(|(_, visible)| visible));
        if let Owner::Decision(RenderedDecisionContext::Approval(id, _)) = &self.owner
            && let Some((pending, _)) = approval
            && pending.call_id == *id
        {
            if pending.outside_sandbox {
                lines.push(Line::raw(
                    "Approving runs this command outside the sandbox.",
                ));
            }
            lines.extend(
                crate::approval::explanation(pending)
                    .into_iter()
                    .map(Line::raw),
            );
        }
        if !self.update_guidance && !self.showing_notices && matches!(self.owner, Owner::Composer) {
            if let Some(info) = connection {
                lines.push(Line::raw(format!("Backend {}", info.backend_version)));
            }
        }
        for line in lines {
            let source = line.to_string();
            let mut row = String::new();
            let mut columns = 0;
            for grapheme in source.graphemes(true) {
                let cells = grapheme.width();
                if columns + cells > usize::from(inner.width) && !row.is_empty() {
                    rows.push(Line::raw(std::mem::take(&mut row)));
                    columns = 0;
                }
                row.push_str(grapheme);
                columns += cells;
            }
            rows.push(Line::raw(row));
        }
        self.rendered_rows = rows.len();
        self.scroll.offset = self.scroll.offset.min(rows.len().saturating_sub(1));
        frame.render_widget(
            Paragraph::new(
                rows.into_iter()
                    .skip(self.scroll.offset)
                    .collect::<Vec<_>>(),
            ),
            inner,
        );
        layout.controls
    }
}
