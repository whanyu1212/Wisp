//! Clickable `Session` side-panel inventory chips (`MCP`, `skills`, `plugins`) and
//! single inline peek drawer.

use std::collections::HashSet;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;
use wisp_protocol::events::{
    McpServerSnapshot, McpServerStatus, McpStatusSnapshot, PluginDiagnostic,
    PluginDiagnosticSeverity, PluginsSnapshot, SkillCatalogSnapshot, SkillSource,
};

use super::*;
use crate::script_card::ScriptCallState;
use crate::tool_cards::ToolStatus;

/// Maximum number of item rows rendered inside an open inventory peek drawer.
const MAX_DRAWER_ROWS: usize = 5;
const DRAWER_GUTTER: &str = "│ ";

/// Which inventory category's inline peek drawer is currently open.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum InventoryPane {
    Mcp,
    Skills,
    Plugins,
}

impl InventoryPane {
    pub(crate) fn target(self) -> Target {
        match self {
            Self::Mcp => Target::Mcp,
            Self::Skills => Target::Skills,
            Self::Plugins => Target::Plugins,
        }
    }

    fn slash_hint(self) -> &'static str {
        match self {
            Self::Mcp => "/mcp",
            Self::Skills => "/skills",
            Self::Plugins => "/plugin",
        }
    }
}

struct InventoryChip {
    pane: InventoryPane,
    mark: &'static str,
    mark_color: Color,
    label: String,
    warn_suffix: Option<String>,
}

#[derive(Clone, Copy, Default)]
struct McpServerActivity {
    calls: usize,
    active: bool,
}

struct PluginMetrics {
    installed: usize,
    warning_count: usize,
}

/// Clickable `MCP`, `skills`, and `plugins` status chips plus an optional inline peek
/// drawer (`InventoryPane`). Empty inventories are omitted; returns the drawer's local
/// line span within `rows` when open.
pub(super) fn inventory_section(
    rows: &mut PanelRows,
    state: &UiState,
    panel: &SidePanel,
    width: usize,
    palette: Palette,
) -> Option<(usize, usize)> {
    let mcp_activity = state
        .mcp
        .snapshot
        .as_deref()
        .map(|snapshot| collect_mcp_activity(state, snapshot));
    let loaded_skills = state
        .skills
        .snapshot
        .as_deref()
        .map(|catalog| loaded_skill_names(state, catalog))
        .unwrap_or_default();
    let plugin_metrics = state
        .plugins
        .snapshot
        .as_deref()
        .map(collect_plugin_metrics);

    let mut chips = Vec::new();
    if let (Some(snapshot), Some(activity)) =
        (state.mcp.snapshot.as_deref(), mcp_activity.as_deref())
        && let Some(chip) = build_mcp_chip(snapshot, activity, palette)
    {
        chips.push(chip);
    }
    if let Some(catalog) = state.skills.snapshot.as_deref()
        && let Some(chip) = build_skills_chip(catalog, loaded_skills.len(), palette)
    {
        chips.push(chip);
    }
    if let Some(metrics) = &plugin_metrics
        && let Some(chip) = build_plugins_chip(metrics, palette)
    {
        chips.push(chip);
    }

    if chips.is_empty() || width < 7 {
        return None;
    }

    let open_pane = panel
        .inventory_drawer
        .filter(|pane| chips.iter().any(|chip| chip.pane == *pane));

    let (chip_lines, chip_hits) = render_chip_rows(&chips, open_pane, width, palette);
    if chip_lines.is_empty() {
        return None;
    }

    rows.section(Section::Inventory, chip_lines);
    let section_start = rows.current.map_or(0, |(start, _)| start);
    for (row_idx, start_col, end_col, pane) in chip_hits {
        rows.action_range(
            row_idx,
            start_col,
            end_col,
            PanelAction::Toggle(Disclosure::Inventory(pane)),
        );
    }

    let pane = open_pane?;
    let drawer_lines = match pane {
        InventoryPane::Mcp => mcp_drawer_lines(
            state.mcp.snapshot.as_deref()?,
            mcp_activity.as_deref()?,
            width,
            palette,
        ),
        InventoryPane::Skills => skills_drawer_lines(
            state.skills.snapshot.as_deref()?,
            &loaded_skills,
            width,
            palette,
        ),
        InventoryPane::Plugins => {
            plugins_drawer_lines(state.plugins.snapshot.as_deref()?, width, palette)
        }
    };
    if drawer_lines.is_empty() {
        return None;
    }

    let drawer_start = rows.lines.len();
    let footer_index = drawer_lines.len() - 1;
    for (index, line) in drawer_lines.into_iter().enumerate() {
        let action = (index == footer_index).then(|| PanelAction::Open(pane.target()));
        rows.push(line, action);
    }
    let drawer_end = rows.lines.len().saturating_sub(1);
    Some((section_start, drawer_end.max(drawer_start)))
}

