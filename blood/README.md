# Wisp Blood

`wisp-blood` is an experimental client built from source. Use `wisp tui` for
the supported Ratatui workspace. The [M5 evaluation](../benchmarks/evidence/blood_tui_decision.md)
compares responsiveness, transcript scaling and the work of maintaining both clients.
See [Familiar](FAMILIAR.md) for the layout, keyboard matrix and review examples.

`wisp-blood` starts in an offline terminal conversation preview. Type a message and
press **Enter** to see a simulated reply arrive one word at a time. Try `help`
for a tour of the keys. You can edit the next draft while a reply streams.
Enter keeps that draft in place until the reply finishes or you stop it.
On the welcome card, use **Up/Down** and **Enter** to prepare the help draft
or show terminal information. You can start typing immediately.

| Keys | Action |
| --- | --- |
| Enter | Open a selected welcome action or send a nonblank draft when idle. |
| Ctrl+N | Insert a newline in the draft. |
| Left / Right, Home / End | Move by grapheme or to the start or end of the current line. |
| Backspace / Delete | Remove the previous or next grapheme. |
| Up / Down | Choose a welcome action, move between draft lines, or scroll history with a single logical line. |
| Page Up / Page Down | Scroll history while editing any draft. Return to the bottom to follow new text. |
| Esc or Ctrl+C | Stop the current reply and keep the partial text. Ctrl+C quits when idle. |
| Ctrl+G | Toggle terminal dimensions and color depth. |
| Ctrl+D | Quit at any time. |

Both modes wrap the draft to fit the terminal, growing to six rows when space
allows. Soft wraps are only for display. **Ctrl+N** works in legacy terminals
where Ctrl+J can send the same bytes as Enter. Shift+Enter and Alt+Enter also
insert newlines when the terminal reports those modifiers.

Bracketed paste inserts text as one edit without submitting. Line breaks
become LF, tabs become spaces, and escape sequences and bidi controls are
stripped. Submission preserves indentation, blank lines and trailing spaces.
Blood 0.0.22 discards an entire
bracketed paste containing Ctrl+C or exceeding 1 MiB.

Ember uses peach labels (`#fab283`) and coral focus (`#f58b6b`), with indexed fallbacks.
The Pearl + Mist logo plays once at offline startup. RPC uses a still so
the welcome screen needs no timer. Smaller cards omit the artwork first.
Set `WISP_TUI_MOTION=off` to skip the animation or `NO_COLOR=1` for a monochrome still.

The offline transcript lives only in memory. This mode runs without Python,
credentials, providers or a Wisp session. The stable `wisp` command
and its build remain independent of Blood.

## Build the preview

