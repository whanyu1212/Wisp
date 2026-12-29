//! A single line for a run of completed work in Low verbosity.

use super::{
    ActionKind, SourceAffinity, ToolStatus, Transcript, TranscriptEntryId, TranscriptSpan,
    TranscriptSpanStyle,
};
use crate::markdown::InlineStyle;
use crate::tool_cards::ToolCardSnapshot;
use std::collections::HashSet;
use std::path::PathBuf;
use unicode_width::UnicodeWidthStr;

/// A call with no recoverable path still represents one target.
#[derive(Default)]
pub(super) struct Targets {
    paths: HashSet<PathBuf>,
    unknown: usize,
}

impl Targets {
    pub(super) fn record(&mut self, card: &ToolCardSnapshot) {
        if let Some(path) = card.referenced_path() {
            self.paths.insert(path);
        } else if !card.action_arguments.is_empty() {
            self.paths.insert(card.action_arguments.clone().into());
        } else {
            self.unknown += 1;
        }
    }

    pub(super) fn count(&self) -> usize {
        self.paths.len() + self.unknown
    }
}

#[derive(Debug, Default, Hash)]
pub(super) struct ActivityCounts {
    edits: usize,
    unconfirmed_write: bool,
    commands: usize,
    files: usize,
    searches: usize,
    started: usize,
    finished: usize,
    reads: usize,
    listings: usize,
    browser: usize,
    skills: usize,
    proposals: usize,
    mcp: usize,
    other: usize,
    missing: usize,
    empty: usize,
}

impl ActivityCounts {
    pub(super) fn collect(transcript: &Transcript, members: &[TranscriptEntryId]) -> Self {
        let mut counts = Self::default();
        let mut edits = Targets::default();
        let mut reads = Targets::default();
        for entry in members.iter().filter_map(|id| transcript.entry(*id)) {
            let Some(card) = entry.tool_card() else {
                // A process card already coalesces its polls.
                counts.finished += 1;
                continue;
            };
            if card.status == ToolStatus::Error && super::groups::routine_miss(card) {
                if card.name == "read" {
                    counts.missing += 1;
                } else {
                    counts.empty += 1;
                }
                continue;
            }
            match card.action_kind() {
                ActionKind::Edit | ActionKind::Create => edits.record(card),
                ActionKind::Write => {
                    counts.unconfirmed_write = true;
                    edits.record(card);
                }
                ActionKind::Read if card.name == "read" => reads.record(card),
                ActionKind::Read => counts.reads += 1,
                ActionKind::Start => counts.started += 1,
                ActionKind::Command
                | ActionKind::Build
                | ActionKind::Test
                | ActionKind::Check
                | ActionKind::Format => counts.commands += 1,
                ActionKind::Search => counts.searches += 1,
                ActionKind::List => counts.listings += 1,
                ActionKind::Browser => counts.browser += 1,
                ActionKind::Skill => counts.skills += 1,
                ActionKind::Proposal => counts.proposals += 1,
                ActionKind::Mcp => counts.mcp += 1,
                _ => counts.other += 1,
            }
        }
        counts.edits = edits.count();
        counts.files = reads.count();
        counts
    }

    /// Keep whole phrases, including the count of omitted items, within one row.
    pub(super) fn spans(&self, width: usize) -> Vec<TranscriptSpan> {
        // A write with no confirmed change must not claim a modification.
        let change = if self.unconfirmed_write {
            "Wrote "
        } else {
            "Edited "
        };
        let categories = [
            (self.edits, change, "file", "files"),
            (self.commands, "Ran ", "command", "commands"),
            (self.files, "Read ", "file", "files"),
            (self.searches, "", "search", "searches"),
            (self.finished, "Finished ", "shell", "shells"),
            (self.started, "Started ", "shell", "shells"),
            (self.reads, "", "read", "reads"),
            (self.listings, "", "listing", "listings"),
            (self.browser, "", "browser action", "browser actions"),
            (self.skills, "Loaded ", "skill", "skills"),
            (self.proposals, "", "proposal", "proposals"),
            (self.mcp, "", "MCP call", "MCP calls"),
            (self.other, "", "other tool", "other tools"),
            (self.missing, "", "missing file", "missing files"),
            (self.empty, "", "empty search", "empty searches"),
        ];
        let mut remaining: usize = categories.iter().map(|(count, ..)| count).sum();
        let mut line = ActivityLine::default();
        for (count, verb, one, many) in categories {
            if count == 0 {
                continue;
            }
            let separator = if line.columns == 0 {
                ""
            } else if one == "search" && self.files > 0 {
                ", "
            } else {
                " · "
            };
            let value = format!("{count} {}", if count == 1 { one } else { many });
            let rest = remaining - count;
            let reserve = if rest == 0 {
                0
            } else {
                format!(" · +{rest} more").width()
            };
            if line.columns + separator.width() + verb.len() + value.len() + reserve > width {
                let suffix = if line.columns == 0 {
                    format!("{remaining} items")
                } else {
                    format!(" · +{remaining} more")
                };
                line.push(
                    &crate::ui::clip_columns(&suffix, width.saturating_sub(line.columns)),
                    InlineStyle::Normal,
                );
                break;
            }
            line.push(&format!("{separator}{verb}"), InlineStyle::Normal);
            line.push(&value, InlineStyle::ToolArgument);
            remaining = rest;
        }
        line.spans
    }
}

#[derive(Default)]
struct ActivityLine {
    spans: Vec<TranscriptSpan>,
    columns: usize,
    bytes: usize,
}

impl ActivityLine {
    fn push(&mut self, text: &str, inline: InlineStyle) {
        if text.is_empty() {
            return;
        }
        self.spans.push(TranscriptSpan {
            text: text.to_owned(),
            style: TranscriptSpanStyle {
                inline,
                ..Default::default()
            },
            affinity: SourceAffinity {
                source_offset: self.bytes,
                source_end: self.bytes + text.len(),
                output_offset: 0,
            },
            link: None,
        });
        self.columns += text.width();
        self.bytes += text.len();
    }
}
