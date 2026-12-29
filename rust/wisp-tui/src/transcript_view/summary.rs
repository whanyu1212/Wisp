//! Fit one closing row to the transcript pane. Keep fields whole so a clipped
//! count can never look like a smaller change, even beside a long model name.

use unicode_width::UnicodeWidthStr;

use super::{FoldHint, TranscriptRowTone, Verbosity};
use crate::markdown::{InlineStyle, SourceAffinity, TranscriptSpan, TranscriptSpanStyle};
use crate::text_sanitize::single_line_truncated;
use crate::transcript::{RunTotals, TranscriptEntry, TurnChanges, tokens_per_second};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Failed,
    Cancelled,
    Mode,
    Added,
    Removed,
    Files,
    Duration,
    Tools,
    Checks,
    Detail,
    Cost,
}

impl Field {
    fn style(self) -> TranscriptSpanStyle {
        let mut style = TranscriptSpanStyle::default();
        match self {
            Self::Failed | Self::Removed => style.tone = Some(TranscriptRowTone::Error),
            Self::Cancelled => style.tone = Some(TranscriptRowTone::Warning),
            Self::Added => style.tone = Some(TranscriptRowTone::Success),
            Self::Mode => style.inline = InlineStyle::RunMode,
            Self::Duration => style.inline = InlineStyle::RunDuration,
            Self::Files | Self::Checks | Self::Tools | Self::Detail | Self::Cost => {}
        }
        style.strong = style.tone.is_some() || self == Self::Duration;
        style
    }
}

fn sanitize(text: &str) -> String {
    crate::text_sanitize::sanitize_control_text(text).replace('\n', " ")
}

fn push_changes(fields: &mut Vec<(Field, String)>, edits: TurnChanges) {
    if edits.is_empty() {
        return;
    }
    if edits.additions > 0 {
        fields.push((Field::Added, format!("+{}", edits.additions)));
    }
    if edits.deletions > 0 {
        fields.push((Field::Removed, format!("−{}", edits.deletions)));
    }
    let files = match edits.files {
        1 => "1 file".to_owned(),
        n => format!("{n} files"),
    };
    let label = if edits.additions == 0 && edits.deletions == 0 {
        format!("{files} edited")
    } else {
        format!("in {files}")
    };
    fields.push((Field::Files, label));
}

fn push_metrics(fields: &mut Vec<(Field, String)>, totals: &RunTotals, cost: Option<&str>) {
    if let (Some(tokens), Some(ms)) = (totals.output_tokens, totals.model_ms)
        && tokens > 0
        && ms > 0
    {
        fields.push((
            Field::Detail,
            format!("{} tok/s", tokens_per_second(tokens, ms)),
        ));
    }
    if let Some(cost) = cost {
        // Preserve the client's precision and lower-bound marker. An unpriced
        // reply still needs the full "cost unknown" label.
        let label = if cost.contains('$') {
            cost.strip_prefix("cost ").unwrap_or(cost)
        } else {
            cost
        };
        fields.push((Field::Cost, sanitize(label)));
    }
}

fn fields_for(
    entry: &TranscriptEntry,
    verbosity: Verbosity,
    edits: TurnChanges,
    checks: crate::transcript::TurnChecks<'_>,
) -> Option<Vec<(Field, String)>> {
    entry.run_summary()?;
    let totals = entry.run_totals()?;
    let mut fields = Vec::new();
    match totals.outcome.as_str() {
        "completed" => {}
        "cancelled" => fields.push((Field::Cancelled, "⊘ Cancelled".into())),
        _ => fields.push((Field::Failed, "✗ Failed".into())),
    }
    let high = verbosity == Verbosity::High;
    // Incomplete history may have only settings and a streaming rate. Use
    // settings to close the rail without restoring telemetry hidden by the preset.
    let settings_only = fields.is_empty()
        && edits.is_empty()
        && totals.duration_ms.is_none()
        && totals.tool_calls == 0;
    // The client recomputes repeated settings when older history is loaded.
    let show_settings = high
        || settings_only
        || (verbosity == Verbosity::Medium && !entry.run_summary_parts()?.settings.is_empty());
    if show_settings && let Some(mode) = totals.mode.as_deref() {
        let label = match mode {
            "build" => "Build".into(),
            "plan" => "Plan".into(),
            other => sanitize(other),
        };
        fields.push((Field::Mode, label));
    }
    push_changes(&mut fields, edits);
    if !checks.checks.is_empty() {
        let total = checks.checks.len();
        let noun = if total == 1 { "check" } else { "checks" };
        fields.push((
            Field::Checks,
            format!("{}/{total} {noun} passed", checks.passed()),
        ));
    }
    if let Some(ms) = totals.duration_ms {
        fields.push((Field::Duration, crate::tool_cards::format_duration(ms)));
    }
    if (verbosity != Verbosity::Low || fields.is_empty()) && totals.tool_calls > 0 {
        let count = totals.tool_calls;
        let noun = if count == 1 { "tool" } else { "tools" };
        fields.push((Field::Tools, format!("{count} {noun}")));
    }
    if high || settings_only || (show_settings && !edits.is_empty()) {
        for text in totals.model.iter().chain(&totals.effort) {
            fields.push((Field::Detail, sanitize(text)));
        }
    }
    if high {
        push_metrics(
            &mut fields,
            totals,
            entry.cost().map(|cost| cost.label.as_str()),
        );
    }
    fields.retain(|(_, text)| !text.is_empty());
    if fields.is_empty() {
        fields.push((Field::Detail, "Completed".into()));
    }
    Some(fields)
}

