//! Independently foldable inventories in the Session panel.

use std::collections::HashSet;

use ratatui::style::{Color, Style};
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

#[derive(Clone, Copy, Default)]
struct McpServerActivity {
    calls: usize,
    active: bool,
}

struct PluginMetrics {
    installed: usize,
    warning_count: usize,
}

pub(super) fn inventory_section(
    rows: &mut PanelRows,
    state: &UiState,
    panel: &SidePanel,
    width: usize,
    palette: Palette,
) {
    if width < 7 {
        return;
    }
    let inventory = |rows: &mut PanelRows,
                     section,
                     title: &str,
                     count: String,
                     warnings: usize,
                     status: Option<Span<'static>>| {
        let mut summary = vec![Span::styled(count, Style::default().fg(palette.muted))];
        if warnings > 0 {
            summary.push(Span::styled(
                format!(" ⚠ {warnings}"),
                Style::default().fg(palette.warning),
            ));
        }
        if let Some(status) = status {
            summary.push(status);
        }
        let room = width.saturating_sub(title.width() + 1);
        if summary.iter().map(Span::width).sum::<usize>() > room {
            // Preserve the status before the total and any optional shortcut.
            summary.remove(0);
        }
        let header = spread(
            vec![heading(title, palette)],
            clip_spans(summary, room),
            width,
        );
        rows.disclosure(section, vec![header], panel.is_open(section, false))
    };
    let muted = Style::default().fg(palette.muted);
    let warning = Style::default().fg(palette.warning);
    let refresh = |loading: bool, failed: bool, command: &str| {
        if loading {
            Some(Span::styled(" Loading…", muted))
        } else if failed {
            let text = if width >= 34 {
                format!(" Unavailable · {command}")
            } else {
                " Unavailable".into()
            };
            Some(Span::styled(text, warning))
        } else {
            None
        }
    };
    let status = refresh(state.mcp.loading(), state.mcp.error.is_some(), "/mcp");
    if let Some(snapshot) = state
        .mcp
        .snapshot
        .as_deref()
        .filter(|s| !s.servers.is_empty())
    {
        let status = status.or_else(|| mcp_status(snapshot, palette, width));
        if inventory(
            rows,
            Section::Mcp,
            "MCP",
            snapshot.servers.len().to_string(),
            0,
            status,
        ) {
            let activity = collect_mcp_activity(state, snapshot);
            drawer(
                rows,
                mcp_drawer_lines(snapshot, &activity, width, palette),
                Target::Mcp,
            );
        }
    } else if let Some(status) = status {
        status_row(rows, Section::Mcp, "MCP", status, width, Target::Mcp);
    }

    let status = refresh(
        state.skills.loading(),
        state.skills.error.is_some(),
        "/skills",
    );
    if let Some(catalog) = state.skills.snapshot.as_deref()
        && (!catalog.entries.is_empty()
            || !catalog.diagnostics.is_empty()
            || !catalog.project_trusted)
    {
        let loaded = loaded_skill_names(state, catalog);
        let total = catalog.entries.len();
        let count = if loaded.is_empty() {
            total.to_string()
        } else {
            format!("{}/{total}", loaded.len())
        };
        let status = status
            .or_else(|| (!catalog.project_trusted).then(|| Span::styled(" Awaiting trust", muted)));
        if inventory(
            rows,
            Section::Skills,
            "Skills",
            count,
            catalog.diagnostics.len(),
            status,
        ) {
            drawer(
                rows,
                skills_drawer_lines(catalog, &loaded, width, palette),
                Target::Skills,
            );
        }
    } else if let Some(status) = status {
        status_row(
            rows,
            Section::Skills,
            "Skills",
            status,
            width,
            Target::Skills,
        );
    }

    let status = refresh(
        state.plugins.pending(),
        state.plugins.error.is_some(),
        "/plugin",
    );
    if let Some(snapshot) = state.plugins.snapshot.as_deref() {
        let metrics = collect_plugin_metrics(snapshot);
        if (metrics.installed > 0 || metrics.warning_count > 0 || status.is_some())
            && inventory(
                rows,
                Section::Plugins,
                "Plugins",
                metrics.installed.to_string(),
                metrics.warning_count,
                status,
            )
        {
            drawer(
                rows,
                plugins_drawer_lines(snapshot, width, palette),
                Target::Plugins,
            );
        }
    } else if let Some(status) = status {
        status_row(
            rows,
            Section::Plugins,
            "Plugins",
            status,
            width,
            Target::Plugins,
        );
    }
}