fn build_mcp_chip(
    snapshot: &McpStatusSnapshot,
    activity: &[McpServerActivity],
    palette: Palette,
) -> Option<InventoryChip> {
    let count = snapshot.servers.len();
    if count == 0 {
        return None;
    }
    let has_error = snapshot.servers.iter().any(|server| {
        matches!(
            server.status,
            McpServerStatus::Disconnected | McpServerStatus::Unavailable
        )
    });
    let any_active = activity.iter().any(|item| item.active);
    let connecting = snapshot
        .servers
        .iter()
        .any(|server| server.status == McpServerStatus::Connecting);
    let mark_color = if has_error {
        palette.error
    } else if any_active {
        palette.accent
    } else if connecting {
        palette.muted
    } else {
        palette.success
    };
    Some(InventoryChip {
        pane: InventoryPane::Mcp,
        mark: "● ",
        mark_color,
        label: format!("{count} MCP"),
        warn_suffix: None,
    })
}

fn build_skills_chip(
    catalog: &SkillCatalogSnapshot,
    loaded_count: usize,
    palette: Palette,
) -> Option<InventoryChip> {
    let total = catalog.entries.len();
    if total == 0 {
        return None;
    }
    let word = if total == 1 { "skill" } else { "skills" };
    let label = if loaded_count > 0 {
        format!("{loaded_count}/{total} {word}")
    } else {
        format!("{total} {word}")
    };
    let diag = catalog.diagnostics.len();
    let (mark_color, warn_suffix) = if diag > 0 {
        (palette.warning, Some(format!("⚠ {diag}")))
    } else {
        (palette.accent, None)
    };
    Some(InventoryChip {
        pane: InventoryPane::Skills,
        mark: "● ",
        mark_color,
        label,
        warn_suffix,
    })
}

fn build_plugins_chip(metrics: &PluginMetrics, palette: Palette) -> Option<InventoryChip> {
    if metrics.installed == 0 && metrics.warning_count == 0 {
        return None;
    }
    let has_pending_or_warn = metrics.warning_count > 0;
    let mark_color = if has_pending_or_warn {
        palette.warning
    } else {
        palette.accent
    };
    let label = if metrics.installed > 0 {
        let word = if metrics.installed == 1 {
            "plugin"
        } else {
            "plugins"
        };
        format!("{} {word}", metrics.installed)
    } else {
        "plugins".to_owned()
    };
    let warn_suffix = has_pending_or_warn.then(|| format!("⚠ {}", metrics.warning_count));
    Some(InventoryChip {
        pane: InventoryPane::Plugins,
        mark: "● ",
        mark_color,
        label,
        warn_suffix,
    })
}

type ChipHit = (usize, u16, u16, InventoryPane);

