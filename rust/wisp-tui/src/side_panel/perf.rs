//! Compact `Speed` and `Cache` telemetry cards for the `Session` side-panel tab.
//!
//! Speed filters out tiny or sub-second responses so short tool-call turns do not
//! distort throughput. Cache hit ratios follow each provider's normalized usage
//! accounting rules in `wisp.coding.costs`.

use super::{PanelRows, clip_spans, heading, spread};
use crate::context_split::compact_tokens_upper;
use crate::reducer::UiState;
use crate::theme::Palette;
use crate::tool_cards::format_duration;
use crate::ui::clip_columns;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

/// Minimum output tokens required for a run to contribute to `Speed` telemetry.
const MIN_SPEED_OUTPUT_TOKENS: u64 = 32;
/// Minimum model response duration (ms) required for a run to contribute to `Speed`.
const MIN_SPEED_MODEL_MS: u64 = 300;
/// Maximum number of recent qualifying runs retained for the speed sparkline.
const MAX_SPEED_SAMPLES: usize = 16;
/// Minimum inner panel width needed to lay out `Speed` and `Cache` side-by-side
/// without clipping decimal `K`/`M` counts (`read 142.5K` + `new 123.4K`).
const SIDE_BY_SIDE_MIN_WIDTH: usize = 46;
/// Sparkline glyph levels from lowest to highest relative throughput.
const SPARK_LEVELS: [&str; 8] = ["▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];
/// Sub-cell bar glyphs in eighth-cell increments.
const EIGHTHS: [&str; 9] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉", "█"];

#[derive(Clone, Debug, PartialEq)]
pub(super) struct SpeedStats {
    pub(super) last: f64,
    pub(super) avg: f64,
    pub(super) peak: f64,
    pub(super) samples: Vec<f64>,
}

impl SpeedStats {
    pub(super) fn of(state: &UiState) -> Option<Self> {
        let mut total_tokens: u128 = 0;
        let mut total_ms: u128 = 0;
        let mut peak = 0.0_f64;
        let mut rates = Vec::new();

        for entry in state.transcript.entries() {
            let Some(totals) = entry.run_totals() else {
                continue;
            };
            let (Some(tokens), Some(model_ms)) = (totals.output_tokens, totals.model_ms) else {
                continue;
            };
            if tokens < MIN_SPEED_OUTPUT_TOKENS || model_ms < MIN_SPEED_MODEL_MS {
                continue;
            }
            let rate = tokens as f64 / (model_ms as f64 / 1000.0);
            if !rate.is_finite() || rate <= 0.0 {
                continue;
            }
            total_tokens = total_tokens.saturating_add(u128::from(tokens));
            total_ms = total_ms.saturating_add(u128::from(model_ms));
            peak = peak.max(rate);
            rates.push(rate);
        }

        let last = *rates.last()?;
        if total_ms == 0 {
            return None;
        }
        let avg = total_tokens as f64 / (total_ms as f64 / 1000.0);
        if !avg.is_finite() || avg <= 0.0 || !peak.is_finite() || peak <= 0.0 {
            return None;
        }
        let keep_from = rates.len().saturating_sub(MAX_SPEED_SAMPLES);
        let samples = rates.split_off(keep_from);
        Some(Self {
            last,
            avg,
            peak,
            samples,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct CacheStats {
    pub(super) hit_ratio: f64,
    pub(super) cache_read: u64,
    pub(super) non_cached: u64,
    pub(super) all_cached: bool,
}

impl CacheStats {
    pub(super) fn of(state: &UiState) -> Option<Self> {
        let stats = state.context.stats.as_deref()?;
        let usage = &stats.usage;
        let cache_read = usage.cache_read_input_tokens?;
        let cache_write = usage.cache_write_input_tokens.unwrap_or(0);

        // Mirror `wisp.coding.costs._billable_usage` so inclusive vs. exclusive
        // `input_tokens` reporting stays accurate across providers.
        let (total_input, non_cached) = match state.provider.as_deref() {
            Some("anthropic") => (
                usage
                    .input_tokens
                    .saturating_add(cache_read)
                    .saturating_add(cache_write),
                usage.input_tokens.saturating_add(cache_write),
            ),
            Some("deepseek" | "openai" | "openai-codex" | "xai") => {
                if cache_read.saturating_add(cache_write) > usage.input_tokens {
                    return None;
                }
                (usage.input_tokens, usage.input_tokens - cache_read)
            }
            Some("google") => {
                if cache_read > usage.input_tokens {
                    return None;
                }
                (
                    usage.input_tokens.saturating_add(cache_write),
                    (usage.input_tokens - cache_read).saturating_add(cache_write),
                )
            }
            _ => {
                if cache_read <= usage.input_tokens && cache_write == 0 {
                    (usage.input_tokens, usage.input_tokens - cache_read)
                } else {
                    return None;
                }
            }
        };

        if total_input == 0 {
            return None;
        }
        let all_cached = cache_read == total_input;
        let hit_ratio = (cache_read as f64 / total_input as f64).clamp(0.0, 1.0);
        Some(Self {
            hit_ratio,
            cache_read,
            non_cached,
            all_cached,
        })
    }

    pub(super) fn format_hit_percent(&self) -> String {
        if self.all_cached {
            "100%".to_owned()
        } else {
            let pct = (self.hit_ratio * 100.0).min(99.9);
            format!("{pct:.1}%")
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct PerfSummary {
    pub(super) speed: Option<SpeedStats>,
    pub(super) cache: Option<CacheStats>,
}

impl PerfSummary {
    pub(super) fn of(state: &UiState) -> Self {
        Self {
            speed: SpeedStats::of(state),
            cache: CacheStats::of(state),
        }
    }
}

pub(super) fn format_rate(rate: f64) -> String {
    if !rate.is_finite() || rate <= 0.0 {
        return "0.0".to_owned();
    }
    let tenth = (rate * 10.0).round() / 10.0;
    if tenth < 100.0 {
        format!("{tenth:.1}")
    } else {
        compact_tokens_upper(rate.round() as u64)
    }
}

pub(super) fn compact_telemetry(summary: &PerfSummary, duration_ms: Option<u64>) -> String {
    let mut parts = Vec::new();
    if let Some(cache) = &summary.cache {
        parts.push(format!("{} cache", cache.format_hit_percent()));
    }
    if let Some(speed) = &summary.speed {
        parts.push(format!("{} tok/s", format_rate(speed.last)));
    }
    if let Some(duration) = duration_ms {
        parts.push(format_duration(duration));
    }
    parts.join(" · ")
}

/// Render `Speed` and `Cache` telemetry cards when idle and space permits.
pub(super) fn perf_rows(
    rows: &mut PanelRows,
    summary: &PerfSummary,
    width: usize,
    palette: Palette,
) {
    if width == 0 || (summary.speed.is_none() && summary.cache.is_none()) {
        return;
    }

    rows.push(Line::default(), None);

    match (&summary.speed, &summary.cache) {
        (Some(speed), Some(cache)) if width >= SIDE_BY_SIDE_MIN_WIDTH => {
            let gap = 2usize;
            let left_w = (width - gap) / 2;
            let right_w = width - gap - left_w;
            let left_lines = speed_card_lines(speed, left_w, palette);
            let right_lines = cache_card_lines(cache, right_w, palette);
            for (left, right) in left_lines.into_iter().zip(right_lines) {
                rows.push(combine_columns(left, left_w, gap, right, right_w), None);
            }
        }
        (Some(speed), Some(cache)) => {
            for line in speed_card_lines(speed, width, palette) {
                rows.push(line, None);
            }
            rows.push(Line::default(), None);
            for line in cache_card_lines(cache, width, palette) {
                rows.push(line, None);
            }
        }
        (Some(speed), None) => {
            for line in speed_card_lines(speed, width, palette) {
                rows.push(line, None);
            }
        }
        (None, Some(cache)) => {
            for line in cache_card_lines(cache, width, palette) {
                rows.push(line, None);
            }
        }
        (None, None) => {}
    }
}

fn speed_card_lines(speed: &SpeedStats, width: usize, palette: Palette) -> [Line<'static>; 3] {
    let fg = Style::default().fg(palette.foreground);
    let fg_bold = fg.add_modifier(Modifier::BOLD);
    let muted = Style::default().fg(palette.muted);

    let row1 = fit_row(
        vec![heading("Speed", palette)],
        vec![
            Span::styled(format_rate(speed.last), fg_bold),
            Span::styled(" tok/s", muted),
        ],
        width,
    );
    let row2 = Line::from(vec![speed_sparkline(
        &speed.samples,
        speed.peak,
        width,
        palette,
    )]);
    let row3 = fit_row(
        vec![
            Span::styled("avg ", muted),
            Span::styled(format_rate(speed.avg), fg),
        ],
        vec![
            Span::styled("pk ", muted),
            Span::styled(format_rate(speed.peak), fg),
        ],
        width,
    );
    [row1, row2, row3]
}

fn cache_card_lines(cache: &CacheStats, width: usize, palette: Palette) -> [Line<'static>; 3] {
    let fg = Style::default().fg(palette.foreground);
    let fg_bold = fg.add_modifier(Modifier::BOLD);
    let muted = Style::default().fg(palette.muted);

    let row1 = fit_row(
        vec![heading("Cache", palette)],
        vec![
            Span::styled(cache.format_hit_percent(), fg_bold),
            Span::styled(" hit", muted),
        ],
        width,
    );
    let row2 = Line::from(cache_bar(cache.hit_ratio, width, palette));
    let read_val = compact_tokens_upper(cache.cache_read);
    let new_val = compact_tokens_upper(cache.non_cached);
    let (read_label, new_label) = if 5 + read_val.width() + 1 + 4 + new_val.width() <= width {
        ("read ", "new ")
    } else if 2 + read_val.width() + 1 + 2 + new_val.width() <= width {
        ("r ", "n ")
    } else {
        ("", "")
    };
    let mut left = Vec::new();
    if !read_label.is_empty() {
        left.push(Span::styled(read_label, muted));
    }
    left.push(Span::styled(read_val, fg));
    let mut right = Vec::new();
    if !new_label.is_empty() {
        right.push(Span::styled(new_label, muted));
    }
    right.push(Span::styled(new_val, fg));
    let row3 = fit_row(left, right, width);
    [row1, row2, row3]
}

fn fit_row(left: Vec<Span<'static>>, right: Vec<Span<'static>>, width: usize) -> Line<'static> {
    let right_width: usize = right.iter().map(|span| span.content.width()).sum();
    if right_width >= width {
        return Line::from(clip_spans(right, width));
    }
    // `spread` needs 1 separator space when `left` is non-empty; at `width == right_width + 1`
    // calling `spread` leaves `room == 0` where `clip_spans` would emit a stray `'…'`.
    if right_width + 2 > width {
        let mut spans = vec![Span::raw(" ".repeat(width - right_width))];
        spans.extend(right);
        return Line::from(spans);
    }
    spread(left, right, width)
}

fn combine_columns(
    left: Line<'static>,
    left_w: usize,
    gap: usize,
    right: Line<'static>,
    right_w: usize,
) -> Line<'static> {
    let mut spans = clip_spans(left.spans, left_w);
    let used: usize = spans.iter().map(|span| span.content.width()).sum();
    spans.push(Span::raw(" ".repeat(left_w.saturating_sub(used) + gap)));
    spans.extend(clip_spans(right.spans, right_w));
    Line::from(spans)
}

pub(super) fn speed_sparkline(
    samples: &[f64],
    peak: f64,
    width: usize,
    palette: Palette,
) -> Span<'static> {
    if width == 0 || samples.is_empty() || !peak.is_finite() || peak <= 0.0 {
        return Span::raw(String::new());
    }
    let start = samples.len().saturating_sub(width);
    let mut glyph_str = String::with_capacity(samples.len() - start);
    for &rate in &samples[start..] {
        let ratio = (rate / peak).clamp(0.0, 1.0);
        let idx = ((ratio * (SPARK_LEVELS.len() - 1) as f64).round() as usize)
            .min(SPARK_LEVELS.len() - 1);
        glyph_str.push_str(SPARK_LEVELS[idx]);
    }
    Span::styled(
        clip_columns(&glyph_str, width),
        Style::default().fg(palette.accent),
    )
}

pub(super) fn cache_bar(hit_ratio: f64, width: usize, palette: Palette) -> Vec<Span<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let ratio = if hit_ratio.is_finite() {
        hit_ratio.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let max_eighths = width.saturating_mul(8);
    let mut eighths = ((ratio * max_eighths as f64).round() as usize).min(max_eighths);
    if ratio > 0.0 && eighths == 0 {
        eighths = 1;
    }
    let full = eighths / 8;
    let rem = eighths % 8;
    let mut filled = "█".repeat(full);
    if rem > 0 {
        filled.push_str(EIGHTHS[rem]);
    }
    let track_cells = width.saturating_sub(full + usize::from(rem > 0));
    let mut spans = Vec::new();
    if !filled.is_empty() {
        spans.push(Span::styled(filled, Style::default().fg(palette.accent)));
    }
    if track_cells > 0 {
        spans.push(Span::styled(
            "░".repeat(track_cells),
            Style::default().fg(palette.rail()),
        ));
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::RunTotals;
    use wisp_protocol::events::{
        ContextAccountingMethod, ContextBudget, ContextEstimate, SessionStats, SessionTokenUsage,
    };

    fn dummy_stats(
        input: u64,
        cache_read: Option<u64>,
        cache_write: Option<u64>,
    ) -> Box<SessionStats> {
        let budget = ContextBudget {
            context_window: Some(200_000),
            reserve_tokens: 16_000,
            observed_tokens: Some(60_000),
            observed_is_current: true,
            effective_tokens: None,
            accounting_method: ContextAccountingMethod::ProviderObserved,
            estimate: ContextEstimate {
                total_tokens: 60_000,
            },
        };
        Box::new(SessionStats {
            session_id: None,
            active_message_count: 4,
            compaction_count: 0,
            usage: SessionTokenUsage {
                input_tokens: input,
                output_tokens: 1_000,
                total_tokens: input + 1_000,
                cache_read_input_tokens: cache_read,
                cache_write_input_tokens: cache_write,
            },
            context: budget,
            compaction: None,
            cost: wisp_protocol::events::SessionCostSummary {
                known_usd: "0".into(),
                complete: true,
                priced_record_count: 0,
                unpriced_record_count: 0,
            },
            context_breakdown: None,
            branch: Default::default(),
            used_skill_names: Vec::new(),
        })
    }

    fn state_with_provider(provider: &str, stats: Box<SessionStats>) -> UiState {
        let mut state = UiState::new(provider.into(), None, None);
        state.context.stats = Some(stats);
        state
    }

    #[test]
    fn speed_filters_tiny_runs_and_computes_weighted_avg_and_peak() {
        let mut state = UiState::new("openai-codex".into(), None, None);
        for (idx, (tokens, model_ms)) in [
            (20_u64, 1_000_u64), // filtered: tokens < 32
            (100, 200),          // filtered: model_ms < 300
            (400, 10_000),       // 40.0 tok/s
            (600, 10_000),       // 60.0 tok/s
            (120, 1_000),        // 120.0 tok/s -> peak & last
        ]
        .into_iter()
        .enumerate()
        {
            let _ = state.transcript.append_prompt(format!("turn {idx}"));
            state
                .transcript
                .complete_message(idx as u64 + 1, "done".into());
            let mut totals = RunTotals::finished(model_ms, 1);
            totals.output_tokens = Some(tokens);
            totals.model_ms = Some(model_ms);
            assert!(state.transcript.attach_run_summary(totals));
        }

        let speed = SpeedStats::of(&state).expect("qualifying runs exist");
        assert_eq!(speed.samples.len(), 3);
        assert!((speed.last - 120.0).abs() < 0.01);
        assert!((speed.peak - 120.0).abs() < 0.01);
        // Weighted avg: (400 + 600 + 120) / 21.0s = 53.33 tok/s
        assert!((speed.avg - (1120.0 / 21.0)).abs() < 0.01);
        assert_eq!(format_rate(speed.avg), "53.3");
        assert_eq!(format_rate(speed.last), "120");
    }

    #[test]
    fn cache_stats_respects_provider_accounting_and_bounds() {
        // OpenAI/Codex inclusive `input_tokens`: 142K read / 168K total -> 84.5%
        let openai =
            state_with_provider("openai-codex", dummy_stats(168_000, Some(142_000), Some(0)));
        let c = CacheStats::of(&openai).expect("valid openai cache stats");
        assert_eq!(c.cache_read, 142_000);
        assert_eq!(c.non_cached, 26_000);
        assert_eq!(c.format_hit_percent(), "84.5%");

        // Anthropic exclusive `input_tokens`: 168K uncached+write total when read=142K, input=16K, write=10K
        let anthropic = state_with_provider(
            "anthropic",
            dummy_stats(16_000, Some(142_000), Some(10_000)),
        );
        let c = CacheStats::of(&anthropic).expect("valid anthropic cache stats");
        assert_eq!(c.cache_read, 142_000);
        assert_eq!(c.non_cached, 26_000);
        assert_eq!(c.format_hit_percent(), "84.5%");

        // Google inclusive `input_tokens` with separate write
        let google =
            state_with_provider("google", dummy_stats(158_000, Some(142_000), Some(10_000)));
        let c = CacheStats::of(&google).expect("valid google cache stats");
        assert_eq!(c.non_cached, 26_000);
        assert_eq!(c.format_hit_percent(), "84.5%");

        // Guard against impossible inclusive usage
        let inconsistent = state_with_provider("openai", dummy_stats(100, Some(120), Some(0)));
        assert!(CacheStats::of(&inconsistent).is_none());

        // Non-100% high ratio clamps at 99.9% while 100% exact prints 100%
        let near_all = state_with_provider("openai", dummy_stats(100_000, Some(99_990), Some(0)));
        assert_eq!(
            CacheStats::of(&near_all).unwrap().format_hit_percent(),
            "99.9%"
        );

        let exact_all = state_with_provider("anthropic", dummy_stats(0, Some(5_000), Some(0)));
        let exact_stats = CacheStats::of(&exact_all).unwrap();
        assert!(exact_stats.all_cached);
        assert_eq!(exact_stats.format_hit_percent(), "100%");
    }

    #[test]
    fn cache_bar_shows_non_empty_sliver_for_small_positive_ratio() {
        let spans = cache_bar(0.005, 16, Palette::default());
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text.width(), 16);
        assert!(text.starts_with('▏'), "{text}");
    }

    #[test]
    fn fit_row_avoids_stray_ellipsis_when_width_matches_right_plus_one() {
        let exact = fit_row(vec![Span::raw("Speed")], vec![Span::raw("84.5% hit")], 9);
        let exact_text: String = exact.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(exact_text, "84.5% hit");
        assert_eq!(exact.width(), 9);

        let plus_one = fit_row(vec![Span::raw("Speed")], vec![Span::raw("84.5% hit")], 10);
        let plus_one_text: String = plus_one.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(plus_one_text, " 84.5% hit");
        assert_eq!(plus_one.width(), 10);
        assert!(!plus_one_text.contains('…'));
    }

    #[test]
    fn perf_rows_preserve_decimal_token_suffixes_at_default_and_split_widths() {
        let mut state =
            state_with_provider("openai-codex", dummy_stats(265_900, Some(142_500), Some(0)));
        let _ = state.transcript.append_prompt("turn 1".into());
        state.transcript.complete_message(1, "done".into());
        let mut totals = RunTotals::finished(2_000, 1);
        totals.output_tokens = Some(100);
        totals.model_ms = Some(2_000);
        assert!(state.transcript.attach_run_summary(totals));
        let summary = PerfSummary::of(&state);

        // At PANEL_WIDTH = 44 (`body_width = 40`), Speed and Cache stack so decimal counts fit unclipped.
        let mut stacked_rows = PanelRows::new(40, Palette::default());
        perf_rows(&mut stacked_rows, &summary, 40, Palette::default());
        let stacked_text: String = stacked_rows
            .lines
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(stacked_text.contains("read 142.5K"), "{stacked_text}");
        assert!(stacked_text.contains("new 123.4K"), "{stacked_text}");
        assert!(!stacked_text.contains('…'), "{stacked_text}");

        // At width = 46, side-by-side layout renders both columns without clipping K/M suffixes.
        let mut split_rows = PanelRows::new(46, Palette::default());
        perf_rows(&mut split_rows, &summary, 46, Palette::default());
        let split_text: String = split_rows
            .lines
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            split_text
                .lines()
                .any(|line| line.contains("Speed") && line.contains("Cache")),
            "{split_text}"
        );
        assert!(split_text.contains("read 142.5K"), "{split_text}");
        assert!(split_text.contains("new 123.4K"), "{split_text}");
        assert!(!split_text.contains('…'), "{split_text}");
    }
}
