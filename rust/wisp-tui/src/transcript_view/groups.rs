//! The groups containing one card. A Low activity can contain runs of exploration;
//! the activity, exploration and first action can all share the same entry ID.

use super::{
    BrowseTarget, CardGroupKey, FoldState, RowAnchor, RowGutter, RowPosition, Verbosity,
    card_action_anchor, card_group_key, card_run_for, is_exploration,
};
use crate::tool_cards::{ToolCardSnapshot, ToolStatus};
use crate::transcript::{Transcript, TranscriptEntry, TranscriptEntryId};
use std::ops::Range;

pub(crate) struct CardGroups {
    members: Vec<TranscriptEntryId>,
    exploration: Option<Range<usize>>,
}

#[derive(Clone, Copy)]
pub(crate) struct CardGroup<'a> {
    pub(crate) members: &'a [TranscriptEntryId],
    pub(crate) target: BrowseTarget,
    pub(super) anchor: RowAnchor,
}

impl CardGroups {
    pub(crate) fn for_entry(
        transcript: &Transcript,
        id: TranscriptEntryId,
        fold: &FoldState,
    ) -> Option<Self> {
        let verbosity = fold.verbosity();
        let (_, members) = card_run_for(transcript, id, verbosity, fold.active_edit, Some(fold))?;
        let exploration = if verbosity == Verbosity::Low {
            exploration_range(transcript, &members, id)
        } else {
            None
        };
        Some(Self {
            members,
            exploration,
        })
    }

    pub(crate) fn outer(&self) -> CardGroup<'_> {
        CardGroup::outer(&self.members)
    }

    pub(crate) fn subgroup(&self) -> Option<CardGroup<'_>> {
        let members = &self.members[self.exploration.clone()?];
        let start = members[0];
        // Every entry starts at Header. Only a shared start needs a second header row.
        let position = if start == self.members[0] {
            RowPosition::Subgroup
        } else {
            RowPosition::Header
        };
        Some(CardGroup {
            members,
            target: BrowseTarget::Subgroup(start),
            anchor: RowAnchor {
                entry_id: start,
                position,
            },
        })
    }

    pub(crate) fn for_target(&self, target: BrowseTarget) -> Option<CardGroup<'_>> {
        match target {
            BrowseTarget::Group(_) => Some(self.outer()),
            BrowseTarget::Subgroup(_) => self.subgroup(),
            _ => None,
        }
    }

    pub(super) fn header(&self, anchor: RowAnchor) -> Option<CardGroup<'_>> {
        let outer = self.outer();
        if outer.anchor == anchor {
            Some(outer)
        } else {
            self.subgroup().filter(|group| group.anchor == anchor)
        }
    }

    pub(super) fn first_child(&self, group: CardGroup<'_>) -> RowAnchor {
        if group.target == self.outer().target
            && let Some(inner) = self.subgroup()
            && inner.anchor.entry_id == group.anchor.entry_id
        {
            return inner.anchor;
        }
        card_action_anchor(group.anchor.entry_id)
    }

    pub(super) fn collapsed(&self, fold: &FoldState) -> Option<RowAnchor> {
        let outer = self.outer();
        if !outer.is_open(fold) {
            return Some(outer.anchor);
        }
        self.subgroup()
            .filter(|inner| !inner.is_open(fold))
            .map(|inner| inner.anchor)
    }

    pub(super) fn gutter(&self, fold: &FoldState, anchor: RowAnchor) -> RowGutter {
        let outer = self.outer();
        if anchor == outer.anchor || !outer.is_open(fold) {
            return RowGutter::None;
        }
        if let Some(inner) = self.subgroup()
            && inner.anchor != anchor
            && inner.is_open(fold)
        {
            return if anchor == card_action_anchor(inner.anchor.entry_id) {
                RowGutter::NestedConnector
            } else {
                RowGutter::NestedIndent
            };
        }
        if anchor == self.first_child(outer) {
            RowGutter::Connector
        } else {
            RowGutter::Indent
        }
    }
}

/// Opening Activity exposes misses directly. Only successful exploration calls
/// can form a subgroup, and only when it would cover fewer rows than its parent.
fn exploration_range(
    transcript: &Transcript,
    members: &[TranscriptEntryId],
    id: TranscriptEntryId,
) -> Option<Range<usize>> {
    let explores = |id| {
        transcript.entry(id).is_some_and(|entry| {
            is_exploration(entry)
                && entry
                    .tool_card()
                    .is_some_and(|card| card.status == ToolStatus::Done)
        })
    };
    if !explores(id) {
        return None;
    }
    let index = members.iter().position(|member| *member == id)?;
    let mut start = index;
    while start > 0 && explores(members[start - 1]) {
        start -= 1;
    }
    let mut end = index + 1;
    while end < members.len() && explores(members[end]) {
        end += 1;
    }
    (end - start > 1 && end - start < members.len()).then_some(start..end)
}

