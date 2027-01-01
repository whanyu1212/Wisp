//! A completed turn adds one disclosure before its activity. The ordinary row
//! cache still owns every child, including the first card's own group header.

use super::{
    ActionFamily, ActionKind, ActionMark, ActivityCounts, BrowseTarget, CachedRow, FoldState,
    RowAnchor, RowGutter, RowPosition, ToolStatus, Transcript, TranscriptEntry, TranscriptEntryId,
    TranscriptEntryState, TranscriptRole, TranscriptRow, TranscriptRowCache, TranscriptRowKind,
    TranscriptRowTone, Verbosity, approval_note, groups, is_shown_for, shown_after_for,
    shown_before_for,
};
use crate::transcript::CheckOutcome;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use unicode_width::UnicodeWidthStr;

#[derive(Debug)]
pub(super) struct Turn {
    prompt: TranscriptEntryId,
    first: TranscriptEntryId,
    answer: TranscriptEntryId,
    counts: ActivityCounts,
    reruns: usize,
}

fn successful_reruns(
    transcript: &Transcript,
    answer: TranscriptEntryId,
) -> Option<(usize, HashSet<TranscriptEntryId>)> {
    // Only the verification model can establish that a later, non-overlapping
    // attempt resolved a failure. Never infer success from the final prose.
    let checks = transcript.checks_through(answer);
    let mut recovered = HashSet::new();
    let mut reruns = 0;
    for check in checks.checks {
        if check.outcome != CheckOutcome::Passed {
            return None;
        }
        if check.attempts.len() > 1 {
            reruns += 1;
            for attempt in check.attempts {
                if attempt.outcome == CheckOutcome::Failed {
                    recovered.insert(attempt.entry);
                }
            }
        }
    }

    Some((reruns, recovered))
}

fn routine_card(entry: &TranscriptEntry, recovered: &HashSet<TranscriptEntryId>) -> bool {
    let Some(card) = entry.tool_card() else {
        return false;
    };
    // A successful launch does not tell us whether its process finished.
    !card.user_shell
        && card.script.is_none()
        && card.process_id.is_none()
        && card.action_kind() != ActionKind::Start
        && approval_note(card).is_none()
        && (card.status == ToolStatus::Done
            || groups::routine_miss(card)
            || recovered.contains(&entry.id))
}

impl Turn {
    fn project(transcript: &Transcript, prompt_index: usize) -> Option<Self> {
        let (prompt, rest) = transcript.entries()[prompt_index..].split_first()?;
        if prompt.is_injected_in_run() || prompt.moved_to().is_some() {
            return None;
        }
        let end = rest
            .iter()
            .position(|entry| entry.role == TranscriptRole::User)
            .unwrap_or(rest.len());
        let (answer, activity) = rest[..end].split_last()?;
        if answer.run_totals()?.outcome != "completed"
            || !answer.has_complete_reply_text()
            || answer.called_tools()
        {
            return None;
        }

        let (reruns, recovered) = successful_reruns(transcript, answer.id)?;
        let mut cards = Vec::new();
        let mut has_progress = false;

        for entry in activity {
            if entry.run_summary().is_some()
                || entry.moved_to().is_some()
                || entry.state != TranscriptEntryState::Complete
            {
                return None;
            }
            if entry.role == TranscriptRole::Assistant {
                if !entry.called_tools() || entry.searches().iter().any(|search| search.failed) {
                    return None;
                }
                has_progress |= is_shown_for(entry, Verbosity::Low);
                continue;
            }
            if !routine_card(entry, &recovered) {
                return None;
            }
            cards.push(entry.id);
        }
        // A single run of routine cards already has its own disclosure.
        if cards.is_empty()
            || (!has_progress
                && (reruns == 0
                    || super::card_run_for(transcript, cards[0], Verbosity::Low, None, None)
                        .is_some_and(|(_, members)| members.len() == cards.len())))
        {
            return None;
        }
        Some(Self {
            prompt: prompt.id,
            first: shown_after_for(transcript, prompt.id, Verbosity::Low)?.id,
            answer: answer.id,
            counts: ActivityCounts::collect(transcript, &cards),
            reruns,
        })
    }

    pub(super) fn anchor(&self) -> RowAnchor {
        RowAnchor {
            entry_id: self.first,
            position: RowPosition::TurnActivity,
        }
    }

    pub(super) fn lead(&self) -> RowAnchor {
        RowAnchor {
            entry_id: self.prompt,
            position: RowPosition::UserLeadOut,
        }
    }

    fn row(&self, width: usize, fold: &FoldState, open: bool) -> TranscriptRow {
        let room = width.saturating_sub(2);
        let label = if self.reruns > 0 {
            format!("{} passed on rerun", self.reruns)
        } else {
            "Activity".into()
        };
        let mut row = TranscriptRow::plain(
            self.anchor(),
            TranscriptRole::Tool,
            TranscriptRowKind::CardGroup,
            crate::ui::clip_columns(&label, room),
            0,
        );
        row.tone = TranscriptRowTone::Action(ActionFamily::Summary, ActionMark::Done);
        row.gutter = RowGutter::Disclosure { expanded: open };
        if room >= label.width() + " · 100 items".width() {
            let gap = " · ";
            row.spans[0].text.push_str(gap);
            row.spans
                .extend(self.counts.spans(room - label.width() - gap.width()));
        }
        let hint = if open {
            fold.collapse_hint()
        } else {
            fold.expand_hint()
        };
        let used: usize = row.spans.iter().map(|span| span.text.width()).sum();
        if used + hint.width() <= room {
            row.fold_hint = hint;
        }
        row
    }
}

