//! The collapsed preview of an `edit` or `write` diff inside its transcript card.
//!
//! The retained detail rows follow unified-diff conventions (hunk headers, "no
//! newline" notes) and still back the Enter-details view unchanged. The card shows a
//! quieter projection of the same rows: hunk headers become `⋯` separators, a
//! trailing-newline change becomes one `⏎` row, changes get old/new line-number
//! gutters (fragment-relative for edits), and the words that differ between a deleted line and its replacement
//! are marked so a rewrap reads as a rewrap.

mod compact;

use std::ops::Range;

use similar::{ChangeTag, TextDiff};

use crate::tool_detail::{
    DETAIL_COLLAPSED_MAX_BYTES, DetailRow, DetailRowKind, ToolDetailPresentation,
};
use crate::transcript_view::TranscriptRowTone;

/// Lines longer than this keep their row band but get no word-level emphasis, which
/// bounds the per-pair diff cost.
const EMPHASIS_MAX_LINE_BYTES: usize = 512;
const HUNK_SEPARATOR: &str = "⋯";

/// Byte ranges of changed words within one line.
type WordRanges = Vec<Range<usize>>;

/// A diff card's preview text, with byte ranges for row tones and changed words.
pub(crate) struct DiffCardPreview {
    pub text: String,
    pub tones: Vec<(Range<usize>, TranscriptRowTone, Option<u64>)>,
    pub emphasis: Vec<Range<usize>>,
    pub syntax: Vec<crate::syntax::SyntaxToken>,
    pub gutters: Vec<Range<usize>>,
}

/// What opens the row that stands for a diff's hidden changes.
pub(crate) const MORE_MARKER: &str = "▸ ";

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Preview {
    /// Approval and manually opened Low cards keep their fixed source-line budget.
    Bounded {
        click_hints: bool,
    },
    Inline {
        /// Low shows at most three code rows from the active edit.
        brief: bool,
        width: usize,
        click_hints: bool,
    },
    Full,
}

pub(crate) fn preview(detail: &ToolDetailPresentation, mode: Preview) -> DiffCardPreview {
    let gutter = detail
        .rows
        .iter()
        .any(|row| row.old_line.is_some() || row.new_line.is_some());
    let card = card_rows(&detail.rows);
    let changes = detail.additions.saturating_add(detail.deletions);
    let rows = match mode {
        Preview::Full => card,
        Preview::Bounded { click_hints } => coherent_preview_rows(&card, changes, click_hints),
        Preview::Inline {
            width,
            click_hints,
            brief,
        } => compact::select(
            card,
            detail.additions,
            detail.deletions,
            gutter,
            width,
            click_hints,
            brief,
        ),
    };
    let emphasis = row_emphasis(&rows);
    let mut preview = DiffCardPreview {
        text: String::new(),
        tones: Vec::new(),
        emphasis: Vec::new(),
        syntax: Vec::new(),
        gutters: Vec::new(),
    };
    let language = crate::syntax::language_for_path(&detail.title);
    let mut old_by_row = vec![None; rows.len()];
    let mut new_by_row = vec![None; rows.len()];
    let mut old_lines = Vec::new();
    let mut new_lines = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        if matches!(row.kind, DetailRowKind::Context | DetailRowKind::Deletion) {
            old_by_row[index] = Some(old_lines.len());
            old_lines.push(row.text.as_str());
        }
        if matches!(row.kind, DetailRowKind::Context | DetailRowKind::Addition) {
            new_by_row[index] = Some(new_lines.len());
            new_lines.push(row.text.as_str());
        }
    }
    let old_syntax = crate::syntax::highlight_lines(&language, &old_lines);
    let new_syntax = crate::syntax::highlight_lines(&language, &new_lines);
    for (row_index, (row, emphasis)) in rows.iter().zip(emphasis).enumerate() {
        if !preview.text.is_empty() {
            preview.text.push('\n');
        }
        let start = preview.text.len();
        let (line, content_start) = format_row(row, gutter);
        preview.text.push_str(&line);
        let end = preview.text.len();
        let tone = match (mode, row.kind) {
            (Preview::Inline { .. }, DetailRowKind::Context | DetailRowKind::Hunk) => {
                TranscriptRowTone::Muted
            }
            (Preview::Inline { .. }, DetailRowKind::Omission) => TranscriptRowTone::DiffMore,
            _ => row_tone(row.kind),
        };
        if tone != TranscriptRowTone::Default && start < end {
            let source = (row.kind != DetailRowKind::Omission).then_some(row.key);
            preview.tones.push((start..end, tone, source));
        }
        let offset = start + content_start;
        if content_start > 0 {
            preview.gutters.push(start..offset);
        }
        let tokens = match row.kind {
            DetailRowKind::Deletion => old_syntax
                .as_ref()
                .and_then(|lines| old_by_row[row_index].and_then(|i| lines.get(i))),
            DetailRowKind::Context if tone == TranscriptRowTone::Muted => None,
            DetailRowKind::Addition | DetailRowKind::Context => new_syntax
                .as_ref()
                .and_then(|lines| new_by_row[row_index].and_then(|i| lines.get(i))),
            _ => None,
        };
        if let Some(tokens) = tokens {
            preview
                .syntax
                .extend(tokens.iter().cloned().map(|mut token| {
                    token.range = offset + token.range.start..offset + token.range.end;
                    token
                }));
        }

        preview.emphasis.extend(
            emphasis
                .into_iter()
                .map(|range| offset + range.start..offset + range.end),
        );
    }
    if detail.truncated {
        preview.push_line(
            "⋯ retained detail is incomplete",
            TranscriptRowTone::Warning,
        );
    }
    preview
}

