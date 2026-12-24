# Rust TUI saved-transcript memory

## Smaller transcript entries

Boxing process cards and run summaries reduced `TranscriptEntry` from 912 to
520 bytes on macOS arm64 (Rust 1.88.0, release). At 50k messages this saved
**24.50 MiB** in the shared Rust transcript. The table counts live allocation
requests, including vector capacity and heap payloads. It excludes the Python
processes, raw pages, history window and rendering caches.

| Saved messages | Entry slots | Before (#1227) | After | Reduction |
| ---: | ---: | ---: | ---: | ---: |
| 10,000 | 16,384 | 20.89 MiB | 14.77 MiB | 29.3% |
| 50,000 | 65,536 | 89.61 MiB | 65.11 MiB | 27.3% |

For each size, a local probe seeded the HY-290 fixture below and read
`JsonlSession.read_message_page(limit=200)` back to the oldest cursor. It
fed the same snapshots in chronological order to [`project_chronological_history`](../../rust/wisp-client/src/history.rs)
in both builds. After dropping the input, it measured requested bytes released
by dropping the transcript, accounting separately for an eight-byte prompt
appended first. The append reused the vector in both builds. The original
counts matched the HY-290 measurements byte for byte.

The fixture has read tools but no process cards or run summaries. Each slot
therefore saves the full 392 bytes. A populated process card or summary now
requires its own 208-byte allocation. To check that trade-off, the same
counter measured live transcripts built with `append_prompt`, `complete_message`,
`observe_process_ended` and `attach_run_summary` as applicable. The table
shows the range across six runs per build, rounded to the nearest KiB.

| Contents | Before | After |
| --- | ---: | ---: |
| 512 prompts, each followed by a reply with a summary | 969 KiB | 681 KiB |
| 512 prompts, each followed by a completed process with a summary | 987–995 KiB | 803–811 KiB |
| 1,024 completed processes | 985 KiB | 801 KiB |
| 128 completed processes, each with a summary and no prompt | 137 KiB | 140 KiB |

The last case deliberately puts both allocations on every entry. At full
capacity this costs 24 extra bytes per entry before allocator overhead.
These measurements do not predict RSS or frame time.

## Retained memory after loading saved history (HY-290)

At 50k messages the Python session index and the objects reachable from it
accounted for about 137 MiB. The Rust client transcript held another 90 MiB.
Rust released all 251 raw pages after projecting the transcript.
The TUI row cache held about 22 KiB on the initial screen. Reducing that cache
would save little on this workload.

Measured 2026-12-24 from `cacfab3e` (#1226) on macOS arm64, CPython
3.11.14 and Rust 1.88.0, release build. The PTY harness opened disposable
sessions with the fake provider at 100×24. Each saved fixture adds one sentinel
to complete four-message turns (user, assistant with a read call, tool result,
assistant). No prompt was submitted.

### Resident memory

The following commands reproduce the workload with the unmodified release
binary. The benchmark samples each process at the ready composer and again
eight seconds later. The process-tree peak is the largest simultaneous sum
observed by the sampler, which can miss short peaks.

```bash
timeout 900 cargo build --locked --release -p wisp-tui
mkdir -p profiles
timeout 360 uv run --locked --python 3.11 python -m benchmarks.rust_tui_hydration \
  --rust-binary "$PWD/target/release/wisp-tui" \
  --runs 3 --history-messages 0,10000,50000 --no-profile \
  --ready-hold-seconds 8 --timeout-seconds 180 --output profiles/hy290-memory.json
```

Median MiB across three launches per size. Pairs show ready → eight seconds
later. All nine launches exited cleanly and restored the terminal.

| Saved messages | Launcher | Python RPC | Rust TUI | Process-tree peak |
| ---: | ---: | ---: | ---: | ---: |
| 0 | 52.8 → 51.7 | 74.0 → 71.9 | 15.8 → 14.3 | 142.9 |
| 10,000 | 54.5 → 54.5 | 108.8 → 125.8 | 83.5 → 83.7 | 264.9 |
| 50,000 | 54.4 → 49.4 | 240.2 → 317.2 | 337.0 → 231.7 | 731.1 |

The composer appeared before the numeric context reading on every resume.
A second observer replayed the same PTY output with the benchmark's
`_HydrationPaint` context check. At 50k the reading followed readiness by
2.6–5.2 seconds. All nine second samples had a numeric reading. Earlier
attempts under load with one- and five-second holds failed during 50k shutdown.
The eight-second hold worked here, but readiness alone cannot establish
that the backend has finished computing session statistics.

Memory pressure varied during the run. At 50k, eight seconds after readiness,
Rust RSS ranged from 208.6 to 337.2 MiB and Python RPC from 237.4 to 323.6 MiB. Use the
allocation measurements below to identify what stayed live.

### Live Rust allocations

| Saved messages | All live | Client transcript | Client history window | TUI row cache |
| ---: | ---: | ---: | ---: | ---: |
| 0 | 0.78 MiB | <0.01 MiB | 0 | 0 |
| 10,000 | 23.21 MiB | 20.89 MiB | 1.24 MiB | 22 KiB |
| 50,000 | 96.90 MiB | 89.61 MiB | 5.80 MiB | 22 KiB |

In a separate release build, a temporary counting allocator delegated to
`System` and tracked requested bytes on successful allocations, reallocations
and frees. Each size ran once. After the numeric context reading appeared
and the idle probes finished, the harness sent `/quit`. Before UI teardown,
the probe recorded the change in the live counter when dropping
`LiveUi.transcript_row_cache`, then `UiState.history`, then the old
`UiState.transcript` after replacing it. The transcript delta excludes the
replacement. This assigns shared storage to its last owner. The total
also includes other UI, transport and runtime allocations.

The [transcript](../../rust/wisp-client/src/transcript.rs) entry vector alone
reserved 14.25 MiB at 10k and 57 MiB at 50k. Each slot was 912 bytes. Length
and capacity were 10,001/16,384 and 50,001/65,536, leaving 5.55 and 13.51 MiB
of spare capacity respectively. These bytes are included in the transcript
column. Unused slots need not be resident.

In [`merge_hydration_page`](../../rust/wisp-client/src/reducer.rs), the probe
took a `Weak` reference to each raw page before `hydration.pages.clear()` and
checked for strong references immediately afterwards. None survived (0/51 and 0/251).
Clearing the pages and dropping the weak references reduced live allocations
by 41.15 and 205.75 MiB. Both the source pages and the projected transcript
exist during assembly. Freed pages can still contribute to RSS afterwards.

### Live Python allocations

| Saved messages | Launcher | RPC backend | JSON validation within RPC | RPC peak |
| ---: | ---: | ---: | ---: | ---: |
| 0 | 24.82 | 41.88 | — | 42.05 |
| 10,000 | 26.09 | 71.25 | 27.56 | 86.98 |
| 50,000 | 26.09 | 190.67 | 137.84 | 259.35 |

Values are MiB from a separate run per size with `tracemalloc.start(1)` in
`sitecustomize` before Wisp imports. Starting one second after the numeric
context reading, the probe collected garbage, read `get_traced_memory()` and
grouped a snapshot by line, first in the launcher and then in the backend.
The peak covers startup through that checkpoint. Pydantic's
`TypeAdapter.validate_json` call into its validator showed the most growth.
The dash means the line was outside the fresh run's top 45.
Tracing one frame identifies an allocation site, so a separate object walk
checked what retained those objects.

| Backend root, in traversal order | 10k MiB | 50k MiB |
| --- | ---: | ---: |
| `JsonlSession._entry_index` including validated entries and nested messages | 27.30 | 137.36 |
| `_session_tree` | 0.15 | 0.76 |
| `_run_snapshot` including replay rows | 0.69 | 3.43 |
| `_message_page_index` | 0.64 | 4.47 |
| `_RpcSessionState.history` | 0.08 | 0.38 |

At the same idle checkpoint in the Rust probe runs, a second probe located
live roots with `gc.get_objects()` after collection. It summed `sys.getsizeof` via
`gc.get_referents` for Wisp instances and built-in containers, skipping
classes and counting each object identity once across roots. This estimates
incremental reachable size. It overlaps the traced bytes above and omits
native storage invisible to Python.

At both sizes [replay](../../src/wisp/sessions/replay.py) and
[RPC history](../../src/wisp/rpc/session/state.py) shared every indexed
message by identity, including the sentinel (10,001 and 50,001 matches).
No `AgentHarness` was live at idle. [CodingSession](../../src/wisp/coding/session.py)
creates it for a run, so these numbers exclude active-turn copies. The
launcher held none of the session roots.

### Allocator and library mappings

In a separate launch per size, `vmmap -summary` sampled each process after
the numeric context reading and a one-second hold. For the Rust TUI, the
malloc zone totals at 10k and 50k were respectively 24.0 and 100.2 MiB
allocated, with 28.6 and 113.1 MiB reported as fragmentation in dirty and
swapped pages. That fragmentation includes nonresident bytes. It cannot
all be counted as recoverable RSS.

At 50k the Python backend's malloc zones reported 34.1 MiB allocated and
33.8 MiB of fragmentation. CPython also manages arenas outside these zones.
Read-only library mappings can be shared across processes. The zone totals,
traced allocations and RSS measure different things and cannot be added
or subtracted to infer a leak.

### What to measure next

For steady state, evaluate the layout of `TranscriptEntry` and the cost of
retaining validated entries in Python. For peak memory, measure whether
projecting pages as they are consumed can preserve chronological replay and
tool pairing across pages. Compare both peak and settled memory, resume time
and the first append before changing storage. These measurements cover the
initial viewport, without scrolling, active runs or image-heavy histories.

## Historical baseline after #605

Measured 2026-09-17 from the merged #605 tree (`f568de6`) on macOS arm64 with
Python 3.12.2 and a release Rust TUI. The saved-history fixture contains complete
four-message turns and is 5.77 MiB for 10,000 messages or 28.9 MiB for 50,000.
The PTY harness waits for the saved-history sentinel and ready composer, samples
each live process, leaves the TUI without input for one second, samples again, then checks
clean exit and terminal restoration. The opt-in stage profiler was disabled.
Raw per-run JSON is under ignored `profiles/rust-tui-memory-checkpoints.json` and
`profiles/rust-tui-memory-50k.json`.

```bash
uv run python -m benchmarks.rust_tui_hydration \
  --rust-binary "$PWD/target/release/wisp-tui" \
  --runs 3 --history-messages 0,10000 --no-profile \
  --ready-hold-seconds 1 --output profiles/rust-tui-memory-checkpoints.json

uv run python -m benchmarks.rust_tui_hydration \
  --rust-binary "$PWD/target/release/wisp-tui" \
  --runs 2 --history-messages 50000 --no-profile \
  --ready-hold-seconds 1 --timeout-seconds 180 \
  --output profiles/rust-tui-memory-50k.json
```

The local environment denied process enumeration in the default sandbox, so
these runs used the existing `.venv/bin/python` and local process-inspection
access. No provider or network request was involved.

| Saved messages | Runs | Launch to ready, median | Launcher RSS at settled | Python RPC RSS at settled | Rust TUI RSS at settled | Process-tree peak RSS |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 0 | 3 | 1.09 s | 77.1 MiB | 62.6 MiB | 20.7 MiB | 160.5 MiB |
| 10,000 | 3 | 1.79 s | 77.3 MiB | 107.5 MiB | 74.4 MiB | 259.1 MiB |
| 50,000 | 2 | 5.00 s | 77.4 MiB | 269.8 MiB | 280.5 MiB | 636.4 MiB |

At 10,000 messages, settled RSS grew by about 54 MiB in Rust and 45 MiB in
the Python RPC backend relative to a fresh session. At 50,000 messages, the
corresponding growth was about 260 and 207 MiB. The launcher stayed near 77
MiB in every condition. The backend's RSS continued rising after the ready frame:
its 10,000-message RSS was 94.0 MiB at ready and 107.5 MiB one second later;
at 50,000 it rose from about 218 to 270 MiB. Settled RSS is therefore more
representative of retained memory than the first ready-frame snapshot.

The matched Rust/Textual interaction benchmark was rerun after #605 with three
runs per renderer and 0/10,000-message conditions. Both renderers used the
same fake provider, 400-word paced response, and PTY workload. Raw results are
in ignored `profiles/rust-tui-interaction-post-hydration.json`.

| Renderer | Saved messages | Launch to ready, median | Process-tree peak RSS, median | Observed tree CPU, median | Streaming input visible, median / p95 |
| --- | ---: | ---: | ---: | ---: | ---: |
| Rust | 0 | 1.08 s | 161.3 MiB | 1,337 ms | 18.0 / 21.6 ms |
| Textual | 0 | 1.30 s | 157.3 MiB | 2,179 ms | 5.6 / 19.7 ms |
| Rust | 10,000 | 1.78 s | 282.1 MiB | 3,273 ms | 16.2 / 21.0 ms |
| Textual | 10,000 | 1.58 s | 229.0 MiB | 4,127 ms | 9.1 / 22.5 ms |

Rust is faster to the ready frame in a fresh session and uses less observed
process-tree CPU, but it is still about 0.20 s slower and has a 53 MiB higher
observed peak RSS than Textual for the 10,000-message interaction workload.
Both keep streaming input responsive on this machine. The CPU and RSS figures
include the whole process tree; the Rust-only RSS above comes from the separate
idle hydration run, not the interaction run.

These results attribute resident memory to processes, not to Rust allocation
sites or redundant transcript copies. Python and Rust both need their own
representation under the current RPC architecture; this evidence does not
show that either can be removed without changing behavior. RSS includes
allocator-retained pages and libraries. The 20 ms process-tree sampler can
miss short peaks, and the ready frame is PTY output rather than displayed
pixels. Three or two local runs are a directional baseline, not a portable
performance guarantee. The HY-290 measurements above revisit these
questions on a later build.