/// Look up only turns reached by the viewport. A late result, history splice or
/// run summary invalidates these decisions without discarding cached child rows.
#[derive(Default, Debug)]
pub(super) struct TurnCache {
    generation: u64,
    by_entry: HashMap<TranscriptEntryId, Option<Arc<Turn>>>,
    open: HashMap<TranscriptEntryId, bool>,
}

impl TurnCache {
    pub(super) fn retain_entries(&mut self, transcript: &Transcript) {
        self.by_entry.clear();
        self.open.retain(|id, _| transcript.entry(*id).is_some());
    }
}

impl TranscriptRowCache {
    pub(super) fn turn(
        &mut self,
        transcript: &Transcript,
        id: TranscriptEntryId,
    ) -> Option<Arc<Turn>> {
        if self.fold.verbosity() != Verbosity::Low {
            return None;
        }
        let cache = &mut self.turns;
        if cache.generation != transcript.generation() || cache.by_entry.len() >= 512 {
            cache.generation = transcript.generation();
            cache.by_entry.clear();
        }
        if let Some(turn) = cache.by_entry.get(&id) {
            return turn.clone();
        }
        let index = transcript.entry_index(id)?;
        let Some(start) = transcript.entries()[..=index]
            .iter()
            .rposition(|e| e.role == TranscriptRole::User)
        else {
            cache.by_entry.insert(id, None);
            return None;
        };
        let prompt = transcript.entries()[start].id;
        let turn = cache
            .by_entry
            .entry(prompt)
            .or_insert_with(|| Turn::project(transcript, start).map(Arc::new))
            .clone();
        cache.by_entry.insert(id, turn.clone());
        if let Some(turn) = &turn {
            // An explicit close takes precedence over the children's saved state.
            if !cache.open.contains_key(&turn.first)
                && let Some(end) = transcript.entry_index(turn.answer)
                && transcript.entries()[start + 1..end].iter().any(|entry| {
                    self.fold.expanded.contains(&entry.id)
                        || self
                            .fold
                            .group_overrides
                            .contains(&BrowseTarget::Group(entry.id))
                })
            {
                cache.open.insert(turn.first, true);
            }
            cache.by_entry.insert(turn.first, Some(turn.clone()));
            cache.by_entry.insert(turn.answer, Some(turn.clone()));
        }
        turn
    }

    pub(crate) fn turn_open(&self, first: TranscriptEntryId) -> bool {
        self.turns.open.get(&first).copied().unwrap_or(false)
    }

    pub(crate) fn set_turn_open(&mut self, first: TranscriptEntryId, open: bool) {
        self.turns.open.insert(first, open);
    }

    pub(crate) fn has_completed_turn(
        &mut self,
        transcript: &Transcript,
        prompt: TranscriptEntryId,
    ) -> bool {
        // Only the latest prompt can be pinned. Avoid rescanning a streaming turn.
        transcript
            .entries()
            .last()
            .is_some_and(|entry| entry.run_summary().is_some())
            && self.turn(transcript, prompt).is_some()
    }

    pub(crate) fn reveal_turn(&mut self, transcript: &Transcript, id: TranscriptEntryId) {
        if let Some(turn) = self.turn(transcript, id)
            && id != turn.prompt
            && id != turn.answer
        {
            self.set_turn_open(turn.first, true);
        }
    }

    pub(super) fn turn_row(
        &mut self,
        transcript: &Transcript,
        anchor: RowAnchor,
        width: usize,
    ) -> Option<CachedRow> {
        let turn = self.turn(transcript, anchor.entry_id)?;
        let (row, next) = if anchor == turn.lead() {
            (
                TranscriptRow::speaker(anchor, TranscriptRole::Assistant),
                turn.anchor(),
            )
        } else if anchor == turn.anchor() {
            let open = self.turn_open(turn.first);
            (
                turn.row(width, &self.fold, open),
                RowAnchor {
                    entry_id: if open { turn.first } else { turn.answer },
                    position: RowPosition::Header,
                },
            )
        } else {
            return None;
        };
        Some(CachedRow {
            row,
            next: Some(next),
            entry_revision: transcript.generation(),
            content_len: 0,
            markdown_presentation_identity: None,
            group_signature: None,
            check_context: super::CheckContext::Normal,
        })
    }

    pub(super) fn turn_predecessor(
        &mut self,
        transcript: &Transcript,
        entry: &TranscriptEntry,
        anchor: RowAnchor,
    ) -> Option<RowAnchor> {
        if anchor.position == RowPosition::TurnActivity {
            return Some(self.turn(transcript, entry.id)?.lead());
        }
        if entry.run_summary().is_none()
            && !shown_before_for(transcript, entry.id, Verbosity::Low)
                .is_some_and(|prior| prior.role == TranscriptRole::User)
        {
            return None;
        }
        let turn = self.turn(transcript, entry.id)?;
        let open = self.turn_open(turn.first);
        (entry.id == turn.first || (entry.id == turn.answer && !open)).then(|| turn.anchor())
    }

    pub(crate) fn turn_label(
        &self,
        transcript: &Transcript,
        first: TranscriptEntryId,
    ) -> Option<String> {
        let prompt = shown_before_for(transcript, first, Verbosity::Low)?;
        let turn = Turn::project(transcript, transcript.entry_index(prompt.id)?)?;
        Some(turn.row(usize::MAX, &self.fold, false).plain_text())
    }
}
