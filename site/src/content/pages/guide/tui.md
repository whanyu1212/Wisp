---
title: TUI basics
description: Work in Wisp's Rust terminal workspace—editing turns, per-turn /diff, Session | Files side panel, local ! shell, docked approvals, and live steering.
route: guide/tui.html
section: using
order: 4
layout: docs
listed: true
searchable: true
navGroup: Terminal UI
capture: welcome
---

# TUI basics {#tui}

`wisp` launches the Rust terminal workspace over Wisp's shared Python RPC runtime:

```bash
wisp
```

Jump to a focused TUI page for full command and key tables:

- [TUI keys and keybindings](./tui/keybindings.md) — Keyboard shortcuts, composer editing keys, external editor (`Ctrl+O`), and `tui_keybindings` customization.
- [TUI commands](./tui/commands.md) — Slash commands, `/connect`, `/model`, `/permissions`, `/codemode`, `/subagents`, `/mcp`, and side-by-side browsing with `terminal-browser`.
- [TUI sessions and scrollback](./tui/sessions.md) — Inline and working-tree `/diff`, tool detail browsing (`F6`), `/resume`, `/tree`, `/cd`, mouse controls, and prompt history.

## An editing turn in the workspace {#rust-tui}

Start Wisp in a project (`wisp`, `wisp tui`, or `wisp --mode tui`). On an empty session, the
welcome card lets you pick `Connect a provider`, `Resume a session`, `Browse commands`, or
`Mention a project file` with arrows or a click; start typing at any time to write directly in the
composer.

When you ask Wisp to make a change, the workspace keeps the turn readable end to end:

- **Composer and live transcript:** A `›` marks the start of the draft. The composer uses a subtle background where supported. Assistant Markdown streams into a
  `100`-column reading measure while code blocks and tables use the full transcript width, with
  clickable OSC 8 file paths and `http`/`https` links. A `▎` marks your prompt and `✦ Wisp` introduces the reply.
  A thin line connects the work in progress to its live status and clears when the run ends.
- **Terminal math:** Assistant prose supports `\(…\)`, `\[…\]`, `$…$` and `$$…$$` for common
  fractions, roots, Greek letters, sums and simple super/subscripts. A standalone display fraction
  stacks when it fits and uses a slash in narrow panes. Unsupported commands stay literal.
  Code is left alone and `Alt+Y` copies the original Markdown. No TeX installation is needed.
- **Calm stream pacing:** Providers deliver tokens in uneven bursts, so Wisp reveals text at a
  steady word pace and holds back unfinished inline Markdown markers (like `**bold**`, `` `code` ``,
  table rows, or code fences) until complete. That prevents jitter and raw syntax flashes, then
  flushes immediately on pauses, tool cards, or turn completion (`WISP_TUI_STREAM_PACING=0` disables
  pacing).
- **Truthful tool labels:** Each action starts with a status mark: `•` done, `✓` a test or check
  that exited successfully, `?` awaiting approval, `✗` failed, `⊘` denied or cancelled, or a
  spinner while running. The label describes what happened, for example `Searched for files matching “*.rs” in src`,
  `Searched text for “TODO” in src`, or `Edit failed: src/main.rs · stale input`. A successful
  write shows `Created` for a new file, `Edited` for a confirmed modification, and `Wrote` when
  the contents are unchanged or the available history cannot establish a change.
  `Proposed disabling MCP server linear` describes a request; it leaves the outcome open.
  Consecutive reads, repeated commands and repeated MCP calls can share an expandable row.
  Codemode scripts and subagent delegations keep their task title
  and nested call counts (`F6` + `→` or a click expands any card; `Enter` opens full detail).
- **Per-turn change summary and `delta`-style `/diff` (`Alt+G`):** Low previews the latest
  retained edit during a run. Medium shows compact inline previews, and High shows the full
  retained diff.
  At any verbosity, press `F6`, select an edit or write with `Tab`, and press `Enter` to
  review its retained before/after diff. The turn summary shows
  successful edits (`+N −M in K files · 41s`). A failed or cancelled turn starts its summary
  with `✗ Failed` or `⊘ Cancelled`, even when some edits succeeded. Press `Alt+G` to review the
  latest editing turn, or click / press `Enter` on an earlier change summary to open `/diff`
  filtered to the files touched in that turn—showing each file's
  cumulative working-tree diff against `HEAD` with hunk headers, syntax and word-level highlights,
  folded unchanged regions, and side-by-side split view on wide terminals. Run `/diff` directly for
  the full working tree against `HEAD`.