/// Show up to three changed lines with nearby context. End at a hunk boundary
/// when possible; never splice a hidden tail onto the start of a function.
fn coherent_preview_rows(
    rows: &[DetailRow],
    total_changes: u64,
    click_opens_review: bool,
) -> Vec<DetailRow> {
    const MAX_CHANGED_LINES: usize = 3;
    // A hunk can contribute three context lines on each side.
    const MAX_ROWS: usize = MAX_CHANGED_LINES + 6;
    let mut bytes = 0usize;
    let mut changed_lines = 0;
    let limit = rows
        .iter()
        .take(MAX_ROWS)
        .take_while(|row| {
            if row.kind == DetailRowKind::Omission {
                return false;
            }
            if matches!(row.kind, DetailRowKind::Addition | DetailRowKind::Deletion) {
                if changed_lines == MAX_CHANGED_LINES {
                    return false;
                }
                changed_lines += 1;
            }
            bytes = bytes.saturating_add(row.text.len());
            bytes <= DETAIL_COLLAPSED_MAX_BYTES
        })
        .count();
    if limit == rows.len() {
        return rows.to_vec();
    }
    let boundary = rows[..limit]
        .iter()
        .rposition(|row| row.kind == DetailRowKind::Hunk);
    let mut end = boundary.filter(|index| *index > 0).unwrap_or(limit);
    while end > 0 && rows[end - 1].text.trim().is_empty() {
        end -= 1;
    }
    let hidden = &rows[end..];
    // Retained rows may already contain an omission from the detail budget.
    // The presentation totals still count those source changes.
    let displayed_changes = rows[..end]
        .iter()
        .filter(|row| matches!(row.kind, DetailRowKind::Addition | DetailRowKind::Deletion))
        .count() as u64;
    let changed = total_changes.saturating_sub(displayed_changes);
    let mut selected = rows[..end].to_vec();
    selected.push(DetailRow {
        key: hidden.first().map_or(0, |row| row.key),
        kind: DetailRowKind::Omission,
        text: {
            let way = if click_opens_review {
                "click to review"
            } else {
                "browse, then Enter to review"
            };
            if changed > 0 {
                let unit = if changed == 1 { "line" } else { "lines" };
                format!("{MORE_MARKER}{changed} more changed {unit} · {way}")
            } else {
                format!("{MORE_MARKER}More detail · {way}")
            }
        },
        old_line: None,
        new_line: None,
        hidden_rows: hidden.len() as u64,
        hidden_bytes: hidden.iter().map(|row| row.text.len() as u64).sum(),
    });
    selected
}

