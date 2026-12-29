//! An inline preview spends its budget on the changed source first. The action,
//! review link and retention warning are always outside that budget.

use super::{HUNK_SEPARATOR, MORE_MARKER, format_row, run_length};
use crate::tool_detail::{DETAIL_COLLAPSED_MAX_BYTES, DetailRow, DetailRowKind};
use crate::transcript_view::card_line_height;

const MAX_ROWS: usize = 6;

#[derive(Clone, Copy)]
struct Budget {
    width: usize,
    gutter: bool,
    rows: usize,
    bytes: usize,
}

impl Budget {
    fn take(&mut self, row: &DetailRow) -> bool {
        if self.rows == 0 || row.text.len() > self.bytes {
            return false;
        }
        let (line, prefix) = format_row(row, self.gutter);
        let height = card_line_height(&line, prefix, self.width);
        if height > self.rows {
            return false;
        }
        self.rows -= height;
        self.bytes -= row.text.len();
        true
    }
}

fn changed(row: &DetailRow) -> bool {
    matches!(row.kind, DetailRowKind::Addition | DetailRowKind::Deletion)
}

/// Keep at most one adjacent context line per side. A skipped interior range
/// needs a visible break so unrelated changes never form a replacement pair.
fn condense(rows: &[DetailRow], context: bool) -> Vec<DetailRow> {
    let mut result = Vec::new();
    let mut pending = None;
    for (i, row) in rows.iter().enumerate() {
        if row.kind == DetailRowKind::Context {
            pending.get_or_insert(i);
            continue;
        }
        if let Some(start) = pending.take() {
            let left = result.last().is_some_and(changed);
            let right = changed(row);
            if left && right && (!context || i - start > 1) {
                let mut separator = rows[start].clone();
                separator.kind = DetailRowKind::Hunk;
                separator.text = HUNK_SEPARATOR.into();
                result.push(separator);
            } else if context && (left || right) {
                result.push(rows[if left { start } else { i - 1 }].clone());
            }
        }
        result.push(row.clone());
        if result.len() > MAX_ROWS {
            break;
        }
    }
    if context && let Some(start) = pending {
        result.push(rows[start].clone());
    }
    result
}

/// A first replacement can itself exceed the budget. Take equal-length prefixes
/// from both sides until one side runs out, then fit any remaining changes.
fn first_change(rows: &[DetailRow], mut budget: Budget) -> Vec<DetailRow> {
    let start = rows.iter().position(changed).unwrap_or(rows.len());
    let rows = &rows[start..];
    let (removed, rest) = rows.split_at(run_length(rows, DetailRowKind::Deletion));
    let added = &rest[..run_length(rest, DetailRowKind::Addition)];
    let mut count = 0;
    for i in 0..removed.len().max(added.len()) {
        if removed.get(i).is_some_and(|row| !budget.take(row))
            || added.get(i).is_some_and(|row| !budget.take(row))
        {
            break;
        }
        count += 1;
    }
    removed
        .iter()
        .take(count)
        .chain(added.iter().take(count))
        .cloned()
        .collect()
}

fn select_code(rows: &[DetailRow], budget: Budget) -> Vec<DetailRow> {
    let with_context = condense(rows, true);
    let mut available = budget;
    if with_context.iter().all(|row| available.take(row)) {
        return with_context;
    }
    let mut changes = condense(rows, false);
    let mut available = budget;
    let mut boundary = 0;
    for (i, row) in changes.iter().enumerate() {
        if row.kind == DetailRowKind::Hunk {
            boundary = i;
        }
        if !available.take(row) {
            if boundary == 0 {
                return first_change(rows, budget);
            }
            changes.truncate(boundary);
            break;
        }
    }
    changes
}

/// A gap can interrupt either side of a replacement. If additions are
/// missing, only compare the deleted lines whose partners we still have.
fn trim_incomplete_replacement(head: &mut Vec<DetailRow>, additions: u64) {
    let retained = head
        .iter()
        .filter(|r| r.kind == DetailRowKind::Addition)
        .count() as u64;
    if retained == additions {
        return;
    }
    let added = head
        .iter()
        .rev()
        .take_while(|r| r.kind == DetailRowKind::Addition)
        .count();
    let split = head.len() - added;
    let removed = head[..split]
        .iter()
        .rev()
        .take_while(|r| r.kind == DetailRowKind::Deletion)
        .count();
    if removed > added {
        head.drain(split - removed + added..split);
        while head.last().is_some_and(|r| !changed(r)) {
            head.pop();
        }
    }
}

pub(super) fn select(
    mut rows: Vec<DetailRow>,
    additions: u64,
    deletions: u64,
    gutter: bool,
    width: usize,
    click_hints: bool,
    brief: bool,
) -> Vec<DetailRow> {
    // Never join a retained tail to the preview's head.
    let gap = rows.iter().position(|r| r.kind == DetailRowKind::Omission);
    if let Some(end) = gap {
        rows.truncate(end);
        trim_incomplete_replacement(&mut rows, additions);
    }
    let budget = Budget {
        width,
        gutter,
        rows: if brief { 3 } else { MAX_ROWS },
        bytes: DETAIL_COLLAPSED_MAX_BYTES,
    };
    let mut selected = select_code(&rows, budget);
    let shown = selected.iter().filter(|r| changed(r)).count() as u64;
    let hidden = additions.saturating_add(deletions).saturating_sub(shown);
    let notes = |rows: &[DetailRow]| {
        rows.iter()
            .filter(|r| r.kind == DetailRowKind::Note)
            .count()
    };
    if hidden == 0 && gap.is_none() && notes(&rows) == notes(&selected) {
        return selected;
    }
    let label = match hidden {
        0 => "More detail".to_owned(),
        1 => "1 more changed line".to_owned(),
        n => format!("{n} more changed lines"),
    };
    let hint = if click_hints {
        "click to review"
    } else {
        "browse → Enter"
    };
    let text = [
        format!("{MORE_MARKER}{label} · {hint}"),
        format!("{MORE_MARKER}{label} · Review"),
    ]
    .into_iter()
    .find(|text| text.chars().count() <= width)
    .unwrap_or_else(|| match hidden {
        0 => format!("{MORE_MARKER}More detail"),
        n => format!("{MORE_MARKER}{n} more · Review"),
    });
    selected.push(DetailRow {
        kind: DetailRowKind::Omission,
        text,
        key: 0,
        old_line: None,
        new_line: None,
        hidden_rows: hidden,
        hidden_bytes: 0,
    });
    selected
}