/// Without a snapshot there is no drawer to fold. Enter goes straight to the manager.
fn status_row(
    rows: &mut PanelRows,
    section: Section,
    title: &str,
    status: Span<'static>,
    width: usize,
    target: Target,
) {
    let line = spread(
        vec![Span::raw("  "), heading(title, rows.palette)],
        vec![status],
        width + 2,
    );
    rows.section(section, vec![line]);
    rows.action(0, PanelAction::Open(target));
}

fn mcp_status(
    snapshot: &McpStatusSnapshot,
    palette: Palette,
    width: usize,
) -> Option<Span<'static>> {
    let mut disconnected = 0;
    let mut unavailable = 0;
    let mut connecting = 0;
    for server in &snapshot.servers {
        match server.status {
            McpServerStatus::Disconnected => disconnected += 1,
            McpServerStatus::Unavailable => unavailable += 1,
            McpServerStatus::Connecting => connecting += 1,
            McpServerStatus::Connected | McpServerStatus::Disabled => {}
        }
    }
    let offline = unavailable + disconnected;
    let color = if offline > 0 {
        palette.warning
    } else {
        palette.muted
    };
    let summary = match (offline, connecting) {
        (0, 0) => return None,
        (0, n) => format!("{n} Connecting"),
        (n, 0) if unavailable == 0 => format!("{n} Disconnected"),
        (n, 0) if disconnected == 0 => format!("{n} Unavailable"),
        (n, 0) => format!("{n} offline"),
        (n, m) if width < 34 => format!("{n} off · {m} loading"),
        (n, m) => format!("{n} off · {m} connecting"),
    };
    let status = if width >= 34 {
        format!(" · {summary} · /mcp")
    } else {
        format!(" {summary}")
    };
    Some(Span::styled(status, Style::default().fg(color)))
}

fn drawer(rows: &mut PanelRows, lines: Vec<Line<'static>>, target: Target) {
    let mut lines = lines.into_iter();
    if let Some(footer) = lines.next_back() {
        for line in lines {
            rows.push(line, None);
        }
        rows.push(footer, Some(PanelAction::Open(target)));
    }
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
        "/mcp",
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
    lines.push(drawer_footer_row(footer_left, "/skills", width, palette));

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
        "/plugin",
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
            prerequisites: None,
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

        let mut rows = PanelRows::new(Palette::default());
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
        assert!(rendered.contains("4/4"), "{rendered}");
    }

    #[test]
    fn focused_inventory_reverses_without_bands() {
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
        let mut panel = SidePanel::default();
        panel.set_open(Section::Mcp, true);
        let mut rows = PanelRows::new(palette);
        inventory_section(&mut rows, &state, &panel, 48, palette);
        mark_focus(&mut rows.lines, &rows.actions[0], 50, palette);
        for span in &rows.lines[0].spans {
            assert_eq!(span.style.fg, Some(palette.foreground), "{span:?}");
            assert!(
                span.style.add_modifier.contains(Modifier::REVERSED),
                "{span:?}"
            );
        }
    }

    #[test]
    fn narrow_inventories_open_independently() {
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

        // Each heading occupies one row even at narrow widths.
        let panel = SidePanel::default();
        let mut narrow = PanelRows::new(Palette::default());
        inventory_section(&mut narrow, &state, &panel, 40, Palette::default());
        let narrow_text = narrow
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let narrow_text = narrow_text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(narrow_text.contains("MCP 2"), "{narrow_text}");
        assert!(narrow_text.contains("Skills 1"), "{narrow_text}");
        assert!(narrow_text.contains("Plugins 2 ⚠ 2"), "{narrow_text}");
        assert_eq!(narrow.actions.len(), 3);

        // Each drawer renders sanitized names, domain summaries, and the slash footer action.
        for (pane, expected, footer) in [
            (Section::Mcp, "linear", Target::Mcp),
            (Section::Skills, "wisp-dev", Target::Skills),
            (Section::Plugins, "1 MCP pending", Target::Plugins),
        ] {
            let mut open = SidePanel::default();
            open.set_open(pane, true);
            let mut rows = PanelRows::new(Palette::default());
            inventory_section(&mut rows, &state, &open, 48, Palette::default());
            assert!(rows.span(pane).is_some());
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
                rows.actions
                    .iter()
                    .filter(|hit| hit.section == pane)
                    .next_back()
                    .unwrap()
                    .action,
                PanelAction::Open(footer)
            );
        }
    }
}