impl DiffCardPreview {
    fn push_line(&mut self, line: &str, tone: TranscriptRowTone) {
        if !self.text.is_empty() {
            self.text.push('\n');
        }
        let start = self.text.len();
        self.text.push_str(line);
        self.tones.push((start..self.text.len(), tone, None));
    }
}

/// Rows worth showing in a card: the first hunk header is dropped and later ones
/// become separators; "no newline" notes are dropped unless the trailing newline
/// changed within that hunk, which becomes one `⏎` row.
///
/// A note marks the final line of one side as unterminated ("either" marks both),
/// so a hunk changes the trailing newline when exactly one side is unterminated,
/// whether that side's final line was changed or kept as context. An empty side
/// (a created file, or a file emptied completely) has no final line to compare.
fn card_rows(rows: &[DetailRow]) -> Vec<DetailRow> {
    fn flush(hunk: &mut Vec<DetailRow>, card: &mut Vec<DetailRow>, compare: bool) {
        let either = hunk.iter().any(|row| is_note(row, "either file"));
        let old = either || hunk.iter().any(|row| is_note(row, "old file"));
        let new = either || hunk.iter().any(|row| is_note(row, "new file"));
        let marker = match (compare, old, new) {
            (true, true, false) => Some("⏎ trailing newline added"),
            (true, false, true) => Some("⏎ trailing newline removed"),
            _ => None,
        };
        let template = hunk
            .iter()
            .find(|row| row.kind == DetailRowKind::Note)
            .cloned();
        card.extend(hunk.drain(..).filter(|row| row.kind != DetailRowKind::Note));
        if let (Some(text), Some(mut row)) = (marker, template) {
            row.text = text.into();
            card.push(row);
        }
    }

    let has = |kinds: [DetailRowKind; 2]| rows.iter().any(|row| kinds.contains(&row.kind));
    let compare = has([DetailRowKind::Deletion, DetailRowKind::Context])
        && has([DetailRowKind::Addition, DetailRowKind::Context]);
    let mut card = Vec::with_capacity(rows.len());
    let mut hunk: Vec<DetailRow> = Vec::new();
    let mut started = false;
    for row in rows {
        if row.kind == DetailRowKind::Hunk {
            flush(&mut hunk, &mut card, compare);
            if started {
                let mut separator = row.clone();
                separator.text = HUNK_SEPARATOR.into();
                card.push(separator);
            }
            started = true;
            continue;
        }
        hunk.push(row.clone());
    }
    flush(&mut hunk, &mut card, compare);
    card
}

fn is_note(row: &DetailRow, side: &str) -> bool {
    row.kind == DetailRowKind::Note && row.text.ends_with(side)
}

/// Format one card row, returning the line and the byte offset where its source
/// text starts (emphasis ranges are relative to that text).
fn format_row(row: &DetailRow, gutter: bool) -> (String, usize) {
    let (sign, number) = match row.kind {
        DetailRowKind::Addition => ("+", row.new_line),
        // A card-only sign; the details view keeps the unified-diff `-`.
        DetailRowKind::Deletion => ("−", row.old_line),
        DetailRowKind::Context => (" ", row.new_line.or(row.old_line)),
        DetailRowKind::Omission => return (row.text.clone(), 0),
        _ => return (crate::transcript_view::format_structured_detail_row(row), 0),
    };
    let prefix = if gutter {
        format!(
            "{:>3} {sign} ",
            number.map_or(String::new(), |line| line.to_string()),
        )
    } else {
        format!("{sign} ")
    };
    (format!("{prefix}{}", row.text), prefix.len())
}

