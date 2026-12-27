//! The order of these choices determines both the displayed digits and their actions.

use crate::reducer::{PendingApproval, UiAction};
use wisp_protocol::commands::ApprovalScope;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Choice {
    Once,
    Confirm,
    ToolSession,
    SavePrefix,
    Deny,
}

pub(super) type Choices = &'static [Choice];

pub(super) fn choices(pending: &PendingApproval) -> Choices {
    use Choice::*;
    if !pending.grants_allowed {
        &[Confirm, Deny]
    } else if pending.name != "bash" {
        &[Once, ToolSession, Deny]
    } else if pending.command_prefix.is_some() {
        &[Once, SavePrefix, Deny]
    } else {
        &[Once, Deny]
    }
}

pub(super) fn digit(index: usize) -> &'static str {
    ["1", "2", "3"][index]
}

/// Keep the dock and scrollable help tied to the same request, even when the
/// project's permission snapshot refreshes while a decision is pending.
pub(super) fn explanation(pending: &PendingApproval) -> Vec<String> {
    let mut lines = Vec::new();
    if pending.name == "bash"
        && let Some(cwd) = pending
            .arguments
            .get("cwd")
            .and_then(|value| value.as_str())
    {
        // Quote whitespace and literal backslashes before terminal sanitization:
        // a tab, spaces and the two characters `\t` can name different folders.
        let path = if cwd.contains(['"', '\\']) || cwd.chars().any(char::is_whitespace) {
            format!("{cwd:?}")
        } else {
            cwd.to_owned()
        };
        lines.push(format!("cwd: {}", crate::ui::sanitize_for_terminal(&path)));
    }
    if let Some(reason) = &pending.prompt_reason {
        lines.push(crate::ui::sanitize_for_terminal(reason).replace('\n', " "));
    }
    lines
}

impl Choice {
    pub fn shortcut(self) -> (char, &'static str) {
        match self {
            Self::Once => ('y', "once"),
            Self::Confirm => ('y', "confirm"),
            Self::ToolSession => ('t', "tool for session"),
            Self::SavePrefix => ('p', "save prefix"),
            Self::Deny => ('n', "deny"),
        }
    }

    pub fn decision(self, pending: &PendingApproval) -> UiAction {
        let scope = match self {
            Self::Once | Self::Confirm => Some(ApprovalScope::Once),
            Self::ToolSession => Some(ApprovalScope::ToolSession),
            Self::SavePrefix => Some(ApprovalScope::CommandPrefixProject),
            Self::Deny => None,
        };
        UiAction::ApprovalDecision {
            call_id: pending.call_id.clone(),
            approved: scope.is_some(),
            reason: None,
            scope,
        }
    }
}

pub(super) fn lookup(choices: Choices, key: char) -> Option<Choice> {
    choices.iter().enumerate().find_map(|(index, &choice)| {
        let (alias, _) = choice.shortcut();
        (digit(index).starts_with(key) || key.eq_ignore_ascii_case(&alias)).then_some(choice)
    })
}

pub(super) const KEY_HINT: &str = "Press Ctrl+G for approval keys or Esc to deny.";

pub(super) fn shortcuts(choices: Choices, prefix_visible: bool) -> String {
    use std::fmt::Write;
    let mut text = String::new();
    for (index, &choice) in choices.iter().enumerate() {
        if index > 0 {
            text.push_str(", ");
        }
        if choice == Choice::SavePrefix && !prefix_visible {
            text.push_str("widen to save prefix");
        } else {
            let (alias, label) = choice.shortcut();
            write!(text, "{}/{alias} {label}", digit(index)).unwrap();
        }
    }
    text
}
