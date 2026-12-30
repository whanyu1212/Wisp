//! Turn-local verification derived from retained tool and process cards.
use super::{Transcript, TranscriptEntry, TranscriptEntryId, TranscriptRole};
use crate::tool_cards::{ProcessDisplayState, ToolCardSnapshot, identity_for_display};
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CheckOutcome {
    Running,
    Passed,
    Failed,
    Cancelled,
    Inconclusive,
}

#[derive(Debug)]
pub struct CheckAttempt<'a> {
    pub entry: TranscriptEntryId,
    pub card: &'a ToolCardSnapshot,
    pub outcome: CheckOutcome,
    /// A separate background card may hold the command's output.
    pub process: Option<TranscriptEntryId>,
    pub duration_ms: Option<u64>,
}

#[derive(Debug)]
pub struct Check<'a> {
    pub attempts: Vec<CheckAttempt<'a>>,
    /// A pending, cancelled or inconclusive retry leaves the failure outstanding.
    pub outcome: CheckOutcome,
}

#[derive(Default, Debug)]
pub struct TurnChecks<'a> {
    pub checks: Vec<Check<'a>>,
}

impl TurnChecks<'_> {
    pub fn passed(&self) -> usize {
        self.checks
            .iter()
            .filter(|check| check.outcome == CheckOutcome::Passed)
            .count()
    }
}

impl Transcript {
    /// Use the same prompt boundary as the file totals. Only count launches
    /// through this row, even when their background results arrive later.
    pub fn checks_through(&self, end: TranscriptEntryId) -> TurnChecks<'_> {
        let Some(index) = self.entry_index(end) else {
            return TurnChecks::default();
        };
        let entries = &self.entries()[..=index];
        let start = entries
            .iter()
            .rposition(|entry| entry.role == TranscriptRole::User)
            .map_or(0, |i| i + 1);
        let turn = &entries[start..];
        let mut report = TurnChecks::default();
        let mut failures = HashMap::new();
        for entry in turn {
            let Some(card) = entry.tool_card() else {
                continue;
            };
            let Some(outcome) = card.check_outcome() else {
                continue;
            };
            let mut attempt = CheckAttempt {
                entry: entry.id,
                card,
                outcome,
                process: None,
                duration_ms: card.duration_ms.map(u64::from),
            };
            if let Some(id) = card.process_id.as_deref() {
                self.resolve_background_check(entry, id, &mut attempt);
            }

            // A directory-less historical label, clipped argument or concurrent
            // invocation cannot prove that the failed check was rerun.
            let key = card
                .foreground_command()
                .zip(card.display_base.as_deref())
                .filter(|(_, base)| !base.is_empty())
                .map(|(command, base)| (base, command, card.action_arguments.as_str()));
            // An overlapping success must leave the failure available for a
            // later attempt that really did start after the failure.
            let prior = key
                .filter(|key| {
                    failures
                        .get(key)
                        .is_some_and(|&(_, next)| next <= card.call_sequence)
                })
                .and_then(|key| failures.remove(&key));
            let index = prior.map_or(report.checks.len(), |(index, _)| index);
            if index == report.checks.len() {
                report.checks.push(Check {
                    attempts: Vec::new(),
                    outcome: attempt.outcome,
                });
            }
            let check = &mut report.checks[index];
            if attempt.outcome == CheckOutcome::Passed {
                check.outcome = CheckOutcome::Passed;
            }
            if check.outcome == CheckOutcome::Failed
                && let Some(key) = key
                && let Some(next) = card.finished_before
            {
                failures.insert(key, (index, next));
            }
            check.attempts.push(attempt);
        }
        report
    }

    fn resolve_background_check(
        &self,
        launch: &TranscriptEntry,
        id: &str,
        attempt: &mut CheckAttempt<'_>,
    ) {
        use ProcessDisplayState as State;
        if attempt.outcome != CheckOutcome::Running {
            return;
        }
        if launch.history_group.is_some() {
            attempt.outcome = CheckOutcome::Inconclusive;
        }
        let Some(row) = self.check_process(launch, attempt.card, id) else {
            return;
        };
        let Some(process) = row.process_card() else {
            return;
        };
        attempt.process = Some(row.id);
        attempt.duration_ms = process.elapsed_ms;
        attempt.outcome = match process.display_state {
            State::Completed | State::Failed
                if process.shell_note.is_some() && process.shell_note != Some("verification") =>
            {
                CheckOutcome::Inconclusive
            }
            State::Completed if process.exit_code == Some(0) => CheckOutcome::Passed,
            State::Completed if process.exit_code.is_some() => CheckOutcome::Failed,
            State::Failed => CheckOutcome::Failed,
            State::Cancelled => CheckOutcome::Cancelled,
            State::Running | State::Polling | State::Cancelling => CheckOutcome::Running,
            _ => CheckOutcome::Inconclusive,
        };
    }

    fn check_process(
        &self,
        launch: &TranscriptEntry,
        card: &ToolCardSnapshot,
        id: &str,
    ) -> Option<&TranscriptEntry> {
        let raw = identity_for_display(id);
        let start = self.entry_index(launch.id)? + 1;
        // The bounded process index may have evicted an older, retained result.
        // Only rows after this launch can supply its exit.
        let matches = |entry: &&TranscriptEntry| {
            entry.process_card().is_some_and(|process| {
                if process.process_id != id && process.process_id != raw {
                    return false;
                }
                match process.launch_sequence {
                    Some(sequence) => {
                        sequence == card.call_sequence
                            && process.launch_kind == Some(card.activity_kind())
                    }
                    // A live exit may race ahead of the launch acknowledgement.
                    // Its id is now known, but the process had no launch at creation.
                    None => {
                        launch.history_group.is_none()
                            && entry.history_group.is_none()
                            && process.display_state.terminal()
                            && process.process_id == raw
                            && !self.entries().iter().any(|other| {
                                other.id != launch.id
                                    && other
                                        .tool_card()
                                        .and_then(|tool| tool.process_id.as_deref())
                                        == Some(id)
                            })
                    }
                }
            })
        };
        self.process_entries
            .get(id)
            .or_else(|| self.process_entries.get(raw))
            .and_then(|entry| self.entry(*entry))
            .filter(|row| self.entry_index(row.id).is_some_and(|index| index >= start))
            .filter(matches)
            .or_else(|| self.entries()[start..].iter().find(matches))
    }
}
