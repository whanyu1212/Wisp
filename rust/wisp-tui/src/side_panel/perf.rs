//! Compact `Speed` and `Cache` telemetry cards for the `Session` side-panel tab.
//!
//! Speed filters out tiny or sub-second responses so short tool-call turns do not
//! distort throughput. Cache hit ratios follow each provider's normalized usage
//! accounting rules in `wisp.coding.costs`.

use super::{PanelRows, Section, SidePanel, clip_spans, heading, spread};
use crate::context_split::compact_tokens_upper;
use crate::reducer::UiState;
use crate::theme::Palette;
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

fn speed_samples(state: &UiState) -> impl DoubleEndedIterator<Item = (u64, u64)> {
    state.transcript.entries().iter().filter_map(|entry| {
        let totals = entry.run_totals()?;
        let (tokens, ms) = (totals.output_tokens?, totals.model_ms?);
        (tokens >= MIN_SPEED_OUTPUT_TOKENS && ms >= MIN_SPEED_MODEL_MS).then_some((tokens, ms))
    })
}

impl SpeedStats {
    pub(super) fn of(state: &UiState) -> Option<Self> {
        let mut total_tokens: u128 = 0;
        let mut total_ms: u128 = 0;
        let mut peak = 0.0_f64;
        let mut rates = Vec::new();

        for (tokens, model_ms) in speed_samples(state) {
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
        let summary = state.context.stats.as_deref()?.cache_summary.as_ref()?;
        let cache_read = summary.cache_read_tokens;
        let non_cached = summary.non_cached_input_tokens;
        let total_input = cache_read.saturating_add(non_cached);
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

/// A folded heading needs only evidence of one metric. Check the cached input
/// summary first, then search backward for the most recent qualifying run.
pub(super) fn performance_section(
    rows: &mut PanelRows,
    state: &UiState,
    panel: &SidePanel,
    width: usize,
    palette: Palette,
) {
    if width == 0 || (CacheStats::of(state).is_none() && speed_samples(state).next_back().is_none())
    {
        return;
    }
    if rows.disclosure(
        Section::Performance,
        vec![Line::from(heading("Performance", palette))],
        panel.is_open(Section::Performance, false),
    ) {
        perf_rows(rows, &PerfSummary::of(state), width, palette);
    }
}

pub(super) fn perf_rows(
    rows: &mut PanelRows,
    summary: &PerfSummary,
    width: usize,
    palette: Palette,
) {
    if width == 0 || (summary.speed.is_none() && summary.cache.is_none()) {
        return;
    }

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
        ContextAccountingMethod, ContextBudget, ContextEstimate, SessionCacheSummary, SessionStats,
        SessionTokenUsage,
    };

    fn dummy_stats(cache_summary: Option<SessionCacheSummary>) -> Box<SessionStats> {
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
                input_tokens: 1_000,
                output_tokens: 1_000,
                total_tokens: 2_000,
                cache_read_input_tokens: cache_summary.as_ref().map(|c| c.cache_read_tokens),
                cache_write_input_tokens: None,
            },
            context: budget,
            compaction: None,
            cost: wisp_protocol::events::SessionCostSummary {
                known_usd: "0".into(),
                complete: true,
                priced_record_count: 0,
                unpriced_record_count: 0,
            },
            cache_summary,
            context_breakdown: None,
            branch: Default::default(),
            used_skill_names: Vec::new(),
        })
    }

    fn state_with_cache(cache_summary: Option<SessionCacheSummary>) -> UiState {
        let mut state = UiState::new("anthropic".into(), None, None);
        state.context.stats = Some(dummy_stats(cache_summary));
        state
    }

    #[test]
    fn performance_is_available_without_a_context_budget_and_folds_independently() {
        let mut panel = SidePanel::default();
        let palette = Palette::default();
        let draw = |state: &UiState, panel: &SidePanel| {
            let mut rows = PanelRows::new(palette);
            super::super::reading::context_line(&mut rows, state, panel, 34, palette);
            rows.lines
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let mut state = state_with_cache(None);
        assert_eq!(draw(&state, &panel), "");
        state.transcript.append_prompt("A prompt".into());
        state.transcript.complete_message(1, "A reply".into());
        let mut totals = RunTotals::finished(1_000, 1);
        totals.output_tokens = Some(31);
        totals.model_ms = Some(1_000);
        assert!(state.transcript.attach_run_summary(totals.clone()));
        assert_eq!(draw(&state, &panel), "");
        totals.output_tokens = Some(32);
        assert!(state.transcript.attach_run_summary(totals));
        assert_eq!(draw(&state, &panel), " Performance");
        panel.set_open(Section::Context, false);
        panel.set_open(Section::Performance, true);
        let text = draw(&state, &panel);
        assert!(text.contains("32.0 tok/s"), "{text}");
        assert!(!text.contains("Cache"), "{text}");

        let cache_only = state_with_cache(Some(SessionCacheSummary {
            cache_read_tokens: 100,
            non_cached_input_tokens: 100,
        }));
        let text = draw(&cache_only, &panel);
        assert!(text.contains("50.0% hit"), "{text}");
        assert!(!text.contains("Speed"), "{text}");
        panel.set_open(Section::Context, true);
        panel.set_open(Section::Performance, false);
        assert_eq!(draw(&cache_only, &panel), " Performance");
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
    fn cache_stats_reads_normalized_summary_and_formats_bounds() {
        let mixed = state_with_cache(Some(SessionCacheSummary {
            cache_read_tokens: 142_000,
            non_cached_input_tokens: 26_000,
        }));
        let c = CacheStats::of(&mixed).expect("normalized cache summary");
        assert_eq!(c.cache_read, 142_000);
        assert_eq!(c.non_cached, 26_000);
        assert_eq!(c.format_hit_percent(), "84.5%");

        // Absent or zero-total summary omits the Cache card cleanly.
        assert!(CacheStats::of(&state_with_cache(None)).is_none());
        let zero = state_with_cache(Some(SessionCacheSummary {
            cache_read_tokens: 0,
            non_cached_input_tokens: 0,
        }));
        assert!(CacheStats::of(&zero).is_none());

        // Non-100% high ratio clamps at 99.9% while 100% exact prints 100%.
        let near_all = state_with_cache(Some(SessionCacheSummary {
            cache_read_tokens: 99_990,
            non_cached_input_tokens: 10,
        }));
        assert_eq!(
            CacheStats::of(&near_all).unwrap().format_hit_percent(),
            "99.9%"
        );

        let exact_all = state_with_cache(Some(SessionCacheSummary {
            cache_read_tokens: 5_000,
            non_cached_input_tokens: 0,
        }));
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
        let mut state = state_with_cache(Some(SessionCacheSummary {
            cache_read_tokens: 142_500,
            non_cached_input_tokens: 123_400,
        }));
        let _ = state.transcript.append_prompt("turn 1".into());
        state.transcript.complete_message(1, "done".into());
        let mut totals = RunTotals::finished(2_000, 1);
        totals.output_tokens = Some(100);
        totals.model_ms = Some(2_000);
        assert!(state.transcript.attach_run_summary(totals));
        let summary = PerfSummary::of(&state);

        // At PANEL_WIDTH = 44 (`body_width = 40`), Speed and Cache stack so decimal counts fit unclipped.
        let mut stacked_rows = PanelRows::new(Palette::default());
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
        let mut split_rows = PanelRows::new(Palette::default());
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