fn render_chip_rows(
    chips: &[InventoryChip],
    open_pane: Option<InventoryPane>,
    width: usize,
    palette: Palette,
) -> (Vec<Line<'static>>, Vec<ChipHit>) {
    let sep = " ";
    let mut lines: Vec<Vec<Span<'static>>> = vec![Vec::new()];
    let mut hits = Vec::new();
    let mut col = 0usize;

    for chip in chips {
        let open = open_pane == Some(chip.pane);
        let arrow = if open { " ⌄" } else { " ›" };
        let full_label = match &chip.warn_suffix {
            Some(warn) => format!("{} {warn}", chip.label),
            None => chip.label.clone(),
        };
        // Minimum chip: `" "` + mark + 1 label char + arrow + `" "`.
        let overhead = 2 + chip.mark.width() + arrow.width();
        if width < overhead + 1 {
            continue;
        }
        let ideal_width = overhead + full_label.width();

        let need_sep = !lines.last().expect("at least one chip line").is_empty();
        let needed_on_current = usize::from(need_sep) * sep.width() + ideal_width;
        if need_sep && col + needed_on_current > width {
            lines.push(Vec::new());
            col = 0;
        }

        if !lines.last().expect("current line").is_empty() {
            lines.last_mut().expect("current line").push(Span::raw(sep));
            col += sep.width();
        }

        let room = width.saturating_sub(col);
        let inner_room = room.saturating_sub(overhead);
        let arrow_color = palette.muted;

        let band_style = if palette.shows_bands() {
            Style::default().bg(palette.panel)
        } else {
            Style::default()
        };
        let chip_style = |fg: Color| -> Style {
            let base = Style::default().fg(fg);
            if open {
                palette.selected_row(base).add_modifier(Modifier::BOLD)
            } else {
                base.patch(band_style)
            }
        };
        let base_style = chip_style(palette.foreground);
        let mark_style = chip_style(chip.mark_color);
        let warn_style = chip_style(palette.warning);
        let arrow_style = chip_style(arrow_color);

        let row_idx = lines.len() - 1;
        let start_col = u16::try_from(col).unwrap_or(u16::MAX);
        let line_spans = lines.last_mut().expect("current line");

        let mut chip_spans = Vec::new();
        chip_spans.push(Span::styled(" ", base_style));
        chip_spans.push(Span::styled(chip.mark, mark_style));
        if chip.label.width() <= inner_room {
            chip_spans.push(Span::styled(chip.label.clone(), base_style));
            let remaining = inner_room.saturating_sub(chip.label.width());
            if let Some(warn) = &chip.warn_suffix
                && remaining > warn.width()
            {
                chip_spans.push(Span::styled(format!(" {warn}"), warn_style));
            }
        } else {
            chip_spans.push(Span::styled(
                ui::clip_columns(&chip.label, inner_room),
                base_style,
            ));
        }
        chip_spans.push(Span::styled(arrow, arrow_style));
        chip_spans.push(Span::styled(" ", base_style));

        let chip_width: usize = chip_spans.iter().map(|s| s.content.width()).sum();
        line_spans.extend(chip_spans);
        col += chip_width;
        let end_col = u16::try_from(col).unwrap_or(u16::MAX);
        hits.push((row_idx, start_col, end_col, chip.pane));
    }

    if hits.is_empty() {
        return (Vec::new(), Vec::new());
    }
    (lines.into_iter().map(Line::from).collect(), hits)
}

fn collect_mcp_activity(state: &UiState, snapshot: &McpStatusSnapshot) -> Vec<McpServerActivity> {
    let mut activity = vec![McpServerActivity::default(); snapshot.servers.len()];
    if snapshot.servers.is_empty() {
        return activity;
    }
    let prefixes: Vec<String> = snapshot
        .servers
        .iter()
        .map(|server| format!("mcp__{}__", server.name))
        .collect();

    let match_server = |tool_name: &str| -> Option<usize> {
        snapshot
            .servers
            .iter()
            .position(|server| server.tool_names.iter().any(|name| name == tool_name))
            .or_else(|| {
                prefixes
                    .iter()
                    .position(|prefix| tool_name.starts_with(prefix))
            })
    };

    for entry in state.transcript.entries() {
        let Some(card) = entry.tool_card() else {
            continue;
        };
        if let Some(idx) = match_server(&card.name) {
            activity[idx].calls += 1;
            if matches!(
                card.status,
                ToolStatus::Requested | ToolStatus::AwaitingApproval | ToolStatus::Running
            ) {
                activity[idx].active = true;
            }
        }
        if let Some(script) = &card.script {
            for call in &script.calls {
                if let Some(idx) = match_server(&call.tool) {
                    activity[idx].calls += 1;
                    if call.state == ScriptCallState::Running {
                        activity[idx].active = true;
                    }
                }
            }
        }
    }

    activity
}

fn loaded_skill_names(state: &UiState, catalog: &SkillCatalogSnapshot) -> Vec<String> {
    let known: HashSet<&str> = catalog
        .entries
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    if known.is_empty() {
        return Vec::new();
    }

    let mut seen = HashSet::new();
    let mut loaded = Vec::new();
    let mut push_if_known = |candidate: &str| {
        if known.contains(candidate) && seen.insert(candidate.to_owned()) {
            loaded.push(candidate.to_owned());
        }
    };

    for entry in state.transcript.entries() {
        if entry.role == TranscriptRole::User {
            let content = entry.display_content();
            if let Some(rest) = content
                .strip_prefix("/skill:")
                .or_else(|| content.strip_prefix("skill /skill:"))
            {
                let candidate = rest
                    .split(|ch: char| ch.is_ascii_whitespace())
                    .next()
                    .unwrap_or("");
                push_if_known(candidate);
            }
            continue;
        }
        let Some(card) = entry.tool_card() else {
            continue;
        };
        if card.status == ToolStatus::Done
            && let Some(skill) = card.loaded_skill.as_deref()
        {
            push_if_known(skill);
        }
        if let Some(script) = &card.script {
            for call in &script.calls {
                if call.state == ScriptCallState::Done
                    && let Some(skill) =
                        crate::tool_cards::skill_name_of_call(&call.tool, &call.arguments)
                {
                    push_if_known(&skill);
                }
            }
        }
    }

    loaded
}