- **Status line:** One row below the draft shows the model and reasoning effort, permission
  scope, context usage and relevant keys. `plan` appears in Plan mode. When space is tight,
  `edits/session` and `cmds/session` identify temporary permissions. The Git branch and folder
  appear when they fit. Wide layouts show session cost here or in the docked Session panel.
  The footer skips a duplicate context percentage while the same reading is visible in the panel.
  It keeps the warning when the window fills up. Use `/context` for token and cost details.
  Activity and elapsed time appear above the draft during a run.
- **Notices:** Messages appear below the draft or in the status line on short
  screens. From the composer, press `Ctrl+G` then `h` to read recent notices, newest first.
  Wisp keeps up to 12 in memory and clears them when it replaces the transcript.

## Docked approvals and project trust

Read-only tools run immediately. When Wisp proposes a file edit, shell command, or MCP mutation, an
approval panel docks above the footer in place of the composer—keeping the conversation visible and
your draft intact:

- **Inline previews:** `edit` shows proposed replacements, `write` shows proposed content, and
  `bash` shows the command and any requested working directory. Other tools show an argument
  preview. Previews can be shortened.
- **Inspect request:** Press `i` or click **Inspect** to read the command and arguments,
  proposed edits, or file contents. Use `↑` / `↓`, `Page Up` / `Page Down`, or the mouse wheel
  to scroll. Wisp flags details it couldn't retain. Approval keys are inactive here. Press
  `Esc` to return to the pending decision with your draft intact.
- **Deny with feedback:** Press `f` or click **Feedback** to explain why you’re denying a call.
  Press `Enter` to deny and send the reason to the agent, or `Esc` to discard the reason and go
  back. Your draft and attachments stay intact. The reason becomes part of the session history
  and doesn’t change permissions. At the approval prompt, `n` or `Esc` still denies immediately.
- **Why Wisp paused:** The panel shows the reason for this request, including feedback from
  command review. **Outside sandbox** (**No sandbox** on narrow screens) means approval would
  run the command as your user without Seatbelt. Press `Ctrl+G` to read a clipped explanation.
- **Allow once or deny:** Press `1` / `y` to allow this call, or `n` / `Esc` to deny. You can
  also click a choice or select it with `↑` / `↓` and press `Enter`. Nothing is selected by
  default. `Ctrl+G` shows the keys for the current request.
- **Non-shell tools:** When offered, `2` / `t` allows the named tool for the rest of the session,
  not just for the displayed file or arguments. Mandatory confirmations only offer Confirm and Deny.
- **Shell commands:** Wisp never offers blanket access to `bash` in the prompt. For eligible
  simple commands, `2` / `p` saves the displayed prefix for this project. Matching commands run
  without another prompt and outside the sandbox, even in Ask mode. Widen the terminal if the prefix does not fit.
  The deny digit is `3` when a grant is offered and `2` otherwise.
