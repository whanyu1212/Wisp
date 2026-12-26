# M5 decision: keep Wisp Blood experimental

**2026-12-26 · HY-714 · Wisp 0.20.0**

Keep `wisp-blood` available as a source-built experiment. Ratatui remains the
only interactive frontend shipped with Wisp. Keep `wisp`, `wisp tui`, native
wheels and release checks independent of the Blood toolchain. Both clients
continue to use the Python runtime for sessions, providers, tools and permissions.

Blood earns a place for further experiments because it echoes input quickly
and handles large, simple transcripts with little memory. A full visual parity
project would be premature. The two clients became ready to submit at similar
times, and the comparison leaves out much of the work people rely on Ratatui
to do during an editing session.

## What improved for the user?

The [PTY comparison](tui_responsiveness.md) ran ten times per client with
the same offline backend on one Apple M2 Mac. These are median milliseconds
to receive complete terminal updates, before a terminal emulator displays them.

| From launch or input | Blood | Ratatui |
| --- | ---: | ---: |
| Launch → first paint | 4.67 | 162.17 |
| Launch → editor visible | 4.67 | 520.81 |
| Launch → ready to submit | 508.93 | 520.81 |
| Idle draft input → echo | 0.064 | 18.28 |
| Draft input during reply → echo | 0.058 | 18.74 |
| Enter → prompt in transcript | 0.067 | 16.54 |
| Enter → first reply word | 80.72 | 127.70 |
| Enter → final reply word | 789.43 | 793.13 |

Blood lets someone start drafting almost immediately while it connects. It
still needs the backend to send. Its slowest launch to submission readiness
was 762 ms, against 564 ms for Ratatui. The small median gap gives little
reason to switch clients for startup alone.

The first reply word took 4.98 ms from RPC write to paint in Blood and
57.04 ms in Ratatui. This interval includes scheduling and Ratatui's deliberate
stream pacing. The fake provider delayed each of 18 words by 40 ms, so both
finished close together. Faster draft feedback is the clearest interactive
benefit here. A real provider, bursty Markdown and display refresh could
change what a person perceives.

## What scaled?

The [headless comparison](tui_scaling.md) used ten fresh processes per size
and client. Each cell shows **Blood / Ratatui** medians. Scroll includes
drawing after moving one row up. Resize alternates 100×24 and 80×24.

| Individual messages | Peak RSS (MiB) | Redraw (µs) | Scroll (µs) | Resize (µs) |
| ---: | ---: | ---: | ---: | ---: |
| 10,000 | 2.94 / 16.90 | 7.16 / 110.14 | 11.15 / 125.18 | 23.07 / 130.63 |
| 50,000 | 5.12 / 37.66 | 7.26 / 300.56 | 11.36 / 315.98 | 23.26 / 322.48 |
| 100,000 | 6.66 / 63.86 | 7.28 / 899.81 | 11.41 / 918.27 | 23.74 / 938.90 |

Blood's frame costs stayed nearly flat. Ratatui's increased with history
size, though both kept median scroll below 1 ms. The memory difference is
large enough to investigate further. RSS includes fixture construction and
the test backend, and excludes the Python process. Each history was already
in memory before drawing. These figures cannot predict the cost of resuming
a saved session, where Blood initially requests up to 32 recent entries.

Short alternating questions and answers fit on one line. Blood fills the
viewport and encodes ANSI; Ratatui follows the latest turn and updates a cell
buffer with a richer layout. Neither benchmark isolates the effect of the
implementation language. The linked reports include variability and rerun
instructions for both release builds.

## What would we have to maintain?

The shared runtime avoids a second implementation of tool execution, trust,
storage and provider behavior. The work left in the frontend is substantial:

- **Editing and review.** [Blood](../../blood/README.md) supports streaming,
  cancellation, session paging, model selection, file references and bounded
  diffs. It summarizes up to 32 tool calls, supports one-time approvals for
  a limited set of requests and cancels interactive trust requests. Someone
  who needs to inspect tool details, steer a turn or review a larger change
  should use [Ratatui](../../site/src/content/pages/guide/tui.md). Its paced
  Markdown, docked approvals, session tree, panels and mouse interaction also
  change the amount of work a frame does.
- **Protocol changes.** At `01b55952`, the shared fixture covers 81 event
  tags and 1,046 field variants. In 84 cases Python computes an omitted value
  while Blood and Rust require it on the wire. Regenerate the Blood reader,
  check the [decoding verdicts](../../blood/README.md#verify-event-decoding)
  and review affected command encoders, reducers and screens together. A
  generated reader alone cannot verify what the user sees or approves.
- **Release work.** Five tracked Blood files contain the Wisp version: the
  wire implementation, its test and three synthetic backends. Between
  `500af520` (0.18.1) and `16d30af3`, four commits touched the Python version
  file and eight touched the event schema. That history illustrates how often
  compatibility may need attention. Keep the exact-version handshake and
  test both ends from one revision even when their version strings agree.
- **Separate verification.** The client has 24 top-level Blood implementation
  files, 20 dedicated test files and six Expect suites, excluding probes,
  benchmarks, generated files and the package manifest. Blood 0.0.22, the
  package lock, native terminal access and the Python generator need separate
  upkeep. Stable CI does not build Blood. Anyone updating the experiment owns
  [build and terminal checks](../../blood/README.md#build-the-preview),
  including cancellation, approval safety, child cleanup and terminal recovery.
  These counts describe the work involved; we have no measured engineering hours.

## When to revisit

Keep the experiment small. Fix safety and compatibility problems before
extending it. If a Wisp change breaks the experiment, document the last
verified pair and keep stable releases moving.

Before funding broad polish, try one end-to-end editing turn on macOS and
Linux: resume a long session, stream fenced code and a table, inspect nested
tools, review an edit, then cancel with a draft in progress. Use identical
offline traces and equivalent visible detail. Check the draft, approval
decision and terminal state, and measure input latency, frame variability
and peak memory for the whole process tree. Record the work to follow a Wisp
release and a schema change.

Expand only if the workflow is safe and usable, the responsiveness or memory
benefit survives that comparison, and a maintainer can sustain the extra
checks. Retire the client if its benefit disappears at comparable detail or
the team cannot keep the protocol and safety checks current. Changing the
[shipped frontend](../../site/src/content/pages/architecture/rust-tui-boundary.md)
requires a separate release decision.