fn collect_plugin_metrics(snapshot: &PluginsSnapshot) -> PluginMetrics {
    let installed = snapshot.plugins.len();
    let diag_warnings = |diags: &[PluginDiagnostic]| -> usize {
        diags
            .iter()
            .filter(|diag| diag.severity != PluginDiagnosticSeverity::Info)
            .count()
    };

    let unapproved_mcp: usize = snapshot
        .plugins
        .iter()
        .filter(|plugin| plugin.enabled)
        .map(|plugin| {
            plugin
                .mcp_servers
                .iter()
                .filter(|server| !server.approved || server.error.is_some())
                .count()
        })
        .sum();
    let plugin_diags: usize = snapshot
        .plugins
        .iter()
        .map(|plugin| diag_warnings(&plugin.diagnostics))
        .sum();
    let marketplace_diags: usize = snapshot
        .marketplaces
        .iter()
        .map(|market| diag_warnings(&market.diagnostics))
        .sum();

    let warning_count = unapproved_mcp
        + snapshot.pending_plugins.len()
        + snapshot.pending_marketplaces.len()
        + diag_warnings(&snapshot.project_diagnostics)
        + plugin_diags
        + marketplace_diags;

    PluginMetrics {
        installed,
        warning_count,
    }
}

fn mcp_drawer_lines(
    snapshot: &McpStatusSnapshot,
    activity: &[McpServerActivity],
    width: usize,
    palette: Palette,
) -> Vec<Line<'static>> {
    let room = width.saturating_sub(DRAWER_GUTTER.width());
    if room == 0 {
        return Vec::new();
    }
    let muted = Style::default().fg(palette.muted);
    let fg = Style::default().fg(palette.foreground);
    let mut lines = Vec::new();

    for (server, act) in snapshot
        .servers
        .iter()
        .zip(activity.iter())
        .take(MAX_DRAWER_ROWS)
    {
        let (mark, mark_color, name_style, right_text, right_color) =
            mcp_server_row(server, *act, palette, fg);
        lines.push(drawer_spread_row(
            vec![
                Span::styled(mark, Style::default().fg(mark_color)),
                Span::styled(sanitize_for_terminal(&server.name), name_style),
            ],
            vec![Span::styled(right_text, Style::default().fg(right_color))],
            width,
            palette,
        ));
    }

    let total = snapshot.servers.len();
    let connected = snapshot
        .servers
        .iter()
        .filter(|server| server.status == McpServerStatus::Connected)
        .count();
    let remaining = total.saturating_sub(MAX_DRAWER_ROWS);
    let summary = if remaining > 0 {
        format!("+{remaining} more")
    } else {
        format!("{connected}/{total} connected")
    };
    lines.push(drawer_footer_row(
        Span::styled(summary, muted),
        InventoryPane::Mcp.slash_hint(),
        width,
        palette,
    ));

    apply_drawer_well(lines, width, palette)
}

fn mcp_server_row(
    server: &McpServerSnapshot,
    act: McpServerActivity,
    palette: Palette,
    fg: Style,
) -> (&'static str, Color, Style, String, Color) {
    match server.status {
        McpServerStatus::Connected if act.active => {
            let right = if act.calls > 1 {
                format!("running · {} calls", act.calls)
            } else {
                "running".to_owned()
            };
            ("● ", palette.accent, fg, right, palette.accent)
        }
        McpServerStatus::Connected => {
            let tools = server.tool_names.len();
            let right = if act.calls > 0 {
                let word = if act.calls == 1 { "call" } else { "calls" };
                format!("{} {word} · {tools}t", act.calls)
            } else if tools > 0 {
                let word = if tools == 1 { "tool" } else { "tools" };
                format!("{tools} {word}")
            } else {
                "connected".to_owned()
            };
            ("● ", palette.success, fg, right, palette.muted)
        }
        McpServerStatus::Connecting => (
            "● ",
            palette.muted,
            fg,
            "connecting…".to_owned(),
            palette.muted,
        ),
        McpServerStatus::Disabled => (
            "○ ",
            palette.muted,
            Style::default().fg(palette.muted),
            "disabled".to_owned(),
            palette.muted,
        ),
        McpServerStatus::Disconnected => (
            "▲ ",
            palette.error,
            fg,
            "disconnected".to_owned(),
            palette.error,
        ),
        McpServerStatus::Unavailable => (
            "▲ ",
            palette.error,
            fg,
            "unavailable".to_owned(),
            palette.error,
        ),
    }
}

