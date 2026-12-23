# Documentation TUI captures

## Real-session screenshots

The homepage Editing tab uses `tui-session-editing.png`, a real Vapor session from
`v0.16.12` on November 28, 2026. It shows an editing turn with inline diffs, codemode, a browser
thumbnail, the Session timeline, and telemetry. Keep the full 3404 × 1946 workspace without
window chrome and review any replacement for private content. The capture scripts leave this
user-supplied image untouched.

## Synthetic captures

These are static captures of Wisp's **production TUI draw path**, rendered from deterministic,
synthetic fixtures, not a live user's terminal or a claim that an MCP connection ran. No credentials,
private project content, real tool execution, or external service access is involved. The visible
`fake` and `demo` providers, `demo-model`, `/projects/demo-app`, and `demo-*` servers are deliberate.
Captions on the site disclose the demo data.

First captured for HY-277; the current set adds the Ember theme, the showcase and welcome scenes,
and the bundled font. The full provenance is the Git history of `rust/wisp-tui/src/visual_tests.rs`
and `tests/fixtures/tui_visual_conversation.json`. These illustrate layout, not release-specific output.
Refresh them after a visible TUI interaction or rendering change.

| Master | Fixture | What it shows |
| --- | --- | --- |
| `tui-session-files.png` | `welcome-files` | Homepage Files tab with the project tree beside the welcome card |
| `tui-session-permissions.png` | `welcome-permissions` | Homepage Permissions tab with the project permission choices open |
| `tui-showcase.png` | `showcase` | A finished turn with tool rows and an inline diff beside the docked side panel; retained synthetic showcase |
| `tui-welcome.png` | `welcome` | TUI basics guide, with the default Pearl + Mist logo and session shortcuts |
| `tui-diff-previews.png` | `diff-previews` | Inline edit/write cards, added/removed lines, bounded previews |
| `tui-approval.png` | `approval` | A command approval gate with no default selection |
| `tui-mcp.png` | `mcp` | A synthetic connected server and its two tool names in `/mcp` |
| `tui-new-turn.png` | `new-turn` | Working status before reply text, with the composer still available |

The two synthetic homepage tabs use Vapor at 170 × 48 cells, drawn at 20 × 40 pixels per cell
with a small margin to match the Editing tab at 3404 × 1946 pixels. Install JetBrainsMono Nerd
Font Mono locally to reproduce the file icons.

The other masters use Ember. The welcome capture uses 150 × 40 cells (3600 × 1920
pixels) to fit the full flame and its outer particles. The showcase uses 150 × 34 cells (3600 × 1632
pixels). The others use 100 × 30 cells (2400 × 1440 pixels). Each cell is 12 × 24 pixels, drawn at twice that
size so large displays stay sharp. Text uses JetBrains Mono at 20px (SIL OFL 1.1, bundled through
the `@fontsource/jetbrains-mono` dev dependency); symbols outside its Latin subsets fall back to the
local monospace font. Box-drawing borders and Braille dots are drawn geometrically so they join
across cells on every OS. RGB colors, reverse video, bold, italic, dim, underline, and strike come
from the production buffer. Dim text is drawn at half opacity. These are buffer captures, not
emulator chrome.

## Regenerate

From the repository root, with the Rust toolchain and `site/` npm dependencies installed:

```bash
WISP_VISUAL_OUTPUT=/tmp/wisp-docs-captures \
  timeout 300 cargo test -p wisp-tui --lib capture_conversation_screens -- --ignored
cd site
# If Chromium is not already installed: npm exec playwright install chromium
timeout 120 node --import tsx scripts/render-tui-captures.ts /tmp/wisp-docs-captures --welcome-only
timeout 120 node --import tsx scripts/render-banner.ts /tmp/wisp-docs-captures
timeout 600 npm run verify:browser -- tests/browser/entry-pages.spec.ts
```

The capture test writes a review matrix outside the repository. Omit `--welcome-only` to refresh
all eight synthetic captures. The banner script reads the same 150 × 40 welcome buffer to regenerate
the banner, favicon, and Apple touch icon. For the two rendering scripts, set `PLAYWRIGHT_CHANNEL=chrome`
to use an installed Chrome. Inspect the selected buffer text and resulting images before publishing. Never substitute a
personal session dump. Keep each master here once. Astro generates 480/800/1200/1600/2400px
WebP variants during the build; do not commit those derived files or copies in Markdown source directories or
`site/public/`. Full-size image links, descriptive alt text, captions, pure-CSS tabs, and
`prefers-reduced-motion` support keep the content usable without JavaScript or motion. No video
recordings are used.

`assets/media_assets.json` is not used or modified by this workflow.