fn row_tone(kind: DetailRowKind) -> TranscriptRowTone {
    match kind {
        DetailRowKind::Addition => TranscriptRowTone::DiffAddition,
        DetailRowKind::Deletion => TranscriptRowTone::DiffDeletion,
        DetailRowKind::Hunk | DetailRowKind::Note | DetailRowKind::Omission => {
            TranscriptRowTone::SurfaceNote
        }
        _ => TranscriptRowTone::Surface,
    }
}

/// Changed-word ranges for each row, relative to its text. Each run of deleted
/// lines is paired line by line with the added lines that follow it; a pair with
/// nothing in common gets no emphasis, since marking every word adds nothing to the
/// row band.
pub(crate) fn row_emphasis(rows: &[DetailRow]) -> Vec<Vec<Range<usize>>> {
    let mut emphasis = vec![Vec::new(); rows.len()];
    let mut index = 0;
    while index < rows.len() {
        let deletions = run_length(&rows[index..], DetailRowKind::Deletion);
        if deletions == 0 {
            index += 1;
            continue;
        }
        let additions = run_length(&rows[index + deletions..], DetailRowKind::Addition);
        for pair in 0..deletions.min(additions) {
            let old = index + pair;
            let new = index + deletions + pair;
            if let Some((old_ranges, new_ranges)) = changed_words(&rows[old].text, &rows[new].text)
            {
                emphasis[old] = old_ranges;
                emphasis[new] = new_ranges;
            }
        }
        index += deletions + additions;
    }
    emphasis
}

fn run_length(rows: &[DetailRow], kind: DetailRowKind) -> usize {
    rows.iter().take_while(|row| row.kind == kind).count()
}

/// Word-level differences between two lines, as byte ranges trimmed of
/// surrounding whitespace. `None` when either line is too long to diff, the lines
/// share no word, or nothing differs.
fn changed_words(old: &str, new: &str) -> Option<(WordRanges, WordRanges)> {
    if old.len() > EMPHASIS_MAX_LINE_BYTES || new.len() > EMPHASIS_MAX_LINE_BYTES {
        return None;
    }
    let diff = TextDiff::from_words(old, new);
    let mut old_ranges = Vec::new();
    let mut new_ranges = Vec::new();
    let (mut old_offset, mut new_offset) = (0, 0);
    let mut shared = false;
    for change in diff.iter_all_changes() {
        let value = change.value();
        match change.tag() {
            ChangeTag::Equal => {
                shared |= !value.trim().is_empty();
                old_offset += value.len();
                new_offset += value.len();
            }
            ChangeTag::Delete => {
                push_trimmed(&mut old_ranges, old, old_offset..old_offset + value.len());
                old_offset += value.len();
            }
            ChangeTag::Insert => {
                push_trimmed(&mut new_ranges, new, new_offset..new_offset + value.len());
                new_offset += value.len();
            }
        }
    }
    (shared && !(old_ranges.is_empty() && new_ranges.is_empty()))
        .then_some((old_ranges, new_ranges))
}