fn skills_drawer_lines(
    catalog: &SkillCatalogSnapshot,
    loaded_skills: &[String],
    width: usize,
    palette: Palette,
) -> Vec<Line<'static>> {
    let room = width.saturating_sub(DRAWER_GUTTER.width());
    if room == 0 {
        return Vec::new();
    }
    let muted = Style::default().fg(palette.muted);
    let fg = Style::default().fg(palette.foreground);
    let total = catalog.entries.len();
    let mut lines = Vec::new();

    let shown = if !loaded_skills.is_empty() {
        for name in loaded_skills.iter().take(MAX_DRAWER_ROWS) {
            let source_label = catalog
                .entries
                .iter()
                .find(|entry| &entry.name == name)
                .map(|entry| format!("loaded · {}", short_skill_source(entry.source)))
                .unwrap_or_else(|| "loaded".to_owned());
            lines.push(drawer_spread_row(
                vec![
                    Span::styled("✓ ", Style::default().fg(palette.success)),
                    Span::styled(sanitize_for_terminal(name), fg),
                ],
                vec![Span::styled(source_label, muted)],
                width,
                palette,
            ));
        }
        loaded_skills.len().min(MAX_DRAWER_ROWS)
    } else {
        for entry in catalog.entries.iter().take(MAX_DRAWER_ROWS) {
            lines.push(drawer_spread_row(
                vec![
                    Span::styled("· ", muted),
                    Span::styled(sanitize_for_terminal(&entry.name), fg),
                ],
                vec![Span::styled(short_skill_source(entry.source), muted)],
                width,
                palette,
            ));
        }
        total.min(MAX_DRAWER_ROWS)
    };

    let diag = catalog.diagnostics.len();
    let remaining = total.saturating_sub(shown);
    let footer_left = if diag > 0 {
        Span::styled(
            format!(
                "⚠ {diag} {}",
                if diag == 1 { "warning" } else { "warnings" }
            ),
            Style::default().fg(palette.warning),
        )
    } else if !loaded_skills.is_empty() && remaining > 0 {
        Span::styled(format!("+{remaining} cataloged"), muted)
    } else if remaining > 0 {
        Span::styled(format!("+{remaining} more"), muted)
    } else {
        Span::styled(format!("{total} available"), muted)
    };
    lines.push(drawer_footer_row(
        footer_left,
        InventoryPane::Skills.slash_hint(),
        width,
        palette,
    ));

    apply_drawer_well(lines, width, palette)
}

fn short_skill_source(source: SkillSource) -> &'static str {
    match source {
        SkillSource::ProjectWisp | SkillSource::ProjectAgents => "project",
        SkillSource::ProjectPlugin | SkillSource::UserPlugin => "plugin",
        SkillSource::UserWisp | SkillSource::UserAgents => "user",
        SkillSource::PackageWisp => "pkg",
    }
}

fn plugins_drawer_lines(
    snapshot: &PluginsSnapshot,
    width: usize,
    palette: Palette,
) -> Vec<Line<'static>> {
    let room = width.saturating_sub(DRAWER_GUTTER.width());
    if room == 0 {
        return Vec::new();
    }
    let muted = Style::default().fg(palette.muted);
    let fg = Style::default().fg(palette.foreground);
    let mut lines = Vec::new();

    for plugin in snapshot.plugins.iter().take(MAX_DRAWER_ROWS) {
        let diag_count = plugin
            .diagnostics
            .iter()
            .filter(|diag| diag.severity != PluginDiagnosticSeverity::Info)
            .count();
        let unapproved = plugin
            .mcp_servers
            .iter()
            .filter(|server| !server.approved || server.error.is_some())
            .count();

        let (mark, mark_color, name_style, right_text, right_style) = if !plugin.enabled {
            ("○ ", palette.muted, muted, "disabled".to_owned(), muted)
        } else if unapproved > 0 {
            (
                "▲ ",
                palette.warning,
                fg,
                format!("{unapproved} MCP pending"),
                Style::default().fg(palette.warning),
            )
        } else if diag_count > 0 {
            (
                "▲ ",
                palette.warning,
                fg,
                format!("⚠ {diag_count}"),
                Style::default().fg(palette.warning),
            )
        } else {
            let mut parts = Vec::new();
            let s = plugin.skill_names.len();
            if s > 0 {
                parts.push(format!("{s} {}", if s == 1 { "skill" } else { "skills" }));
            }
            let c = plugin.command_names.len();
            if c > 0 {
                parts.push(format!("{c} {}", if c == 1 { "cmd" } else { "cmds" }));
            }
            let m = plugin.mcp_servers.len().max(plugin.mcp_server_names.len());
            if m > 0 {
                parts.push(format!("{m} MCP"));
            }
            let summary = if parts.is_empty() {
                "enabled".to_owned()
            } else {
                parts.join(" · ")
            };
            ("● ", palette.success, fg, summary, muted)
        };

        lines.push(drawer_spread_row(
            vec![
                Span::styled(mark, Style::default().fg(mark_color)),
                Span::styled(sanitize_for_terminal(&plugin.plugin_id), name_style),
            ],
            vec![Span::styled(right_text, right_style)],
            width,
            palette,
        ));
    }

    let pending_slots = MAX_DRAWER_ROWS.saturating_sub(lines.len());
    for pending in snapshot.pending_plugins.iter().take(pending_slots) {
        lines.push(drawer_spread_row(
            vec![
                Span::styled("▲ ", Style::default().fg(palette.warning)),
                Span::styled(sanitize_for_terminal(&pending.plugin_id), fg),
            ],
            vec![Span::styled(
                "pending",
                Style::default().fg(palette.warning),
            )],
            width,
            palette,
        ));
    }

    let total_entries = snapshot.plugins.len() + snapshot.pending_plugins.len();
    let remaining = total_entries.saturating_sub(MAX_DRAWER_ROWS);
    let summary = if remaining > 0 {
        format!("+{remaining} more")
    } else if !snapshot.pending_marketplaces.is_empty() {
        let count = snapshot.pending_marketplaces.len();
        format!(
            "{count} marketplace{} pending",
            if count == 1 { "" } else { "s" }
        )
    } else if !snapshot.marketplaces.is_empty() {
        let count = snapshot.marketplaces.len();
        format!("{count} marketplace{}", if count == 1 { "" } else { "s" })
    } else {
        format!("{} installed", snapshot.plugins.len())
    };
    lines.push(drawer_footer_row(
        Span::styled(summary, muted),
        InventoryPane::Plugins.slash_hint(),
        width,
        palette,
    ));

    apply_drawer_well(lines, width, palette)
}

