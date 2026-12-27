//! The groups containing one card. A Low activity can contain runs of exploration;
//! the activity, exploration and first action can all share the same entry ID.

use super::{
    BrowseTarget, CardGroupKey, FoldState, RowAnchor, RowGutter, RowPosition, Verbosity,
    card_action_anchor, card_group_key, card_run_for, is_exploration,
};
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
        verbosity: Verbosity,
    ) -> Option<Self> {
        let (_, members) = card_run_for(transcript, id, verbosity)?;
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

/// Limit the inner run to the parent's successful calls. A pure exploration activity
/// opens directly onto its calls, without a second fold over the exact same members.
fn exploration_range(
    transcript: &Transcript,
    members: &[TranscriptEntryId],
    id: TranscriptEntryId,
) -> Option<Range<usize>> {
    let explores = |id| transcript.entry(id).is_some_and(is_exploration);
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
        entry: &TranscriptEntry,
        verbosity: Verbosity,
    ) -> Option<CardGroupKey> {
        match self.target {
            BrowseTarget::Subgroup(_) => Some(CardGroupKey::Explore),
            _ => card_group_key(entry, verbosity),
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
        if let Some(groups) = CardGroups::for_entry(transcript, id, self.verbosity) {
            groups.outer().set_open(self, true);
            if let Some(inner) = groups.subgroup() {
                inner.set_open(self, true);
            }
        }
    }
}
