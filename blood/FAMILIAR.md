# Familiar · Wisp Blood

The experimental client follows the [Wisp 0.20.0 terminal workspace](https://github.com/whanyu1212/Wisp/blob/v0.20.0/site/src/content/pages/guide/tui.md).
Ratatui remains the supported client. The backend owns session changes, permissions and execution.
The layout examples are **text mockups with invented data**, condensed vertically for review.
The reference terminal captures of 0.20.0 show a selected Resume row, a peach model label,
and a borderless narrow editor. The selected design study improves on the narrow capture by
keeping the answer's last lines together. Neither the window chrome nor the study's Finish
button belongs to the application.

## Layout and states

**Welcome, 92×24.** Leave the caret in the composer. Center a card about 54 cells across
with Pearl above the version. Remove the art before shortening actions. Show only available
actions. Offline offers a help draft and terminal information. Connecting allows editing
immediately. A live client warns that prompts can run tools even before it is ready.

```text
 New session                                                     Sessions ^S   Commands /
                  ╭──────────────────────────────────────────────────╮
                  │                    [Pearl]                       │
                  │                  Wisp 0.20.0                     │
                  │        A coding agent that stays in sync         │
                  │                                                  │
                  │    › Resume a session                 /resume    │
                  │      Browse commands                        /    │
                  │      Mention a project file                 @    │
                  ╰──────────────────────────────────────────────────╯
                              Live prompts can run tools
 ╭──────────────────────────────────────────────────────────────────────────────────────╮
 │› Ask Wisp anything…                                                                  │
 ╰──────────────────────────────────────────────────────────────────────────────────────╯
 demo / local · build · Ask · atlas · main                                      Connected
 Ctx ?                                                            ↑↓ choose   Enter open
```

**Conversation and streaming.** Keep the session title and available navigation at the top.
Use the confirmed session name or a neutral fallback. Never substitute an internal ID, a
path to a session file or the contents of a private prompt. Use prominent named turns,
a tinted user surface and a quieter assistant rail. Keep code indentation. Move labels
inline as space tightens. In a run, show the actual phase, partial text and interrupt key.

```text
 Retry limit                                                      Sessions ^S   Commands /
 ▏ you
 ▏ Why does the retry loop never stop?
 │ wisp
 │ The counter resets on every attempt.
 │ Move it above the loop.
 ╭──────────────────────────────────────────────────────────────────────────────────────╮
 │› Show me the smallest fix.                                                           │
 │  Keep the existing API.                                                              │
 ╰──────────────────────────────────────────────────────────────────────────────────────╯
 demo / local · build · Ask · atlas · main                     Streaming  Esc stop  Held
 Turn 1  Ctx 3000/10000 estimated                                         Ctrl+N newline
```

Group provider/model, mode, permission scope and workspace/branch on row one with run
state at the right. Label session-only elevation. Use the latest backend reports, omit
unavailable detail or mark it `?`, and invalidate stale scope on a switch or disconnect.
Row two gives context and useful keys. Keep observed, mixed (`+~`) and estimated (`~`)
counts distinct. Reported response tokens are separate from request context. A cancellation
request says **Cancelling** until confirmed. Preserve partial text and `[Cancelled]`.

**44×14.** One status row, no composer frame. Budget ten transcript rows with a header
and a two-line draft. Prioritize run state, stop, warnings, recovery and held input over
identity, counts and secondary hints. Drop whole fields. Below this size preserve a
visible caret even if the card, header and status have to disappear.

```text
 Retry limit                     Commands /
 │ wisp
 │ The counter resets on every attempt.
 │ Move it above the loop.
 │ ```
 │ retry_count = 0
 │ while retry_count < limit:
 │     retry_count += 1
 │     send_request(retry_count)
 │ ```
 │ Run pytest tests/test_retry.py to verify.
 › Show me the smallest fix.
   Keep the existing API.
 Completed  Enter send              Ctx ~3k
```

**144×38.** Use the larger Pearl still when it fits. Limit prose to about 100 cells;
code and diff rows can use the remaining width. Keep a single reading column.

**Review.** A proposal preempts editing. The review dock replaces the composer until
resolution. Budget the entire proposal and decision keys first, then the footer,
header and conversation. Keep the draft and caret unchanged.

```text
 Proposed edit  src/retry.py        (review)
 -    retry_count = 0
 +retry_count = 0
 Ctrl+G review    Esc deny
             ↓ after a visible confirmation frame
 Ctrl+Y allow once    Esc deny
```

Only a result can confirm execution. Never approve a hidden or clipped proposal. Offer
resize or denial. Trust requests and unsupported approvals cancel safely.

**Completion.** Keep `/` and `@` next to the composer, with the current answer above
the list. Highlight the selected row and prefix it with `>` in every color mode.
Ctrl+P uses a separate query so dismissing a command search restores the exact draft.
Model and session filters select from the original catalog; only confirmed choices
can change the active workspace. Esc dismisses a pending catalog read. A session
switch or model change already sent to the backend must finish before editing resumes.

**Errors and recovery.** Keep the draft editable and show the next valid action:

```text
 Prompt failed       Ctrl+R swap drafts
 Disconnected        Ctrl+R swap drafts     Ctrl+D quit
 History load failed PgUp retry
 Sending paused      Ctrl+S sessions
 Model mismatch      Ctrl+O models
```

Restore a rejected prompt or retain it beside a newer draft. On disconnect, copy drafts
before quitting and check the session before resending: a prior prompt may have run.
No automatic retry. Require confirmation after session or model uncertainty.

## Palette and spacing

Use [Ember](https://github.com/whanyu1212/Wisp/blob/v0.20.0/rust/wisp-tui/src/theme_catalog.json):
charcoal `#100f0f`, code `#1b1817`, panel `#26211f`, selection `#44362e`, text `#eeeeee`,
secondary `#b9aca4`, Pearl/labels `#fab283`, focus `#f58b6b`, activity `#9ec4df`,
success `#99d6a3`, warning `#ffd676`, failure `#ff8585`, additions `#0c471e` and
removals `#551b20`. Use bold labels, a one-cell rail, one space after `›`, aligned
continuations and rounded corners. Supply indexed colors, plain `>`, `|`, `+`, `-`
and explicit words for low-color terminals. Never depend on an icon font or animation.

## Keyboard matrix

Compare the [0.20.0 defaults](https://github.com/whanyu1212/Wisp/blob/v0.20.0/site/src/content/pages/guide/tui/keybindings.md).
Blood keeps its existing aliases this round. Picker and safety keys take precedence.
Reserved production features have no advertised Blood shortcut.

| Action / focus | Production | Blood |
| --- | --- | --- |
| Welcome | Arrows, Enter, type | Up/Down and Enter on an empty editor; typing or paste edits immediately. A menu choice never sends a prompt. |
| Commands / panel | `/`, Ctrl+P panel | Ready RPC: `/` on empty draft or Ctrl+P with draft. `//` starts a literal path. Panel reserved. |
| Resume | `/resume` | `/resume` or Ctrl+S; Ctrl+S in the picker confirms carrying drafts. |
| Model / external editor | `/model`, Ctrl+O editor | `/model` or Ctrl+O; Ctrl+O confirms reviewed changes or rechecks mismatch. External editor reserved. |
| Files | `@`, Tab, Enter | RPC: type `@` at a boundary, Tab changes view, Enter reviews/inserts. Esc keeps typed text. |
| Diff / paste | `/diff`, Ctrl+V clipboard | RPC: `/diff` or Ctrl+V for diff. Use terminal bracketed paste for text. Native clipboard reserved. |
| History / recovery | Ctrl+R prompt search | RPC Ctrl+R cycles recovered drafts only. PgUp/PgDn scroll, PgUp retries failed older history. Prompt search reserved. |
| Info / help | Ctrl+G contextual help | Offline Ctrl+G toggles dimensions; type `help` for a tour. RPC use `/help` where listed. Global contextual help reserved. |
| Newline | Shift+Enter, Ctrl+J, idle Alt+Enter | Ctrl+N is reliable; Shift/Alt+Enter and distinct Ctrl+J insert LF. Legacy terminals may decode Ctrl+J as Enter. |
| Submit | Enter; running Enter queues, Alt+Enter steers | Enter sends nonblank text only when ready and idle. During startup or a run the draft stays local; press Enter again when ready. Queue and steering reserved. |
| Edit | Arrows, Home/End, undo/redo, selection | Grapheme editing, logical line navigation, Ctrl+Z/Y. Single-line Up/Down scroll except on welcome. Selection is unavailable in Blood 0.0.22's editor. |
| Dismiss / stop | Esc closes nearest surface, then stops; double Esc rewind | Esc dismisses picker first, otherwise stops a reply. Ctrl+C stops or quits when idle; Ctrl+D always quits (production EOF on empty). Rewind reserved. |
| Tool decision | Focused decision controls; Ctrl+G help | Safety exception: Ctrl+G reviews, then Ctrl+Y after visible confirmation allows once. Esc denies, Ctrl+C cancels. Enter, paste and a single input batch cannot approve. |

## Acceptance walk

Use synthetic RPC and offline mode. At all three sizes, navigate without a mouse, type
during startup, dismiss every picker and verify exact draft bytes. Paste combining and
wide characters, undo, resize and check the insertion cell. Interrupt a partial reply;
exercise rejection, disconnection, history retry and model mismatch. Repeat in `NO_COLOR=1`:
verify the selected row, roles, diff signs, denial, warnings and recovery remain legible.
Check truecolor, 256 and 16 colors, motion off, idle redraws, immediate quit and terminal
restoration. Compare real PTY output separately from these sketches.

### Terminal capture · 44×14

This is a complete frame from the Round 1 release binary in a tmux PTY with a synthetic
RPC peer and truecolor enabled. Color and cursor escapes are omitted. The peer supplied
the session name, code and prose. The next draft was typed while the prompt was pending.

````text
Retry limit                     PgUp history
Wisp  The counter resets on every attempt.
│ Move it above the loop, then check the
│ final attempt.
│ ```python
│ retry_count = 0
│ while retry_count < limit:
│     retry_count += 1
│     send_request(retry_count)
│ ```
│ Run pytest tests/test_retry.py to verify.
› Show me the smallest fix.
  Keep the existing API.
Streaming  Esc stop  Held  Turn 1  Ctx ?
````

### Round 2 review · 44×14

This synthetic edit was captured from the release build in a 256-color tmux PTY.
The last six answer rows remain visible. The hidden two-line draft returned with
the caret at column 24, row 12 (zero-based) after the backend resolved the request.

````text
Retry limit                      Tool review
│ while retry_count < limit:
│     retry_count += 1
│     send_request(retry_count)
│ ```
│ Run `pytest tests/test_retry.py` to
│ verify.
Tool approval: edit (mutating)
Path: src/retry.py
Proposed edit 1
- "    retry_count = 0"
+ "retry_count = 0"
Ctrl+G review   Esc deny
Waiting for decision  Ctrl+C cancel
````