Use Git, an interactive terminal and the [Blood 0.0.22 release](https://github.com/anomalyco/blood/releases/tag/v0.0.22).
On Apple Silicon, use macOS 15+ and Xcode Command Line Tools. On Linux, Blood
requires glibc 2.27+ and Clang 16+ on a supported x86-64 or arm64 CPU.
Generating the event reader uses Python 3.11+ with only the standard library.
The first fetch needs access to GitHub. Run `sh prepare-logo.sh` on a fresh checkout
and whenever the shared artwork in `rust/wisp-tui/src/startup_logo/` changes.
It uses `awk` to embed all three sizes in the binary.

From the repository root, with the pinned `blood` compiler on your PATH:

```sh
cd blood
blood --version
blood pkg fetch
sh prepare-logo.sh
python3 generate_events.py
blood check
blood lint
BLOOD_NO_VERDICT_CACHE=1 blood test --timeout 12
blood build wisp.main -o ./wisp-blood
./wisp-blood
```

With [Expect](https://core.tcl-lang.org/expect/) available, run `expect smoke.exp`
from `blood/` after building. It resizes a pseudo-terminal, pastes Unicode
and control sequences, edits during streaming, interrupts and scrolls. It
checks terminal title safety and verifies cursor, bracketed paste, screen and
shell input restoration on startup quit, idle Ctrl+C and SIGINT during a reply.

The UI owns the draft, transcript and simulated reply. A worker sleeps for
125 ms per requested frame, then wakes the host. Only the logo and active
reply request frames. Stopping a reply leaves no queued text to drain.

The [feasibility probes](probes/README.md) exercise terminal input, JSON
decoding and child processes with synthetic data. `blood test` includes the
JSON and subprocess tests; the interactive probe has a separate entry point.

For a worktree-local setup, verify the release archive against its published
SHA-256 and extract it into `blood/.local/`, keeping `blood` and `std-store/`
together. From `blood/`, define this shell function before the commands above
to keep the compiler and its package cache in the worktree:

```sh
blood() {
    HOME="$PWD/.local" XDG_CACHE_HOME="$PWD/.local/.cache" "$PWD/.local/blood" "$@"
}
```

## Read the transcript

**You** appears on a tinted surface and **Wisp** beside a rail. Labels move
inline on crowded screens. A summary stays with each finished run, including
elapsed time and output tokens when reported. **[Partial]** marks a cut-off
response, **[Cancelled]** a cancellation and **[Failed]** a failure. Restored
messages without run totals show only what their finish reason establishes.

Assistant replies render lists with hanging indents, inline code, fences and
simple pipe tables as text arrives. Keep the outside pipes on each table row.
Blood aligns up to 12 columns, with up to 32 cells per column. Unfinished,
escaped or oversized rows fall back to source text. Common language tags
such as `python`, `rust`, `blood`, `js` and `diff` enable lightweight highlighting.
Token colors are approximate and restart at each display row. Code keeps its
delimiters and indentation in every color mode. An open fence applies only to
the current reply. User messages and link destinations stay literal. The renderer
creates no terminal links. Wrapping and painting use the same sanitized text.

Scroll up to hold your place while a reply streams or a new prompt is sent.
Resizing keeps the first visible text in view. Scroll back to the bottom to
follow replies again.

## Measure transcript rendering

From `blood/` after the build setup above, run the headless interaction tests
and the optional release benchmark:

```sh
BLOOD_NO_VERDICT_CACHE=1 blood test rpc_screen_tests.blood transcript_tests.blood markdown_tests.blood --timeout 12
(
    set -eu
    build=$(mktemp -d)
    trap 'rm -f "$build/bench"; rmdir "$build"' EXIT
    blood build wisp.bench.main --release -o "$build/bench"
    "$build/bench"
    "$build/bench" --rich
)
```

The tests feed terminal key sequences and deterministic RPC notices to the
client. They check visible rows, editor focus and insertion position through
streaming, resizing and scrolling. Work-count tests check wrapping without
timing thresholds. An eight-row viewport wraps eight rows on first paint
and eight more after a width change in a 4,096-message history of one-line
replies. The cache retains at most three viewports of wrapped rows. Messages
stay in memory. A cold seek inside a reply scans for earlier fences, and a
long logical line can still require wrapping from its beginning.

`transcript_bench.blood` draws the RPC screen in an 80×24 truecolor
`tui.TestApp`. Each sample starts with a fresh screen and 1,000 numbered
question/answer pairs. After ten warm-up samples, it reports five samples
in nanoseconds per frame:

- `first_ns`: one draw including initial wrapping.
- `redraw_ns`: mean of 200 draws of the unchanged screen.
- `scroll_ns`: mean of 100 one-row moves up and 100 back down, drawing after each move.

The timers include layout, painting and ANSI encoding in memory. Fixture
construction, screen assertions and reporting happen outside the timers.
There is no PTY, terminal emulator, backend or provider in this measurement.
Use the PTY smoke tests separately to check real terminal behavior.

`--rich` replaces the prose replies with Python fences and a table containing
inline code. In the Round 2 offline run (Blood 0.0.22, Apple Silicon), the
median of 15 samples for first draw / redraw / scroll was **98 / 30 / 47 µs**
for prose and **133 / 50 / 69 µs** for rich replies. The merged Round 1
prose benchmark measured **101 / 30 / 50 µs** with its stale scroll assertion
corrected for the 18-row viewport. Timings varied with host load. These
measure rendering in memory, and exclude input, parsing RPC and terminal I/O.

Example release run on Apple M2 (16 GiB, macOS 27.0.1 arm64), Blood 0.0.22.
Medians for first draw, redraw and scroll were 576,292 / 7,672 / 10,881 ns
at `fe597f4e` and 26,459 / 7,833 / 11,770 ns with windowed wrapping and
Markdown. First paint improved; redraw and scroll took slightly longer.
The five samples with the new renderer were:

```text
sample first_ns redraw_ns scroll_ns
1 27958 8479 12492
2 27459 8149 12123
3 26250 7766 11770
4 26459 7833 11401
5 25208 7518 11179
```

## Try a live conversation

Run `./wisp-blood --rpc` to start `wisp --mode rpc` from PATH, or specify a
trusted executable with `./wisp-blood --rpc /path/to/wisp`. The backend inherits
the working directory and environment. Use the Wisp release named in
`rpc_wire.blood`; a test checks it against `src/wisp/__init__.py`.

**Enter on a nonblank draft sends a real prompt.** It can incur provider charges, run tools and
save session data. The backend controls trust, permissions and tool execution.
The preview can send one-time tool decisions. Interactive project trust
requests cancel the prompt.
To check connectivity alone, wait for **Connected** and press **Ctrl+D**.

On the connected welcome card, **Up/Down** selects Resume, Commands or
Files. **Enter** opens the selection. You can also type `/` for commands or
`@` to mention a file. During startup these characters enter the draft literally.

The header shows the reported session name when available. The status area
uses `get_state` for provider, model and mode, and follows model changes.
A separate read-only `get_permissions` request runs after startup. Its
result appears only after a matching success. `?` means unconfirmed, including
after a session switch without a fresh permission report. The folder name
and Git branch come from `rpc.workspace`. Missing or unsafe model identifiers
appear as `unknown`; `~` marks a shortened identifier.

At 92×24, two rows below the framed draft show session details, activity,
usage and keys. At 44×14, the editor loses its frame and one status row
prioritizes stopping a run, warnings and recovering drafts. Widen the
terminal to see more detail.

You can edit while connecting or while a reply streams. Enter leaves the draft
in place until the same-release handshake and `get_state` succeed and the
previous prompt finishes. Press Enter again when ready to send. Use **Ctrl+N**
to insert a line and Page Up or Page Down to scroll the transcript.
Outside a tool approval, **Esc** or **Ctrl+C** requests cancellation and keeps
the partial reply visible. Once the backend confirms cancellation, **[Cancelled]**
stays below the partial reply, or below the prompt if no text arrived.
Ctrl+C quits when idle. **Ctrl+D** always quits.

If the backend rejects a prompt, the editor restores it. If you've already
started another draft, **Ctrl+R** cycles through it and all recovered prompts.
On connection loss, the preview stays open if there's input to recover. Copy it
before quitting. A disconnected prompt may already have run; check the
session before resending. The client never retries automatically.

`decode_event` validates every application frame before the connection or
conversation changes. `rpc_wire.blood` projects the conversation events used by `rpc_reducer.blood`.
The reducer tracks one prompt at a time, collects assistant text in wire order
and replaces the streamed text with the final message. Thinking, tool output
and backend diagnostics stay out of the transcript. `rpc_screen.blood` passes
commands to the worker separately from drawing the screen.

On quit the worker finishes writing any submitted prompt and requests
cancellation of outstanding prompts and backend process wakes. It keeps stdin
open until shutdown is acknowledged so it can also cancel a wake reported
during quit.

The worker polls both output pipes separately and discards stderr. It accepts
64 KiB handshake records and enforces the negotiated directional limits
(at most 64 MiB per record, excluding LF or CRLF). The command channel holds
a command lookup, a prompt and an immediate cancel. The event channel has
one slot; the reader can hold one additional complete record while waiting
to publish.
Startup has a 30-second budget. A stalled write or event queue fails after
5 seconds. After flushing shutdown, the worker allows 2 seconds for a matching
success and 6 seconds total for clean EOF and exit. It reaps the backend and
terminates remaining members of its process group on cleanup.

From `blood/`, run `expect rpc_smoke.exp` after building. The synthetic
backend covers follow-ups, cancellation, one-time and unsupported approvals, draft recovery,
input under pipe pressure, startup failures, partial frames, timeouts, signals,
terminal restoration and process cleanup. To also check a
real handshake and shutdown in a temporary home without sending a prompt:

```sh
expect rpc_smoke.exp ./wisp-blood "$(command -v wisp)"
```

## Review tools in RPC mode

The activity line shows the latest tool, its call number and progress. A
parent number before `>` identifies a nested call. When a prompt ends,
the transcript keeps a summary of up to 32 calls in first-seen order.
Beyond that limit the activity line marks the batch as `32+` while it runs.
Output size is measured in bytes. Truncated results and omitted calls are
marked. Raw output, arguments, call IDs and backend error messages stay hidden.

An approval replaces the composer with a review panel above the footer.
It keeps the surrounding conversation visible when space permits. The draft,
undo history and insertion point stay in memory. Check the tool, safety class and target.
Press **Ctrl+G**, then **Ctrl+Y** when **allow once** appears. **Esc** denies
the call, **Ctrl+C** cancels the prompt and **Ctrl+D** quits. Enter and paste
cannot approve. If the full details don't fit, enlarge the terminal or deny.
Wait until **allow once** appears before pressing **Ctrl+Y**. Two keys in
the same input batch cannot grant approval. Wisp enforces the decision.
**Proposed** describes a request. **Authorized** means the backend granted
permission. Only a successful write or edit result shows **applied**. Denied,
failed and cancelled calls retain their own labels. The client never requests
a lasting grant.

For `read`, `write` and `edit`, the preview shows a simple workspace-relative
ASCII path. A `read` request must contain just `path`; extra options cancel
the prompt. For small `edit` requests, check each numbered replacement:
`-` shows the requested match and `+` its replacement. For `write`, check
the proposed contents and whether the file may be overwritten. These are
the proposed arguments; Blood never opens the target. Quoted lines preserve
spaces, blank lines and `\n`. An empty string appears as `""`.

Previews require printable ASCII and LF, recognized arguments, at most
2,048 bytes of argument JSON and at most 12 preview rows of 96 columns.
Common credential patterns also suppress the preview. This filter cannot
identify every secret. **Path (changes hidden)** means the entire proposal
is withheld. Blood disables approval for these requests. Press **Esc** to deny.

For `bash`, only `pwd`,
`ls`, `ls -la`, `git status`, `git status --short` and `git diff` with no
other arguments or options in the request are supported. Other tools, unsafe
details, overlapping decisions and reused approval IDs within a prompt
trigger cancellation.

### Smoke-test a fake conversation

From `blood/`, after building the client above, use Expect and a Python 3.11+
environment with Wisp's dependencies. With the repository's development environment:

```sh
expect conversation_smoke.exp ./wisp-blood ../.venv/bin/python
```

The two paths select the built client and Python interpreter. The smoke runs
`python -m wisp --mode rpc --provider fake` from this checkout's `src/` in a
disposable workspace. It starts with an empty environment, a temporary home
and `WISP_TRUST=0`. It needs no provider credentials or network access.

The test creates a temporary Git repository and checks `/diff`, command
search, model selection, `/context` and `@` completion with the fake provider.
It resizes a real PTY to read complete transcript rows during streaming,
after completion, after **Esc** and after a follow-up. It checks that **Ctrl+D**
restores terminal modes and shell input and that the backend PID is gone.

**Usability checks (80×24):** The smoke checks the fake provider and model
beside the opening tool warning. The footer changes from **Esc stop** to
**Enter send** when the editor is ready again. After the next prompt replaces
the footer status, the cancelled reply still carries its label.

## Read activity and token counts

The RPC footer shows when Wisp is waiting for the model, retrying, responding, streaming,
using tools, compacting context or finishing. **Esc stop** stays available
while the prompt runs. During an approval use **Esc** to deny or **Ctrl+C** to stop.

For example, `Last turn 2  Ctx 3000/10000 mixed  In 2900  Out 100  Run out 175`
describes the final model request in a two-turn prompt:

- **Ctx** shows Wisp's pre-request token budget and the model window when
  known. **Estimated** uses Wisp's estimate; **observed** uses provider counts;
  **mixed** combines an observed prefix with an estimated remainder. Narrow
  layouts use `~` for estimated, `+~` for mixed and no prefix for observed.
- **In** and **Out** are the provider's counts for that response. **Run out**
  is the output count Wisp reports across the prompt's responses. `?` means
  no count was reported. Blood never counts streamed characters as tokens.
- **Over budget** means the request reached the limit after Wisp's reserve.
  **High context** reflects a provider usage warning. **Overflow** means the
  provider rejected a request that exceeded its window.

Short terminals drop whole fields as space runs out.
Use `/context` while idle for a fresh, read-only `get_session_stats` snapshot.
It shows the active context, reserve, remaining budget and automatic
compaction setting where available. Session totals cover recorded usage;
responses without usage may be missing. Use **Up/Down** or **Home/End** to
scroll and **Esc** to return to the draft. Reopen to refresh.

## Search and choose

At 44×14 and above, pickers open above the draft. Slash search uses the
composer line, file search edits the actual draft, and other pickers show
a single-line draft preview. Shorter screens give the list priority.
**Esc** goes back without submitting. While choosing a session or model,
type to filter the current list. In `/diff`, typing filters paths; in
`/context`, it filters the displayed statistics. These filters use a
substring match, ignoring ASCII case. **Backspace** edits the filter.
Model and session changes still require the explicit selection steps below.

### Search commands

While idle in RPC mode, press **Ctrl+P** to search without changing your
draft, or type **/** in an empty composer. Type **//** to start a literal
path with a slash. Pasting text into the composer always inserts draft text.

The palette reads Wisp's `get_commands` catalog. Search by name, alias,
title or description. Use **Up/Down** or **Page Up/Page Down** to move and
**Enter** to choose once the list appears. **Esc** returns to the draft.
**Ctrl+C** also closes the palette. **Ctrl+D** always quits.

- `/help` shows the keyboard shortcuts.
- `/resume` opens the saved session list.
- `/model` and `/provider` open the model and effort picker.
- `/diff` opens the Git diff viewer.
- `/context` shows context and session token counts.
- `/quit` (also `/exit` or `:q`) shows how to quit with **Ctrl+D**.

Commands marked **Unavailable** (`[off]` on narrow screens) are listed for discovery. Choosing one
never runs it or submits it as a prompt. The palette takes no inline arguments.

## Complete a file reference

Type **@** at the start of a draft or after whitespace in RPC mode, even
while a reply is streaming. Type part of a path to filter the list. Use
**Up/Down** or **Page Up/Page Down** to move. **Tab** switches between
search and folder browsing; **Right** opens a folder and **Left** goes up.

Press **Enter** once the selection appears to replace the query with
`@src/main.py`, `@"src/example file.py"` or a directory such as `@src/`.
**Ctrl+Z** undoes the insertion. **Esc** leaves the typed text in place.
If a resize hid the list, **Enter review** lets you check the selection first.
Pasting and typing email addresses keep `@` literal. **Ctrl+C** stops a
running reply even during lookup. An approval takes priority over the list.

Blood asks Wisp for `get_project_files` each time. The backend applies
the project's protected-path policy. A **Partial** header indicates that
some entries were omitted. The picker inserts only the path; it never reads
file contents. Review the draft and press **Enter** again to send.

## Review Git changes

While idle in RPC mode, choose `/diff` or press **Ctrl+V** if your terminal
forwards that key. Bracketed paste still inserts text into the composer.
Use **Left/Right** to change files, **Up/Down** or **Page Up/Page Down**
to scroll, and **Home/End** to jump to either end. **Esc** or **Ctrl+C**
returns to the unchanged draft. Reopen to refresh.

Wisp supplies a read-only `get_git_diff` snapshot of the working tree
against HEAD. Blood shows removed (`-`) and added (`+`) lines with their
original or new line numbers. Unchanged lines are skipped. Control characters,
line endings and backslashes are escaped. Trailing spaces at the end of an
unterminated line appear as `\x20`. An ellipsis marks text clipped to
the terminal width; widen the terminal to see more. File contents may be
sensitive. Untracked and unavailable files show notices only.

**TRUNCATED** means files may be missing. The viewer retains up to 900,000
bytes of file paths, notices and text. It reports when a comparison exceeds
4,096 lines per side or 262,144 alignment cells after removing matching
prefixes and suffixes. A project policy change clears stale results.

From `blood/`, run `expect diff_smoke.exp ./wisp-blood` after building.
The synthetic peer checks the request frames, navigation, invalidation,
draft preservation, approval decisions, shutdown and terminal restoration.

## Resume a saved session

In RPC mode, press **Ctrl+S** while idle to list saved sessions. Use **Up/Down**
to highlight one, **Page Up/Page Down** to change catalog pages, **Enter** to
select, or **Esc** to return. `*` marks the current session. Each row shows
the short ID, name if available, UTC update time and entry count. If you have
an unsent or recovered draft, **Ctrl+S** in the picker confirms that you want
to bring the drafts with you. Enter does nothing in the picker in that case.
Switching never sends a draft.

Wisp owns the session files and active branch. The client calls `get_sessions`
in read-only mode, passes the exact catalog path back to `select_session`
and checks the path, ID and active branch with `get_messages`. It shows up to
32 recent entries in order. **Page Up** at the top loads one older page,
keeping your place. Scroll up again to read it. Tool records, wake prompts
and provider-only skill expansions stay hidden. Reselecting a session replaces
the transcript with its latest saved page.

Switching waits for the current prompt and its tools to finish. Sending is
paused during session requests. A rejected switch keeps the previous
conversation. Check the provider, model and working folder after switching.
If Wisp reports a restore warning, or if the selected history or branch
cannot be verified, sending stays paused. Use **Ctrl+S** to select again.
If an older page fails to load, **Page Up** at the top retries the request.

From `blood/`, with the same prerequisites as the fake conversation smoke:

```sh
expect sessions_smoke.exp ./wisp-blood ../.venv/bin/python
```

This uses a disposable home, workspace and session store with the fake
provider. It checks three pages, terminal-safe text, a filename matching a
session ID, a session removed after listing, draft recovery, paging after a
persisted follow-up and clean shutdown.

## Choose a model and effort

In RPC mode, press **Ctrl+O** while idle or choose `/model` or `/provider`
in the command palette to fetch `get_model_catalog`.
**Current** shows the effective model, including a provider default or alias.
`*` marks its catalog entry when present. **Up/Down** moves through provider
and model pairs. Unavailable providers stay visible. Wisp reports which
providers are registered; the picker does not test credentials or account
access. Unsafe options are hidden.

Press **Enter** to review the exact pair. Use **Up/Down** to choose a supported
effort or **Default** to clear the override. A level in parentheses is the
documented default. Models without levels offer only the reset. **Ctrl+O**
on the review screen applies the displayed pair and effort for this run.
This selects the named model explicitly, even when the current choice came
from an alias or provider default. It does not save user defaults. Enlarge
the terminal if the details don't fit. **Esc** backs out before applying.

Drafts stay in place. Editing, sending and session switching pause while
the picker is open or a change is in flight. If `configure` succeeds without
a matching catalog, sending stays paused. Press **Ctrl+O** to check the
backend selection again or choose another model. If a background wake starts
while a change is being sent and requests approval or trust, Blood cancels
that wake so Wisp can process the queued change.

From `blood/`, run `expect model_smoke.exp ./wisp-blood` after building.
The synthetic backend checks every client frame, including the effort
reset, rejected switch, retained draft and shutdown. The smoke also checks
terminal restoration. It needs no provider, network or credentials.

## Verify event decoding

Use the backend, [event schema](../schemas/live-rpc/events.schema.json)
and [shared verdicts](../tests/fixtures/event_decoding_conformance.json)
from one checkout. From `blood/` after the package setup above:

```sh
python3 generate_events.py &&
  BLOOD_NO_VERDICT_CACHE=1 blood test event_conformance_tests.blood event_fields_tests.blood --engine native --timeout 12
```

Regenerate the ignored `event_records.blood` before building after a schema
or generator change. It contains the `LiveEvent` variants, nested records,
field readers and cross-field checks. The generator stops on unsupported
schema shapes. `event_fields.blood` handles wire-specific string constraints
and strict Unicode escapes. Tool arguments remain opaque JSON objects after
syntax, duplicate-key and number validation. The executable reads no schema
or fixture files.

The test accepts every canonical event, then applies each removal or addition
at its exact object or array path. It checks coverage and reports mismatches
by event, operation and path without printing the payload. At merged revision
`9484c75a` all 81 tags and 1,046 cases are covered. Of those, 962 match
Python directly. As in [Rust](../rust/wisp-protocol/tests/event_decoding_conformance.rs),
the other 84 must be accepted by Python and rejected by Blood: 81 timestamps,
`session.stats` → `stats.cost` and two `effective_tokens` omissions. Only
literal schema defaults are filled, and explicit nulls require a nullable field.
Typed integers use signed 64-bit values, JSON numbers must fit a finite `f64`,
and timestamps must fit Blood's RFC 3339 parser. The fixture measures field
presence, not every numeric or date representation Python can parse.

To check the upstream inputs from the repository root with the Wisp development environment:

```sh
uv run python -m wisp.rpc.protocol_schema --check
UPDATE_EVENT_DECODING_FIXTURE=0 uv run pytest tests/rpc/test_event_decoding_conformance.py
```

## Update Blood

The `toolchain` field in `package.blood` pins the compiler. The `tui` package
and its transitive dependencies come from the corresponding Blood release tag.
The terminal host needs native access for input, output and terminal restoration.

1. Verify the new compiler release and update `toolchain` and the release link above.
2. Run `blood pkg update`, then `blood pkg lock`. Review the changes to commits,
   hashes and capability grants. Keep `package.blood` and `package.lock` together.
3. Repeat the build steps from a fresh directory. Check both the Ember and
   monochrome previews and confirm that quitting restores the terminal.