/// Add `range` without its surrounding whitespace, merging it into the previous
/// range when only whitespace separates them, so "so they" is one marked span.
fn push_trimmed(ranges: &mut Vec<Range<usize>>, text: &str, range: Range<usize>) {
    let slice = &text[range.clone()];
    let start = range.start + (slice.len() - slice.trim_start().len());
    let end = range.end - (slice.len() - slice.trim_end().len());
    if start >= end {
        return;
    }
    if let Some(last) = ranges.last_mut() {
        if text[last.end..start].trim().is_empty() {
            last.end = end;
            return;
        }
    }
    ranges.push(start..end);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(kind: DetailRowKind, text: &str) -> DetailRow {
        DetailRow {
            key: 0,
            kind,
            text: text.into(),
            old_line: None,
            new_line: None,
            hidden_rows: 0,
            hidden_bytes: 0,
        }
    }

    fn marked<'a>(text: &'a str, ranges: &[Range<usize>]) -> Vec<&'a str> {
        ranges.iter().map(|range| &text[range.clone()]).collect()
    }

    #[test]
    fn short_changes_stay_complete_and_large_hunks_do_not_splice_tails() {
        let short = (0..3)
            .map(|n| row(DetailRowKind::Addition, &format!("line {n}")))
            .collect::<Vec<_>>();
        assert_eq!(coherent_preview_rows(&short, 3, false), short);
        let long = (0..30)
            .map(|n| row(DetailRowKind::Addition, &format!("line {n}")))
            .collect::<Vec<_>>();
        let preview = coherent_preview_rows(&long, 30, false);
        assert_eq!(preview[2].text, "line 2");
        assert_eq!(
            preview[3].text,
            "▸ 27 more changed lines · browse, then Enter to review"
        );
        assert!(!preview.iter().any(|row| row.text == "line 29"));
    }

    #[test]
    fn leading_context_does_not_use_the_changed_line_budget() {
        let mut rows = (0..3)
            .map(|n| row(DetailRowKind::Context, &format!("context {n}")))
            .collect::<Vec<_>>();
        rows.extend((0..8).map(|n| row(DetailRowKind::Addition, &format!("added {n}"))));
        let preview = coherent_preview_rows(&rows, 8, false);
        assert_eq!(preview[5].text, "added 2");
        assert_eq!(
            preview[6].text,
            "▸ 5 more changed lines · browse, then Enter to review"
        );
        assert_eq!(preview.len(), 7);
    }

    #[test]
    fn preview_ends_before_a_partial_second_hunk() {
        let rows = [
            row(DetailRowKind::Deletion, "before"),
            row(DetailRowKind::Addition, "after"),
            row(DetailRowKind::Hunk, "⋯"),
            row(DetailRowKind::Deletion, "old tail"),
            row(DetailRowKind::Addition, "new tail"),
        ];
        let preview = coherent_preview_rows(&rows, 4, false);
        assert_eq!(&preview[..2], &rows[..2]);
        assert_eq!(
            preview[2].text,
            "▸ 2 more changed lines · browse, then Enter to review"
        );
        assert_eq!(preview.len(), 3);
    }

    #[test]
    fn hidden_context_does_not_claim_more_changes() {
        let mut rows = vec![row(DetailRowKind::Addition, "added")];
        rows.extend((0..20).map(|n| row(DetailRowKind::Context, &format!("context {n}"))));
        let preview = coherent_preview_rows(&rows, 1, false);
        assert_eq!(
            preview.last().unwrap().text,
            "▸ More detail · browse, then Enter to review"
        );
        // Where a click opens the review, the note names the click.
        let preview = coherent_preview_rows(&rows, 1, true);
        assert_eq!(
            preview.last().unwrap().text,
            "▸ More detail · click to review"
        );
    }

    #[test]
    fn retained_omissions_and_byte_limits_keep_honest_change_counts() {
        let retained = [
            row(DetailRowKind::Addition, "first"),
            row(DetailRowKind::Omission, "retained rows omitted"),
        ];
        assert_eq!(
            coherent_preview_rows(&retained, 500, false)[1].text,
            "▸ 499 more changed lines · browse, then Enter to review"
        );
        let oversized = [row(
            DetailRowKind::Addition,
            &"x".repeat(DETAIL_COLLAPSED_MAX_BYTES + 1),
        )];
        let preview = coherent_preview_rows(&oversized, 1, false);
        assert_eq!(preview.len(), 1);
        assert_eq!(
            preview[0].text,
            "▸ 1 more changed line · browse, then Enter to review"
        );
    }

    #[test]
    fn compact_hunks_stay_separate() {
        use DetailRowKind::{Addition, Context, Deletion, Hunk};
        let mut rows = vec![
            row(Context, "start"),
            row(Deletion, "first"),
            row(Context, "gap"),
            row(Context, "gap"),
            row(Addition, "second"),
            row(Hunk, "⋯"),
            row(Deletion, "old"),
            row(Addition, "new"),
        ];
        let preview = compact::select(rows.clone(), 2, 2, false, 60, false, false);
        assert_eq!(
            preview
                .iter()
                .map(|row| row.text.as_str())
                .collect::<Vec<_>>(),
            ["first", "⋯", "second", "⋯", "old", "new"]
        );
        rows.push(row(Addition, "extra"));
        let preview = compact::select(rows, 3, 2, false, 60, false, false);
        assert_eq!(
            &preview[..3],
            &[
                row(Deletion, "first"),
                row(Hunk, "⋯"),
                row(Addition, "second")
            ]
        );
        assert_eq!(preview[3].text, "▸ 3 more changed lines · browse → Enter");
        assert_eq!(preview.len(), 4);
    }

    #[test]
    fn retention_never_fakes_deletions() {
        use crate::tool_detail::{
            DETAIL_EXPANDED_MAX_BYTES, DETAIL_EXPANDED_MAX_ROWS, select_detail_rows,
        };
        let mut rows = vec![row(DetailRowKind::Hunk, "@@ edit @@")];
        rows.extend((0..200).map(|_| row(DetailRowKind::Deletion, "before")));
        rows.extend((0..200).map(|_| row(DetailRowKind::Addition, "after")));
        let detail = ToolDetailPresentation {
            kind: crate::tool_detail::DetailPresentationKind::DiffModify,
            title: "M file.txt".into(),
            summary: "+200 -200".into(),
            additions: 200,
            deletions: 200,
            rows: select_detail_rows(&rows, DETAIL_EXPANDED_MAX_ROWS, DETAIL_EXPANDED_MAX_BYTES),
            truncated: false,
        };
        let inline = preview(
            &detail,
            Preview::Inline {
                brief: false,
                width: 80,
                click_hints: false,
            },
        );
        assert_eq!(inline.text, "▸ 400 more changed lines · browse → Enter");
    }

    #[test]
    fn retention_stops_at_complete_pairs() {
        use crate::tool_detail::{
            DETAIL_EXPANDED_MAX_BYTES, DETAIL_EXPANDED_MAX_ROWS, select_detail_rows,
        };
        let mut rows = vec![row(DetailRowKind::Hunk, "@@ edit @@")];
        rows.extend((0..197).map(|i| row(DetailRowKind::Deletion, &format!("old {i}"))));
        rows.extend((0..203).map(|i| row(DetailRowKind::Addition, &format!("new {i}"))));
        let retained =
            select_detail_rows(&rows, DETAIL_EXPANDED_MAX_ROWS, DETAIL_EXPANDED_MAX_BYTES);
        let preview = compact::select(card_rows(&retained), 203, 197, false, 80, false, false);
        assert_eq!(
            preview
                .iter()
                .map(|row| row.text.as_str())
                .collect::<Vec<_>>(),
            [
                "old 0",
                "new 0",
                "▸ 398 more changed lines · browse → Enter"
            ]
        );
    }

    #[test]
    fn compact_pairs_respect_byte_limits() {
        let rows = [
            row(DetailRowKind::Deletion, "short"),
            row(
                DetailRowKind::Addition,
                &"x".repeat(DETAIL_COLLAPSED_MAX_BYTES),
            ),
        ];
        let preview = compact::select(rows.into(), 1, 1, false, 10_000, true, false);
        assert_eq!(preview.len(), 1);
        assert_eq!(preview[0].text, "▸ 2 more changed lines · click to review");
    }

    #[test]
    fn preview_omission_includes_changes_evicted_by_the_retained_detail_budget() {
        use crate::tool_detail::{
            DETAIL_EXPANDED_MAX_BYTES, DETAIL_EXPANDED_MAX_ROWS, DetailPresentationKind,
            select_detail_rows,
        };
        for kind in [DetailRowKind::Addition, DetailRowKind::Deletion] {
            let source = (0..500)
                .map(|n| row(kind, &format!("line {n}")))
                .collect::<Vec<_>>();
            let rows =
                select_detail_rows(&source, DETAIL_EXPANDED_MAX_ROWS, DETAIL_EXPANDED_MAX_BYTES);
            assert!(rows.iter().any(|row| row.kind == DetailRowKind::Omission));
            let detail = ToolDetailPresentation {
                kind: DetailPresentationKind::DiffModify,
                title: "M file.txt".into(),
                summary: String::new(),
                additions: if kind == DetailRowKind::Addition {
                    500
                } else {
                    0
                },
                deletions: if kind == DetailRowKind::Deletion {
                    500
                } else {
                    0
                },
                rows,
                truncated: false,
            };
            let inline = preview(
                &detail,
                Preview::Inline {
                    brief: false,
                    width: 80,
                    click_hints: false,
                },
            );
            assert!(
                inline.text.contains("494 more changed lines"),
                "{}",
                inline.text
            );
            assert!(!inline.text.contains("line 499"));
            let preview = preview(&detail, Preview::Bounded { click_hints: false });
            assert!(
                preview.text.contains("497 more changed lines"),
                "{}",
                preview.text
            );
        }
    }

    #[test]
    fn a_rewrap_marks_only_the_moved_words() {
        let old_first =
            "retain portable text and calls, not the provider-native ``Part`` payload, so they";
        let old_second = "cannot safely rebuild an active tool exchange as fresh context.";
        let new_first = "retain portable text and calls, not the provider-native ``Part`` payload,";
        let new_second = "so they cannot safely rebuild an active tool exchange as fresh context.";
        let rows = [
            row(DetailRowKind::Deletion, old_first),
            row(DetailRowKind::Deletion, old_second),
            row(DetailRowKind::Addition, new_first),
            row(DetailRowKind::Addition, new_second),
        ];
        let emphasis = row_emphasis(&rows);
        assert_eq!(marked(old_first, &emphasis[0]), ["so they"]);
        assert!(emphasis[1].is_empty());
        assert!(emphasis[2].is_empty());
        assert_eq!(marked(new_second, &emphasis[3]), ["so they"]);
    }

    #[test]
    fn a_single_word_change_marks_that_word_on_both_sides() {
        let (old, new) = changed_words("wait 30 seconds", "wait 60 seconds").unwrap();
        assert_eq!(marked("wait 30 seconds", &old), ["30"]);
        assert_eq!(marked("wait 60 seconds", &new), ["60"]);
    }

    #[test]
    fn unrelated_or_oversized_lines_keep_only_their_band() {
        assert!(changed_words("alpha beta", "gamma delta").is_none());
        let long = "word ".repeat(EMPHASIS_MAX_LINE_BYTES);
        assert!(changed_words(&long, &format!("{long}more")).is_none());
        // A pure addition has nothing to pair with.
        let rows = [row(DetailRowKind::Addition, "new line")];
        assert!(row_emphasis(&rows)[0].is_empty());
    }

    #[test]
    fn hunk_headers_become_separators_after_the_first() {
        let rows = [
            row(DetailRowKind::Hunk, "@@ edit 1 @@"),
            row(DetailRowKind::Deletion, "a"),
            row(DetailRowKind::Hunk, "@@ edit 2 @@"),
            row(DetailRowKind::Addition, "b"),
        ];
        let texts: Vec<String> = card_rows(&rows).into_iter().map(|row| row.text).collect();
        assert_eq!(texts, ["a", "⋯", "b"]);
    }

    #[test]
    fn newline_notes_show_only_a_change_in_the_trailing_newline() {
        let note = |side: &str| {
            row(
                DetailRowKind::Note,
                &format!("\\ No newline at end of {side}"),
            )
        };
        let texts = |rows: Vec<DetailRow>| -> Vec<String> {
            card_rows(&rows).into_iter().map(|row| row.text).collect()
        };
        // Both sides lack it (as in most edit fragments): nothing changed.
        assert_eq!(
            texts(vec![
                row(DetailRowKind::Deletion, "old"),
                note("old file"),
                row(DetailRowKind::Addition, "new"),
                note("new file"),
            ]),
            ["old", "new"]
        );
        assert_eq!(
            texts(vec![
                row(DetailRowKind::Context, "same"),
                note("either file")
            ]),
            ["same"]
        );
        // Only the old side lacked it: the change adds one.
        assert_eq!(
            texts(vec![
                row(DetailRowKind::Deletion, "old"),
                note("old file"),
                row(DetailRowKind::Addition, "old"),
            ]),
            ["old", "old", "⏎ trailing newline added"]
        );
        assert_eq!(
            texts(vec![
                row(DetailRowKind::Deletion, "old"),
                row(DetailRowKind::Addition, "old"),
                note("new file"),
            ]),
            ["old", "old", "⏎ trailing newline removed"]
        );
        // Only one side changed, with the other side's final line kept as context:
        // writing "a\nb" over "a\n" removes it; dropping an unterminated "b" adds it.
        assert_eq!(
            texts(vec![
                row(DetailRowKind::Context, "a"),
                row(DetailRowKind::Addition, "b"),
                note("new file"),
            ]),
            ["a", "b", "⏎ trailing newline removed"]
        );
        assert_eq!(
            texts(vec![
                row(DetailRowKind::Context, "a"),
                row(DetailRowKind::Deletion, "b"),
                note("old file"),
            ]),
            ["a", "b", "⏎ trailing newline added"]
        );
        // A created file without a final newline had no newline to remove.
        assert_eq!(
            texts(vec![
                row(DetailRowKind::Addition, "first"),
                row(DetailRowKind::Addition, "second"),
                note("new file"),
            ]),
            ["first", "second"]
        );
        assert_eq!(
            texts(vec![row(DetailRowKind::Deletion, "gone"), note("old file")]),
            ["gone"]
        );
    }

    #[test]
    fn write_rows_get_a_gutter_and_edit_rows_do_not() {
        let mut addition = row(DetailRowKind::Addition, "value");
        assert_eq!(format_row(&addition, false), ("+ value".into(), 2));
        addition.new_line = Some(118);
        assert_eq!(
            format_row(&addition, true),
            ("118 + value".into(), "118 + ".len())
        );
        let deletion = row(DetailRowKind::Deletion, "value");
        assert_eq!(format_row(&deletion, false), ("− value".into(), "− ".len()));
    }

    #[test]
    fn preview_highlights_tsx_and_multiline_comments() {
        let detail = ToolDetailPresentation {
            kind: crate::tool_detail::DetailPresentationKind::DiffModify,
            title: "M src/App.tsx".into(),
            summary: "+2 -0".into(),
            additions: 2,
            deletions: 0,
            rows: vec![
                row(DetailRowKind::Context, "/* start"),
                row(DetailRowKind::Addition, "still comment const x"),
                row(DetailRowKind::Context, "*/"),
                row(DetailRowKind::Addition, "const count = 42;"),
            ],
            truncated: false,
        };
        let card = preview(&detail, Preview::Bounded { click_hints: false });
        let comment_pos = card.text.find("still comment").unwrap();
        let comment_class = card
            .syntax
            .iter()
            .find(|token| token.range.contains(&comment_pos))
            .map(|token| token.class);
        assert_eq!(comment_class, Some(crate::syntax::SyntaxClass::Comment));

        let const_pos = card.text.find("const count").unwrap();
        let const_class = card
            .syntax
            .iter()
            .find(|token| token.range.contains(&const_pos))
            .map(|token| token.class);
        assert_eq!(const_class, Some(crate::syntax::SyntaxClass::Keyword));
    }

    #[test]
    fn full_preview_includes_all_retained_changed_lines() {
        let detail = ToolDetailPresentation {
            kind: crate::tool_detail::DetailPresentationKind::DiffModify,
            title: "M src/lib.rs".into(),
            summary: "+6 -0".into(),
            additions: 6,
            deletions: 0,
            rows: (1..=6)
                .map(|n| row(DetailRowKind::Addition, &format!("line {n}")))
                .collect(),
            truncated: false,
        };
        let compact = preview(&detail, Preview::Bounded { click_hints: false });
        assert!(compact.text.contains("3 more changed lines"));

        let full = preview(&detail, Preview::Full);
        assert!(!full.text.contains("more changed"));
        for n in 1..=6 {
            assert!(full.text.contains(&format!("line {n}")), "{}", full.text);
        }
    }
}