fn drawer_spread_row(
    left: Vec<Span<'static>>,
    right: Vec<Span<'static>>,
    width: usize,
    palette: Palette,
) -> Line<'static> {
    let room = width.saturating_sub(DRAWER_GUTTER.width());
    let rail = Style::default().fg(palette.accent);
    let mut inner = spread(left, right, room);
    inner.spans.insert(0, Span::styled(DRAWER_GUTTER, rail));
    inner
}

fn drawer_footer_row(
    left: Span<'static>,
    slash: &str,
    width: usize,
    palette: Palette,
) -> Line<'static> {
    drawer_spread_row(
        vec![left],
        vec![Span::styled(slash.to_owned(), palette.keycap())],
        width,
        palette,
    )
}

fn apply_drawer_well(
    mut lines: Vec<Line<'static>>,
    width: usize,
    palette: Palette,
) -> Vec<Line<'static>> {
    let Some(bg) = palette.shows_bands().then_some(palette.background) else {
        return lines;
    };
    for line in &mut lines {
        for span in &mut line.spans {
            if span.style.bg.is_none() {
                span.style = span.style.bg(bg);
            }
        }
        let used = line.width();
        if used < width {
            line.spans.push(Span::styled(
                " ".repeat(width - used),
                Style::default().bg(bg),
            ));
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::script_card::ScriptCall;
    use crate::tool_cards::{ToolCallInput, ToolResultInput};
    use crate::tool_detail::ToolDetailSource;
    use std::sync::Arc;
    use wisp_protocol::events::{
        PendingProjectPlugin, PluginMcpServerSummary, PluginScope, SkillCatalogEntry,
    };

    fn done_tool_result(call_id: &str, name: &str) -> ToolResultInput {
        ToolResultInput {
            nested: crate::script_card::ScriptResult::default(),
            call_id: call_id.into(),
            name: name.into(),
            output_source_bytes: 2,
            output_source_lines: 1,
            output: "ok".into(),
            output_tail: None,
            output_projection_cut_mid_line: false,
            is_error: false,
            failure_code: None,
            retryable: false,
            recovery_hint: None,
            exit_code: Some(0),
            output_has_exit_status: false,
            before_text: None,
            created: false,
            summary: None,
            truncated: false,
            process_id: None,
            process_state: None,
            process_error: None,
            stdout: None,
            stdout_source_bytes: 0,
            stderr: None,
            stderr_source_bytes: 0,
            stdout_truncated: false,
            stderr_truncated: false,
            stdout_dropped_bytes: 0,
            stderr_dropped_bytes: 0,
            duration_ms: Some(10),
            started_at_ms: None,
            process_started_at_ms: None,
            process_ended_at_ms: None,
            edit_locations: Vec::new(),
            images: Vec::new(),
            image_parts: Vec::new(),
        }
    }

    fn skill_entry(name: &str, source: SkillSource) -> SkillCatalogEntry {
        SkillCatalogEntry {
            name: name.into(),
            description: format!("Description for {name}"),
            source,
        }
    }

    fn installed_plugin(
        plugin_id: &str,
        enabled: bool,
    ) -> wisp_protocol::events::InstalledPluginSummary {
        wisp_protocol::events::InstalledPluginSummary {
            plugin_id: plugin_id.into(),
            name: plugin_id.split('@').next().unwrap_or(plugin_id).into(),
            marketplace: "market".into(),
            version: Some("1.0.0".into()),
            description: String::new(),
            enabled,
            commit_sha: "abcdef012345".into(),
            skill_names: vec!["s1".into(), "s2".into()],
            command_names: vec!["c1".into()],
            mcp_server_names: Vec::new(),
            mcp_servers: Vec::new(),
            unsupported_hooks: Vec::new(),
            unsupported_agents: Vec::new(),
            unsupported_lsp: Vec::new(),
            diagnostics: Vec::new(),
            scope: PluginScope::User,
        }
    }

    #[test]
    fn loaded_skills_combine_done_tool_calls_nested_calls_and_slash_directives() {
        let mut state = UiState::unconfigured();
        state.skills.snapshot = Some(Arc::new(SkillCatalogSnapshot {
            entries: vec![
                skill_entry("wisp-development", SkillSource::PackageWisp),
                skill_entry("quality-gates", SkillSource::UserWisp),
                skill_entry("unused-skill", SkillSource::ProjectWisp),
                skill_entry("unused-skill-extra", SkillSource::ProjectWisp),
            ],
            commands: Vec::new(),
            diagnostics: Vec::new(),
            project_trusted: true,
        }));

        // Both live `/skill:` and history-replayed `skill /skill:` directives count.
        state
            .transcript
            .append_prompt("/skill:unused-skill-extra please check".into());
        state
            .transcript
            .append_prompt("skill /skill:unused-skill check diff".into());
        // Direct `skill` tool call with bounded_tool_arguments wrapping only counts after completion.
        state.transcript.observe_tool_call(ToolCallInput {
            call_id: "c1".into(),
            name: "skill".into(),
            arguments: crate::tool_cards::bounded_tool_arguments(
                "skill",
                &serde_json::json!({"name": "wisp-development"}),
            ),
            detail_source: ToolDetailSource::None,
        });
        assert_eq!(
            loaded_skill_names(&state, state.skills.snapshot.as_ref().unwrap()),
            vec!["unused-skill-extra", "unused-skill"]
        );
        state
            .transcript
            .observe_tool_result(done_tool_result("c1", "skill"));
        // Nested script call to `skill` using bounded_tool_arguments wrapping.
        state.transcript.observe_tool_call(ToolCallInput {
            call_id: "sub1".into(),
            name: "spawn_agent".into(),
            arguments: serde_json::json!({"task": "load quality-gates"}),
            detail_source: ToolDetailSource::None,
        });
        assert!(state.transcript.observe_script_call("sub1", |script| {
            script.call_ended(ScriptCall {
                call_id: "nested-1".into(),
                tool: "skill".into(),
                arguments: crate::tool_cards::bounded_tool_arguments(
                    "skill",
                    &serde_json::json!({"name": "quality-gates"}),
                ),
                state: ScriptCallState::Done,
                failure_code: None,
                auto_approved: true,
                approval_note: None,
                error: None,
                duration_ms: Some(12),
            })
        }));
        let loaded = loaded_skill_names(&state, state.skills.snapshot.as_ref().unwrap());
        assert_eq!(
            loaded,
            vec![
                "unused-skill-extra",
                "unused-skill",
                "wisp-development",
                "quality-gates"
            ]
        );

        let mut rows = PanelRows::new(60, Palette::default());
        inventory_section(
            &mut rows,
            &state,
            &SidePanel::default(),
            60,
            Palette::default(),
        );
        let rendered = rows
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("4/4 skills"), "{rendered}");
    }

    #[test]
    fn open_chip_on_no_bands_palette_uses_uniform_reversed_foreground() {
        let mut state = UiState::unconfigured();
        state.mcp.snapshot = Some(Arc::new(McpStatusSnapshot {
            servers: vec![McpServerSnapshot {
                name: "linear".into(),
                status: McpServerStatus::Disconnected,
                tool_names: Vec::new(),
                read_only_tool_names: Vec::new(),
                read_only_hint_tool_names: Vec::new(),
                error: None,
                launch: None,
                sign_in: None,
            }],
        }));
        let palette = Palette::default().for_depth(crate::color_depth::ColorDepth::Ansi16);
        assert!(!palette.shows_bands());
        let panel = SidePanel {
            inventory_drawer: Some(InventoryPane::Mcp),
            ..SidePanel::default()
        };
        let mut rows = PanelRows::new(48, palette);
        inventory_section(&mut rows, &state, &panel, 48, palette);
        for span in &rows.lines[0].spans {
            assert_eq!(span.style.fg, Some(palette.foreground), "{span:?}");
            assert!(
                span.style.add_modifier.contains(Modifier::REVERSED),
                "{span:?}"
            );
        }
    }

    #[test]
    fn chips_wrap_cleanly_at_narrow_width_and_render_all_drawers() {
        let mut state = UiState::unconfigured();
        state.mcp.snapshot = Some(Arc::new(McpStatusSnapshot {
            servers: vec![
                McpServerSnapshot {
                    name: "linear\x1b[31m".into(),
                    status: McpServerStatus::Connected,
                    tool_names: vec!["mcp__linear__list_issues".into()],
                    read_only_tool_names: Vec::new(),
                    read_only_hint_tool_names: Vec::new(),
                    error: None,
                    launch: None,
                    sign_in: None,
                },
                McpServerSnapshot {
                    name: "figma".into(),
                    status: McpServerStatus::Disabled,
                    tool_names: Vec::new(),
                    read_only_tool_names: Vec::new(),
                    read_only_hint_tool_names: Vec::new(),
                    error: None,
                    launch: None,
                    sign_in: None,
                },
            ],
        }));
        state.skills.snapshot = Some(Arc::new(SkillCatalogSnapshot {
            entries: vec![skill_entry("wisp-dev\u{202E}", SkillSource::PackageWisp)],
            commands: Vec::new(),
            diagnostics: Vec::new(),
            project_trusted: true,
        }));
        let mut pending_plugin = installed_plugin("acme@team", true);
        pending_plugin.mcp_servers = vec![PluginMcpServerSummary {
            name: "acme-mcp".into(),
            approved: false,
            launch: None,
            error: None,
        }];
        state.plugins.snapshot = Some(Arc::new(PluginsSnapshot {
            plugins: vec![
                installed_plugin("beautiful-rust@market", true),
                pending_plugin,
            ],
            pending_plugins: vec![PendingProjectPlugin {
                plugin_id: "repo-plug@team".into(),
                name: "repo-plug".into(),
                marketplace: "team".into(),
                marketplace_registered: false,
                marketplace_source_kind: None,
                marketplace_source: None,
                marketplace_ref: None,
                requires_confirmation: true,
                source_file: ".wisp/settings.json".into(),
            }],
            ..PluginsSnapshot::default()
        }));

        // Running MCP call boosts linear in the MCP chip & drawer.
        state.transcript.observe_tool_call(ToolCallInput {
            call_id: "m1".into(),
            name: "mcp__linear__list_issues".into(),
            arguments: serde_json::json!({}),
            detail_source: ToolDetailSource::None,
        });

        // At 40 inner cols, all 3 chips remain reachable by wrapping across 2 lines.
        let panel = SidePanel::default();
        let mut narrow = PanelRows::new(40, Palette::default());
        assert!(inventory_section(&mut narrow, &state, &panel, 40, Palette::default()).is_none());
        let narrow_text = narrow
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(narrow_text.contains("2 MCP ›"), "{narrow_text}");
        assert!(narrow_text.contains("1 skill ›"), "{narrow_text}");
        assert!(narrow_text.contains("2 plugins ⚠ 2 ›"), "{narrow_text}");
        assert_eq!(narrow.actions.len(), 3);

        // Each drawer renders sanitized names, domain summaries, and the slash footer action.
        for (pane, expected, footer) in [
            (InventoryPane::Mcp, "linear", Target::Mcp),
            (InventoryPane::Skills, "wisp-dev", Target::Skills),
            (InventoryPane::Plugins, "1 MCP pending", Target::Plugins),
        ] {
            let mut open = SidePanel {
                inventory_drawer: Some(pane),
                ..SidePanel::default()
            };
            let _ = &mut open;
            let mut rows = PanelRows::new(48, Palette::default());
            let span = inventory_section(&mut rows, &state, &open, 48, Palette::default());
            assert!(span.is_some());
            let body = rows
                .lines
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(body.contains(expected), "{pane:?}\n{body}");
            assert!(
                !body.contains('\x1b') && !body.contains('\u{202E}'),
                "{body}"
            );
            assert_eq!(
                rows.actions.last().unwrap().action,
                PanelAction::Open(footer)
            );
        }
    }
}