- **Project defaults:** Use `/permissions` to revoke saved prefixes or choose `Ask`, `Auto edits`,
  macOS `Auto commands`, or `YOLO`. See [TUI commands: Permissions](./tui/commands.md#permissions).

Project trust uses the same docked panel (`y` trust, `n` deny, keyboard-only) and stays separate
from per-call tool approval.

## Side panel and keyboard shortcuts {#side-panel}

The session name stays at the top. The **`Session`** and **`Files`** tabs sit at the bottom
right. Click a tab to open that view, or click the active tab or `×` to close it.
Below 60 columns the tabs use a separate row if there is space. At minimum height use
`Ctrl+P` to show or hide the panel.
Press `F8` to move keyboard focus into it. The active tab changes colour and the panel border
lights up. Use `[` / `]` to switch tabs, `f` to expand the active view and `Esc` to return to
your draft.

At `148` columns or more, the panel docks beside the transcript. Session uses `40` columns.
Files and the timeline grow from `44` to `76` columns as space allows. Drag the left edge to
set a width for all views, or double-click it to restore automatic sizing. Narrower terminals
open the panel as a `44`-column overlay.

- **`Session`** shows pending approvals first, followed by checks and changed files.
  Select a failed tool to inspect its transcript card. Select a filename or its directory to open
  the diff. A partial snapshot is marked, and line totals appear only when all counts are known.
  The Context gauge shows token usage. Expand Context
  for a breakdown, or Performance for speed and cache data. Queue, MCP, Skills and Plugins
  expand independently. Loading, connection failures and warnings appear in the relevant
  section. Expand MCP for individual server states. Empty sections disappear.
  Click a heading or press `Enter` to fold or unfold it. `↑` / `↓` move between rows,
  `Tab` / `Shift+Tab` jump between sections and `←` / `→` fold or unfold the current section.
  Wisp remembers your choices in `~/.wisp/tui.json`. The codemode indicator sits beside the
  tabs when it fits. Open `/codemode` to inspect the full setting. `Ctrl+T` opens `/tree`. Press `t` (or
  expand with `f`) to open the **parallel turn and subagent swimlane waterfall timeline**, showing
  wall-clock Gantt spans for parallel tool batches, nested subagent calls, and codemode scripts.
  Use `<` and `>` to change turns. Press `g` or click the heading to jump to that turn in the transcript.
- **Checks** in Session tracks recognized test, lint, type-check and build commands for the
  latest turn. Select a row to open its command and retained output. When a failed command
  runs again in the same working directory, each attempt stays selectable. Only a confirmed
  successful exit earns **Passed on rerun**. A cancelled or inconclusive retry leaves the
  failure open. Overlapping calls, background launches and calls without a known working
  directory stay separate. The closing transcript row shows the same passed count when it fits.
- **`Files`:** Session-touched files above a lazy-loaded project file tree with Git status and
  Material Design icons (use a [Nerd Fonts](https://www.nerdfonts.com/) v3 Mono font). Click a file
  or press `Enter` for a read-only inline preview, press `e` to open it in `$VISUAL` / `$EDITOR` /
  `vi` (returning with an updated preview on save), `/` for a project-wide filename filter, and `r`
  to refresh.
- **Shortcuts:** Press `Ctrl+G` then `k` from the
  composer. Expand groups with `Enter`, or press `/` and filter by action or key. The reference
  shows your configured bindings. With the reference focused on a wide terminal, press `Ctrl+C`
  or click the composer to keep writing with the reference beside the conversation. On narrow
  terminals the reference opens as an overlay.
  `Esc` clears the filter, then closes the reference and returns to your draft.

For side-by-side browsing in split-capable terminals and system-browser fallback, see
[Browsing with terminal-browser](./tui/commands.md#browsing-with-terminal-browser).

## Local shell mode (`!`) and background processes

Prefix a composer line with `!` to run a shell command locally without spending a model turn:

```text
!git status
!uv run pytest tests/docs
```

Output renders inline with a `local · Alt+S to attach` footer—your local runs are **not** sent to
the model automatically. Press `Alt+S` to attach that command's output as a `[! …]` chip on your
next prompt (or press `Alt+S` again, or `Backspace` on an empty draft, to detach it).

Press `Ctrl+B` to move a running command to the background. While background commands run,
Wisp shows their count below the composer when there is room, even with the panel docked.
The current turn's activity stays above the composer. Click the count or press `↓` from an
empty composer to open **Background tasks**. You can also use `/ps` to inspect running or
recently ended commands and subagents. Press `Esc` to return to your draft.

Select a subagent to jump to its transcript card. Select a command and press `Enter` to see
its output. Click **f expand** or press `f` for a read-only view of the retained output.
Use `↑` / `↓` or Page Up / Page Down to scroll, `End` to follow new output, and `Esc` to return.
In the compact peek, `Enter` jumps to the transcript card and `x` then `y` stops the process.

## Steering and follow-ups {#steering-and-follow-ups}

The composer shows `Steer Wisp…` during an active run. The submit keys have different effects.

- `Alt+Enter` sends a **steering** message injected at the next safe request boundary (after the current
  tool batch finishes).
- `Enter` queues a **follow-up** message for when the current run would otherwise stop.
- `Alt+Up` pops the newest queued steering or follow-up message back into your draft (and recovers
  failed submissions).
- `Escape` or `Ctrl+C` cancels the active run without discarding queued messages.

Run `/queue` (or bind `queue.manage` in `tui_keybindings`) to inspect both queues, switch drain
modes (**One at a time** vs. **All** per boundary), restore the newest item from a specific queue,
or clear queues with confirmation. Queues are process-local and validated with snapshot tokens so
stale edits never drop a newer message.

## Completions and the file picker {#completions-and-the-file-picker}

<div id="project-file-references"></div>

- Type `/` to filter slash commands and `/skill:` entries inline; `Tab` or `Enter` accepts.
- Type `@` at a word boundary (while idle or streaming) to open the composer-anchored file picker
  in fuzzy mode (`@rust_launcher` matches `src/wisp/cli/native_tui/rust_launcher.py`). Press `Tab`
  to switch between fuzzy search and a collapsible project tree (`Left`/`Right` collapse/expand,
  `Enter` inserts `@path` or `@"path with spaces"`). Wisp inserts the path reference rather than
  inlining file contents, and respects `protected_paths`.

The composer also highlights recognized commands, project paths, and basic Markdown structure as a
presentation aid while keeping the exact raw text editable.

### Large pastes {#rust-large-pastes}

Pastes over 2,000 characters fold into a compact numbered marker showing character, line, and byte
counts so surrounding text stays easy to edit. Moving into or editing at a marker expands it first;
submission, steering, history search, and queue recovery always use the exact raw text, and markers
are never written into session history.

## Themes, verbosity, and appearance

- `/theme` opens a live preview. Use ↑ and ↓ to browse families, ← for light and → for dark.
  Enter saves the preview and Esc restores your previous choice. Wisp starts in Ember Dark
  unless you have a saved theme.
- Every family has both modes. Choose Ember, Vapor, Glass, Orchid, Storm, Grove, Wave, Paper,
  Dawn, GitHub, Solarized, Dali, Gruvbox, or Babbage. Glass keeps your terminal background,
  so choose the mode that matches it.
- Select a pair directly with `/theme ember light` or `/theme github dark`. Without a mode,
  Paper and Dawn open in light and the other families open in dark. Bind `theme.toggle` in
  `tui_keybindings` to switch modes within your current family.
- `/logo [name]` previews or selects a startup logo. The default, Wisp Braille, shows a
  pearl lighting up as a flame forms around it over two seconds. Start typing to skip the
  animation. Wisp remembers your choice of Wisp Braille, Classic WISP, Adal Braille,
  Adal Mark Braille, or Random. Use `/logo wisp-braille` to restore the default.
- `/verbosity [low|medium|high]` switches transcript detail live without touching saved history.
  Wisp keeps your saved choice across sessions.
  - `low` (default) combines consecutive successful actions, including edits and passed checks,
    into one expandable row: `Edited 2 files · Ran 7 commands · Read 1 file, 1 search`.
    Repeated edits and writes to one file count once per group, as do repeated reads of one file.
    `+4 more` means four counted items did not fit. Open the row with `F6` and `Enter`, select
    an edit with `Tab` and press `Enter` to [review the diff](tui/sessions.md).
    Missing files and simple empty searches can join the summary. A failed command shows one
    diagnostic line. The latest
    retained edit gets up to three rows of code while Wisp works, then folds when the run ends.
    Completed thoughts stay hidden.
    When a successful turn ends with a clear answer, **Activity** folds progress updates and
    the tools they called into one row. Your prompt, Wisp’s answer and the turn totals stay
    visible. Click the row or use `F6` and `Tab` to select it, then `Enter` to toggle it
    (`→` opens and `←` closes). Reopening preserves the groups you expanded. Search and
    jumps to individual checks or edits open the containing activity. Unresolved failures,
    pending approvals, background launches, cancelled runs and incomplete history keep their
    separate rows.
  - `medium` groups exploration calls and shows compact diff previews. Failed commands can
    show up to three diagnostic lines. Turn summaries
    add tool counts. When settings change, the summary shows the mode and, for editing turns,
    the model and reasoning effort.
  - `high` opens successful exploration groups by default. You can still collapse them.
    Thoughts, `bash` output, and full retained diffs expand inline. Summaries repeat the settings
    and include streaming speed and the final reply's cost when available.

Turn summaries stay on one line. As the transcript narrows, Wisp drops extra details first,
then shortens file counts (`3f` means three files). In Low, consecutive attempts at the same
foreground command in the same directory can share a row such as `✓ Passed after 2 retries · cargo test`.
Wisp waits for exit 0. An intervening edit or reply separates the attempts while Wisp works.
After completion, a verified check that passed on rerun can join the turn’s activity even
across edits. Wisp requires the same command and directory, with the rerun starting after
the failure in the same turn. Open the activity to inspect each attempt, or switch to
Medium or High. Folding leaves the agent's tool results and saved session history unchanged.

Local presentation preferences save atomically to `~/.wisp/tui.json` (never `settings.json`, RPC,
or session files). Set `NO_COLOR` for contrast-safe monochrome rendering. For `WISP_TUI_*`
environment variables (`WISP_TUI_COLORS`, `WISP_TUI_IMAGES`, `WISP_TUI_MOTION`, `WISP_TUI_NOTIFY`,
`WISP_TUI_MOUSE`, `WISP_TUI_STREAM_PACING`), `tmux` notes, and exact layout/paste thresholds, see
[Environment variables: Terminal UI rendering, compatibility, and limits](../reference/environment.md#terminal-ui-rendering-compatibility-and-limits).

## Modes {#modes}

- **`/plan`** switches future prompts in this process to read-only planning mode (`write`, `edit`,
  `bash`, and non-read tools stay unavailable). Use **`/build`** to return to editing. Mode is not
  persisted in session JSONL.
- **`/new`** preserves the current session for `/resume`, clears the screen, and starts a fresh
  session lazily while keeping your provider, model, effort, mode, permissions, and trust settings.

## Flags and availability {#flags-and-renderers}

```bash
wisp tui --continue
wisp tui --resume <session-id-prefix>
wisp tui --no-all-tools                  # opt-in tool filter instead of the full registry
wisp tui --yes                           # auto-approve mutating/command tools for this run
wisp --mode tui --provider anthropic     # top-level flags such as --provider and --model work
```

Native wheels for macOS arm64 and Linux glibc 2.28+ x86_64 bundle `wisp-tui` alongside the Python
backend. Pure-wheel installs keep print, JSON, and RPC modes, and report how to obtain a
native wheel or build a matching Rust binary when launched interactively. From a source checkout,
build the binary and set its absolute path in `WISP_RUST_TUI_BINARY`—see
[Development setup](../contributing/development.md#rust-tui-scaffold) and
[Rust terminal frontend boundary](../architecture/rust-tui-boundary.md#subsystem-ownership).

### Provider-native web search {#provider-native-web-search}

Run `/search`, `/search on`, or `/search off` while idle to toggle provider-native web search for
the current session (set `web_search` in `~/.wisp/settings.json` or `WISP_WEB_SEARCH` for a
persistent default). This does not affect separate MCP search servers such as Exa. Google Search
grounding is not yet supported. Replies that used provider search show bounded source titles/hosts
and mark cost as `cost ≥…` to indicate provider search fees are excluded.

### Updates {#rust-updates}

`/update`, `/update check`, and `/update install` display update instructions without leaving your
draft. Quit Wisp and run `wisp update --check` or `wisp update` in your shell for persistent
`uv tool` installations; source checkouts should pull and rebuild the matching Rust binary per
[Development setup](../contributing/development.md#rust-tui-scaffold).

<section class="moved-tui-sections" data-pagefind-ignore="" aria-label="Moved TUI sections"><strong id="more-tui-tasks" class="eyebrow">Topics on dedicated TUI pages</strong><ul><li id="rust-keybinding-preferences"><a data-tui-destination="" href="/Wisp/guide/tui/keybindings.html#keybinding-preferences">Keybinding preferences</a></li><li id="keybindings"><a data-tui-destination="" href="/Wisp/guide/tui/keybindings.html#keybindings">Keybindings</a></li><li id="slash-commands"><a data-tui-destination="" href="/Wisp/guide/tui/commands.html#slash-commands">Slash commands</a></li><li id="managing-mcp-servers"><a data-tui-destination="" href="/Wisp/guide/tui/commands.html#managing-mcp-servers">Managing MCP servers</a></li><li id="context-skills-and-mcp-browsers"><a data-tui-destination="" href="/Wisp/guide/tui/commands.html#context-skills-and-mcp-browsers">Context, skills, and MCP browsers</a></li><li id="resuming-long-sessions"><a data-tui-destination="" href="/Wisp/guide/tui/sessions.html#resuming-long-sessions">Resuming long sessions</a></li><li id="prompt-history"><a data-tui-destination="" href="/Wisp/guide/tui/sessions.html#prompt-history">Prompt history</a></li></ul></section>