/// Only the built-in read's missing-file result and a silent, simple search
/// exiting 1 are expected misses. An arbitrary exit 1 can be a real failure.
pub(super) fn routine_miss(card: &ToolCardSnapshot) -> bool {
    if card.status != ToolStatus::Error || !card.arguments_available {
        return false;
    }
    if card.name == "read" {
        // History retains the diagnostic but not the structured failure code.
        return match card.failure_code.as_deref() {
            Some(code) => code == "not_found",
            None => {
                card.retained_output
                    .text
                    .starts_with("File does not exist: ")
                    && card
                        .retained_output
                        .text
                        .ends_with("\nRecovery: Check the path with find or ls, then retry.")
            }
        };
    }
    if card.empty_search() {
        return true;
    }
    let Some(command) = card.foreground_command() else {
        return false;
    };
    card.exit_code == Some(1)
        && card.failure_code.is_none()
        && !card.backend_truncated
        && card.retained_output.dropped_bytes == 0
        && matches!(
            card.retained_output.text.as_str(),
            "Command exited with code 1"
                | "Command exited with code 1\n[Standalone rg or grep normally exits 1 for no matches. Check the pattern and scope.]"
        )
        && (command.starts_with("rg ") || command.starts_with("grep "))
        && command
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || " ./_-".contains(ch))
}

pub(super) fn failed_command(card: &ToolCardSnapshot) -> bool {
    card.status == ToolStatus::Error
        && card.failure_code.is_none()
        && card.exit_code.is_some_and(|code| code != 0)
        && card.foreground_command().is_some()
}

pub(super) fn retry_follows(previous: &TranscriptEntry, next: &TranscriptEntry) -> bool {
    let (Some(first), Some(second)) = (previous.tool_card(), next.tool_card()) else {
        return false;
    };
    previous.run_summary().is_none()
        && previous.moved_to().is_none()
        && failed_command(first)
        && !routine_miss(first)
        && (failed_command(second) && !routine_miss(second)
            || second.status == ToolStatus::Done
                && second.exit_code == Some(0)
                && !second.masked_exit())
        && (second.repeats_command(first)
            || (second.immediately_follows(first)
                && first.is_check_finding()
                && second.supersedes_check(first)))
}

impl<'a> CardGroup<'a> {
    pub(super) fn outer(members: &'a [TranscriptEntryId]) -> Self {
        let start = members[0];
        Self {
            members,
            target: BrowseTarget::Group(start),
            anchor: RowAnchor {
                entry_id: start,
                position: RowPosition::Header,
            },
        }
    }

    pub(super) fn kind(
        &self,
        transcript: &Transcript,
        fold: &FoldState,
        entry: &TranscriptEntry,
        verbosity: Verbosity,
    ) -> Option<CardGroupKey> {
        match self.target {
            BrowseTarget::Subgroup(_) => Some(CardGroupKey::Explore),
            _ => card_group_key(transcript, Some(fold), entry, verbosity),
        }
    }

    fn key(&self, id: TranscriptEntryId) -> BrowseTarget {
        match self.target {
            BrowseTarget::Subgroup(_) => BrowseTarget::Subgroup(id),
            _ => BrowseTarget::Group(id),
        }
    }

    pub(crate) fn is_open(&self, fold: &FoldState) -> bool {
        // An earlier call can finish late and move the start. Recognize the previous
        // start anywhere in the run, without sharing its override with the other level.
        let overridden = self
            .members
            .iter()
            .any(|id| fold.group_overrides.contains(&self.key(*id)));
        (fold.verbosity == Verbosity::High) != overridden
    }

    pub(crate) fn set_open(&self, fold: &mut FoldState, open: bool) {
        if self.is_open(fold) == open {
            return;
        }
        if open == (fold.verbosity == Verbosity::High) {
            for id in self.members {
                fold.group_overrides.remove(&self.key(*id));
            }
        } else {
            fold.group_overrides.insert(self.target);
        }
        fold.bump();
    }
}

impl FoldState {
    pub(crate) fn reveal_groups(&mut self, transcript: &Transcript, id: TranscriptEntryId) {
        if let Some(groups) = CardGroups::for_entry(transcript, id, self) {
            groups.outer().set_open(self, true);
            if let Some(inner) = groups.subgroup() {
                inner.set_open(self, true);
            }
        }
    }
}
