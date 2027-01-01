//! The visual identity and outcome of an action, independent of its displayed verb.

use crate::tool_cards::{ActionKind, ToolCardSnapshot, ToolStatus};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum ActionFamily {
    Summary,
    Exploration,
    Change,
    Execution,
    Verification,
    External,
    Coordination,
    Other,
}

impl From<ActionKind> for ActionFamily {
    fn from(kind: ActionKind) -> Self {
        use ActionKind::*;
        match kind {
            Read | Search | List => Self::Exploration,
            Create | Edit | Write => Self::Change,
            Command | Build | Format | Start | Script => Self::Execution,
            Test | Check => Self::Verification,
            Browser | Mcp => Self::External,
            Skill | Proposal | Delegation => Self::Coordination,
            Other => Self::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum ActionMark {
    Done,
    Verified,
    Running,
    Approval,
    CheckFailed,
    CheckSuperseded,
    Failed,
    Denied,
    Cancelled,
}

impl From<ToolStatus> for ActionMark {
    fn from(status: ToolStatus) -> Self {
        match status {
            ToolStatus::Done => Self::Done,
            ToolStatus::Requested | ToolStatus::Running => Self::Running,
            ToolStatus::AwaitingApproval => Self::Approval,
            ToolStatus::Error => Self::Failed,
            ToolStatus::Denied => Self::Denied,
            ToolStatus::Cancelled => Self::Cancelled,
        }
    }
}

impl ActionMark {
    pub(super) fn for_card(card: &ToolCardSnapshot) -> Self {
        if card.empty_search() {
            return Self::Done;
        }
        // A successful tool result alone needn't contain an observed command exit.
        if card.check_outcome() == Some(crate::transcript::CheckOutcome::Passed)
            && ActionFamily::from(card.action_kind()) == ActionFamily::Verification
        {
            Self::Verified
        } else if card.is_check_finding() {
            Self::CheckFailed
        } else {
            card.status.into()
        }
    }

    /// One terminal column and a space. Active runs animate the running dot.
    pub(crate) fn marker(self) -> &'static str {
        match self {
            Self::Done => "• ",
            Self::Verified => "✓ ",
            Self::Running => "● ",
            Self::Approval => "? ",
            Self::CheckFailed | Self::CheckSuperseded => "◦ ",
            Self::Failed => "✗ ",
            Self::Denied | Self::Cancelled => "⊘ ",
        }
    }

    /// Rank competing outcomes in exploration and completed MCP groups.
    pub(super) fn priority(self) -> u8 {
        match self {
            Self::Failed => 7,
            Self::Approval => 6,
            Self::CheckFailed => 5,
            Self::Running => 4,
            Self::Denied => 3,
            Self::Cancelled => 2,
            Self::Done | Self::CheckSuperseded => 1,
            Self::Verified => 0,
        }
    }
}
