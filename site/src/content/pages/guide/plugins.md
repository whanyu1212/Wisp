---
title: Plugins
description: Install and manage Claude Code marketplace plugins with bundled skills, prompt commands, confirmation-gated MCP servers, and trust-gated project declarations.
route: guide/plugins.html
section: using
order: 12
layout: docs
listed: true
searchable: true
---

# Plugins

Wisp supports portable Claude Code marketplace plugins (`.claude-plugin/marketplace.json`,
`.agents/plugins/marketplace.json` fallback, and `.claude-plugin/plugin.json`) across the CLI,
JSONL-RPC backend, and Rust TUI.

Install from a GitHub repository (`owner/repo`), HTTPS/SSH Git URL, or local directory:

```text
/plugin marketplace add morganlinton/BeautifulRust
/plugin install beautiful-rust@beautiful-rust
```

Or run the same flow from your shell:

```bash
wisp plugin marketplace add morganlinton/BeautifulRust
wisp plugin install beautiful-rust@beautiful-rust
```

## What plugins can bundle

- **Skills (`skills/*/SKILL.md`):** Discovered into the live Agent Skills catalog and refreshed
  automatically when plugins are installed, updated, enabled, disabled, or uninstalled. Plugin
  skills use canonical `<plugin>:<name>` names (plus an unprefixed `<name>` alias when unique) and
  sit between user skills and Wisp's built-in package skills in precedence. See
  [Agent Skills](skills.md).
- **Prompt slash commands (`commands/*.md`):** Exposed as `/<plugin>:<command> [args]` (and an
  unprefixed `/<command>` alias when unique) across the CLI, RPC, and TUI composer completion.
  Markdown command templates expand `$ARGUMENTS` and positional `$1..$N` arguments before sending the
  prompt.
- **MCP servers (`.mcp.json` and inline `mcpServers`):** Server commands, URLs, and environments
  support `${CLAUDE_PLUGIN_ROOT}`, `${CLAUDE_PLUGIN_DATA}`, and `${CLAUDE_PROJECT_DIR}` variable
  substitution. Bundled MCP servers are **never auto-started** on install or update—you must
  explicitly inspect and confirm the exact launch command or URL before Wisp starts them, and
  re-confirm if a plugin update changes a server's launch settings.
- **Unsupported components (`hooks/hooks.json`, `agents/*.md`):** Shell/HTTP/prompt lifecycle hooks
  and custom subagent persona definitions are not executed. Wisp records clear diagnostics on install
  and status checks rather than silently ignoring or partially emulating them.

## Interactive `/plugin` manager in the TUI

Run `/plugin` in the Rust TUI (or select it from slash completion) to open a three-tab overlay:

| Tab | Actions |
|---|---|
| `1 Installed` | `e` enable/disable, `u` update selected, `U` update all, `d` uninstall, `m` manage MCP approvals, `i` install by specifier |
| `2 Discover` | Browse plugins from registered marketplaces and project declarations; `Enter` installs, `a` adds a marketplace |
| `3 Marketplaces` | `a` add marketplace (`owner/repo`, Git URL, or local path), `u` update selected, `U` update all, `d` remove |

Press `1`–`3`, `Tab`, `←`/`→` to switch tabs, `↑`/`↓` to navigate rows, `r` to refresh, and `Esc` to
close. Changes refresh live TUI slash completions, bundled skills, and command dialogs without
restarting.

You can also run direct slash subcommands from the composer:

```text
/plugin list [--enabled-only]
/plugin marketplace add SOURCE [--name NAME] [--ref REF]
/plugin marketplace list
/plugin marketplace update [NAME]
/plugin marketplace remove NAME [--force]
/plugin install SPEC
/plugin uninstall SPEC [--purge-data]
/plugin enable SPEC
/plugin disable SPEC
/plugin update [SPEC]
/plugin mcp approve SPEC [SERVER]
```

Use `/<plugin>:<command> [args]` to invoke a plugin's prompt slash command.

## CLI workflow

Outside the TUI, `wisp plugin` manages marketplaces, user-installed plugins, MCP server approvals,
and project-scoped plugin syncing:

```bash
wisp plugin marketplace add owner/repo [--name NAME] [--ref REF]
wisp plugin install plugin-name@marketplace [--yes]
wisp plugin list [--enabled-only]
wisp plugin update [SPEC] [--yes]
wisp plugin mcp list [SPEC]
wisp plugin mcp approve SPEC [SERVER] [--yes]
wisp plugin mcp revoke SPEC [SERVER]
wisp plugin project status
wisp plugin project sync [--yes]
```

See [CLI: Plugins](../reference/cli.md#plugins) for the complete command table and flags.

## Trust-gated project-scoped plugins

Repositories can declare marketplaces and plugin enablement in `.claude/settings.json` or
`.wisp/settings.json` (`.wisp/settings.json` overrides `.claude/settings.json` on matching keys):

- `extraKnownMarketplaces`: names and sources (`github`, `git`, `directory`) for project
  marketplaces.
- `enabledPlugins`: `"<plugin>@<marketplace>": true | false` overrides for user-installed or
  project-local plugins.

Wisp enforces strict fail-closed trust boundaries:

- **Untrusted projects:** Project declarations are ignored without touching repository files until
  you grant project trust.
- **Trusted projects:** Contained repo-local directory marketplaces and plugins become active after
  symlink and path-containment checks. Remote project marketplaces and remote plugin installs stay
  pending until you explicitly confirm fetching them via `wisp plugin project sync` or the `/plugin`
  overlay.
- **Project MCP approvals:** Bundled MCP servers on project-local plugins still require per-project
  launch confirmation and are stored under user-owned `~/.wisp/plugins/`, never inside the
  repository.

## Storage and safety

User-level marketplaces, installed plugin records, symlink-free materialized snapshots, persistent
data directories, and per-project MCP approvals live under `~/.wisp/plugins/`:

- `~/.wisp/plugins/marketplaces.json` — registered marketplaces and pinned commit SHAs
- `~/.wisp/plugins/installed.json` — installed plugin state and approved MCP server launch hashes
- `~/.wisp/plugins/cache/<marketplace>/<plugin>/<rev>/` — materialized immutable snapshots
- `~/.wisp/plugins/data/<id>/` — persistent `${CLAUDE_PLUGIN_DATA}` storage preserved across updates
  (deleted only when uninstalling with `--purge-data`)