fn separator(previous: Option<Field>, between: &'static str) -> &'static str {
    match previous {
        None => "",
        Some(Field::Added | Field::Removed) => " ",
        _ => between,
    }
}

fn columns(fields: &[(Field, String)], between: &'static str) -> usize {
    let mut previous = None;
    let mut width = 0;
    for (field, text) in fields {
        width += separator(previous, between).width() + text.width();
        previous = Some(*field);
    }
    width
}

/// Drop optional groups before abbreviating the core fields. Return the
/// separator that fits, keeping counts and the file label together.
fn fit(fields: &mut Vec<(Field, String)>, files: usize, width: usize) -> &'static str {
    const DOT: &str = " · ";
    for optional in [
        Field::Detail,
        Field::Cost,
        Field::Mode,
        Field::Tools,
        Field::Checks,
    ] {
        if columns(fields, DOT) <= width {
            return DOT;
        }
        if fields.iter().any(|(field, _)| *field != optional) {
            fields.retain(|(field, _)| *field != optional);
        }
    }
    if columns(fields, DOT) <= width {
        return DOT;
    }
    if let Some((_, text)) = fields.iter_mut().find(|(field, _)| *field == Field::Files) {
        *text = format!("{files}f");
    }
    if columns(fields, DOT) <= width {
        return DOT;
    }
    for (field, text) in fields.iter_mut() {
        match field {
            Field::Cancelled => *text = "Cancelled".into(),
            Field::Failed => *text = "Failed".into(),
            _ => {}
        }
    }
    if columns(fields, " ") > width && fields.len() > 1 {
        // If even the counts alone are too wide, keep the file count and
        // restore the time when possible. Never show half a replacement.
        let duration = fields.pop_if(|(field, _)| *field == Field::Duration);
        if columns(fields, " ") > width {
            fields.retain(|(field, _)| !matches!(field, Field::Added | Field::Removed));
            fields.extend(duration);
        }
    }
    " "
}

pub(super) fn project(
    transcript: &crate::transcript::Transcript,
    entry: &TranscriptEntry,
    verbosity: Verbosity,
    width: usize,
    click_hints: bool,
) -> Option<(Vec<TranscriptSpan>, FoldHint)> {
    let edits = entry.run_summary_changes().unwrap_or_default();
    let mut fields = fields_for(entry, verbosity, edits, transcript.checks_through(entry.id))?;
    let between = fit(&mut fields, edits.files, width);
    let mut spans = Vec::new();
    let mut offset = entry.display_content().len();
    let mut push = |text: String, style| {
        let end = offset.saturating_add(text.len());
        spans.push(TranscriptSpan {
            text,
            style,
            link: None,
            affinity: SourceAffinity {
                source_offset: offset,
                source_end: end,
                output_offset: 0,
            },
        });
        offset = end;
    };
    let mut previous = None;
    let mut remaining = width;
    for (field, mut text) in fields {
        let sep = separator(previous, between);
        if sep.width() + text.width() > remaining {
            if previous.is_some() || remaining == 0 {
                break;
            }
            text = single_line_truncated(&text, remaining);
        }
        remaining -= sep.width() + text.width();
        if !sep.is_empty() {
            push(sep.into(), TranscriptSpanStyle::default());
        }
        push(text, field.style());
        previous = Some(field);
    }
    let hint = if click_hints {
        FoldHint::ClickTurnDiff
    } else {
        FoldHint::TurnDiff
    };
    let hint = if !edits.is_empty() && hint.width() <= remaining {
        hint
    } else {
        FoldHint::None
    };
    Some((spans, hint))
}
