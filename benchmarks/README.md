# Benchmarks

These scenarios answer two separate questions:

- Benchmark JSON shows how cost scales and whether a change improved it.
- `cProfile` output shows which Python calls account for that cost.

Generate profile artifacts under the ignored `profiles/` directory. Compare absolute timings only
on the same machine, with the same Python build and benchmark arguments.

This directory holds the benchmark scenarios and the evidence they produced. The tests for the
scenarios themselves live in `tests/benchmarks/`: they run each scenario at a small size to check
that it still works and reports what it claims, not how fast it is. CI runs them with
`uv run pytest tests/benchmarks`.

## Evidence reports

`evidence/` keeps dated measurements and decision records behind choices that still shape the
code. Their numbers come from one machine on one date; rerun the commands inside a report before
relying on them.

| Report | What it records |
| --- | --- |
| [tool_boundary_evidence.md](evidence/tool_boundary_evidence.md) | Which built-in tool work stays in Python and which moved to Rust |
| [pending_text_rust_evidence.md](evidence/pending_text_rust_evidence.md) | The Rust pending-text kernel that native wheels use for managed process output |
| [rpc_delta_coalescing_evidence.md](evidence/rpc_delta_coalescing_evidence.md) | JSONL-RPC `message.delta` coalescing limits and their effect |
| [rust_tui_distribution_evidence.md](evidence/rust_tui_distribution_evidence.md) | Why the Rust TUI ships inside a platform `wisp-ai` wheel built with Hatchling |
| [rust_tui_transport_pressure.md](evidence/rust_tui_transport_pressure.md) | Rust TUI transport bounds: 64-event inbound queue, 64 MiB frames, five-second deadlines |
| [rust_tui_hydration_evidence.md](evidence/rust_tui_hydration_evidence.md) | Saved-history startup time before and after larger history pages |
| [rust_tui_startup_evidence.md](evidence/rust_tui_startup_evidence.md) | Fresh-launch stage breakdown and Python `-X importtime` attribution (HY-288) |
| [tui_responsiveness.md](evidence/tui_responsiveness.md) | Historical PTY comparison of Ratatui and the retired Blood preview |
| [rust_tui_memory_evidence.md](evidence/rust_tui_memory_evidence.md) | Per-process memory with 0, 10,000 and 50,000 saved messages |
| [rust_tui_e2e_evidence.md](evidence/rust_tui_e2e_evidence.md), [rust_tui_interaction_evidence.md](evidence/rust_tui_interaction_evidence.md) | The Rust/Textual comparisons made just before the Textual frontend was retired |
| [rust_tui_transcript_evidence.md](evidence/rust_tui_transcript_evidence.md) | The last recorded transcript-benchmark results (2026-09-03) |
| [tui_scaling.md](evidence/tui_scaling.md) | Historical transcript scaling comparison at 10k, 50k and 100k messages |

The Blood preview has been retired. Its [original evaluation](https://github.com/whanyu1212/Wisp/blob/v0.21.0/benchmarks/evidence/blood_tui_decision.md)
and source remain available in the 0.21.0 tag.

Reports about the retired Python/Textual frontend, and the superseded Rust TUI rollout records for
#467 and #470, were removed on 2026-10-18. Read them in the
[last tree that had them](https://github.com/whanyu1212/Wisp/tree/1724ce5df7f4592e47fce67ec67f90920f076244/benchmarks).
When you record new evidence, add it to `evidence/` and to this table, and delete reports whose
decision or subject no longer exists.

## Ratatui responsiveness

Build the terminal client and measure first paint, readiness, input echo and streamed replies
in fresh 100×24 PTYs with the offline fake provider:

```sh
cargo build --release --locked -p wisp-tui
uv run python -m benchmarks.tui_responsiveness --ratatui target/release/wisp-tui --runs 10
```

The JSON report contains individual timings under `samples.ratatui` and distributions under
`summary.ratatui`. For in-memory redraw, scroll and resize costs, see
[headless transcript scaling](tui_scaling.md).

## JSONL-RPC delta egress

Measure JSONL-RPC framing and client-side typed parsing with raw one-byte provider deltas and the
production RPC coalescer:

```bash
uv run python -m benchmarks.rpc_delta_egress \
  --response-bytes 262144 --chunk-bytes 1 --iterations 3 \
  --output profiles/rpc-delta-egress.json
```

The workload preconstructs identical typed events for both modes, then measures the RPC frame
encoder, byte sink, and normal event parser. It reports frame and wire-byte counts plus exact
reconstructed-content validation. It does not include provider latency, operating-system pipe
writes, or terminal rendering. The current decision evidence is recorded in
[`evidence/rpc_delta_coalescing_evidence.md`](evidence/rpc_delta_coalescing_evidence.md).

## Rust TUI end-to-end and interaction benchmarks

Build the Rust frontend, then run the source CLI through a real POSIX PTY with a deterministic
fake-provider prompt:

```bash
mkdir -p profiles
cargo +1.88.0 build --release -p wisp-tui
uv run python -m benchmarks.rust_tui_e2e \
  --rust-binary "$PWD/target/release/wisp-tui" \
  --runs 3 --output profiles/rust-tui-e2e.json
uv run python -m benchmarks.rust_tui_interaction \
  --rust-binary "$PWD/target/release/wisp-tui" \
  --runs 3 --history-messages 0,10000 \
  --output profiles/rust-tui-interaction.json
```

The end-to-end report has one `summary` object across all runs. The interaction report has a
`summaries` array with one entry per history size, in the order first tested. Both reports keep
the raw `samples` with one-based run numbers.

For older reports from either benchmark, select the `summaries` entries with `renderer == "rust"`.
Match interaction entries by `history_messages`. The scripts no longer accept `--renderers` or
emit `config.renderers`, `renderer`, or the per-renderer `order` field.

The end-to-end benchmark now defaults to 100 columns by 32 rows. At the previous 24 rows,
the first reply marker could scroll out of view before the default 64-word reply was painted.
Use the same terminal dimensions when comparing timings.

These scripts measure PTY-output timing, terminal restoration, and process-tree resource samples.
PTY output is a paint proxy rather than a display-photon measurement. Samples are comparable only
with the same machine, build, and workload. The historical Rust/Textual comparisons remain in
[`evidence/rust_tui_e2e_evidence.md`](evidence/rust_tui_e2e_evidence.md) and
[`evidence/rust_tui_interaction_evidence.md`](evidence/rust_tui_interaction_evidence.md); their
Textual runners were retired with the frontend.

## Rust TUI saved-history startup

Profile the source CLI's Rust startup with fresh and fully hydrated saved sessions:

```bash
uv run python -m benchmarks.rust_tui_hydration \
  --rust-binary "$PWD/target/release/wisp-tui" \
  --runs 3 --history-messages 0,10000 \
  --output profiles/rust-tui-hydration.json
```

The harness uses an opt-in `WISP_HYDRATION_PROFILE_DIR` directory for content-free Python and Rust
stage timings. It records each page read, selected-session refresh, report publication, Rust page
projection and clone, final transcript projection, and history installation alongside
launch-to-ready and observed process-tree CPU/RSS. Use `--no-profile` for the wall-clock comparison
without per-page profile file writes. Stage totals omit RPC scheduling, process startup, transport,
and drawing, so they do not sum to launch-to-ready. The before/after evidence and limitations are in
[`evidence/rust_tui_hydration_evidence.md`](evidence/rust_tui_hydration_evidence.md).

For per-process memory, add `--no-profile --ready-hold-seconds 8`. The report
samples the launcher, Python RPC backend and Rust TUI at readiness and eight
seconds later. Allow time for the backend to finish computing context usage
on large resumes. The process-tree peak covers the whole run.
See [saved-transcript memory](evidence/rust_tui_memory_evidence.md) for the
0/10k/50k measurements, allocation breakdown and checkpoint details.

## Rust TUI Transcript

Measure the production Rust transcript, viewport, Markdown/syntax, tool-card, structured-detail,
and Ratatui draw paths without terminal I/O:

```bash
mkdir -p profiles
cargo +1.88.0 run --release -p wisp-tui \
  --features transcript-benchmark --example transcript_benchmark -- \
  --entries 1000,10000,100000 --runs 5 \
  --output profiles/rust-tui-transcript.json
```

The benchmark feature is disabled in production builds and adds no benchmark framework. Each
condition uses the same rich 512-entry suffix at 100x24, then measures cold and warm frames,
PageUp/PageDown, resize, 100 growing Markdown updates with closed Rust fences, and cold opening plus
paging through the full row-budget-saturating structured diff. JSON contains only timings, bounded
work counters, environment metadata, and correctness flags—never transcript text, paths, tool
payloads, identifiers, or terminal cells. Linux CPU and machine-model metadata use `/proc` and
sysfs fallbacks when the macOS `sysctl` keys are unavailable.

`stream_process_cpu_ms` uses `getrusage` across the fixed update-and-draw region. `stream_stall_ms`
is synchronous mutation-plus-`Terminal::draw` wall time. `detail_open_ms` includes eagerly formatting
the retained rows and the first detail draw. Neither metric is event-loop, PTY, terminal-write, or
perceptual latency. Compare absolute timings only from release builds on the same machine.
Machine-independent checks assert source completeness, anchor/follow state, cache reuse, bounded
incremental parsing/highlighting, and identical visible work across transcript lengths. The release
profile measurements above are for local comparisons.

For a macOS sampling profile, build once and repeat the unchanged 100k workload long enough for
`sample` to observe it:

```bash
cargo +1.88.0 build --release -p wisp-tui \
  --features transcript-benchmark --example transcript_benchmark
target/release/examples/transcript_benchmark \
  --entries 100000 --runs 500 --output /tmp/rust-tui-profile.json >/dev/null &
pid=$!
/usr/bin/sample "$pid" 2 1 -mayDie \
  -file profiles/rust-tui-transcript.sample.txt
wait "$pid"
```

A single-entry profiling run reports `scaling_work_independent: false` because no cross-length
comparison is available. Use Linux
`perf record -g -- target/release/examples/transcript_benchmark ...` for equivalent native sampling. Raw JSON and profiles stay under ignored `profiles/`; commit only compact numeric
evidence and factual profiler conclusions. See
[`evidence/rust_tui_transcript_evidence.md`](evidence/rust_tui_transcript_evidence.md).

### Linux responsiveness budgets

The Linux Rust job runs this test in a separate process after the workspace suite.
Use the same Cargo test profile to reproduce it locally.

```bash
cargo test --workspace --all-features --lib -- --ignored --nocapture --exact \
  transcript_benchmark::responsiveness::responsiveness_budgets
```

Each of three runs starts with a fresh 10,000-entry transcript at 100×24. The test
reports the median of the three per-run p95s, with 40 samples per workload. This
keeps an isolated slow frame or a noisy run from failing CI.

| Measurement | Timed work | Limit |
| --- | --- | ---: |
| Streaming key-to-paint | Capture a key, dispatch a queued Markdown delta, apply the key and draw | 25 ms |
| Heavy tool output | Dispatch a shell progress update with 4 KiB each of stdout and stderr and draw | 25 ms |
| Scrolling | Move a page and draw, 20 pages up then 20 down | 25 ms |
| Peak resident memory | Linux process high-water mark across all three runs, including setup and caches | 128 MiB |

Three isolated invocations on a four-CPU Linux x86_64 VM (Rust 1.88.0, test
profile with debug symbols disabled, based on `b714e59b`) measured 2.8–5.7 ms
for typing, 3.8–8.0 ms for tools, 3.2–5.1 ms for scrolling and 53.9–54.6 MiB
peak RSS. The limits leave room for shared runners. Run this check after builds
finish. A competing Clippy build pushed the tool p95 to 47 ms on the same VM.

Timing ends when Ratatui finishes drawing to its in-memory backend. Checks for the
typed text, reply, tool output and viewport movement run outside the timers.
The test excludes terminal I/O, frame scheduling, and Python backend memory.
Use the process-tree benchmark above for end-to-end memory measurements.

## Managed Process Output

Run the deterministic bounded-output benchmark with production retention limits:

```bash
uv run python -m benchmarks.process_output
uv run python -m benchmarks.process_output --sizes 1048576,2097152 --output process-output.json
```

It reports per-size elapsed time, throughput, retained bytes, and exact dropped-byte
accounting while retaining only the configured output tail. Workloads cover ASCII, Unicode,
newline-heavy output, long lines, mixed line endings, and invalid UTF-8:

```bash
uv run python -m benchmarks.process_output --sizes 1048576 --track-memory
```

Measure the complete managed-process path, including child startup, pipe reads, retention, polling,
and cleanup:

```bash
uv run python -m benchmarks.managed_process_output \
  --sizes 1048576 --iterations 1 \
  --output profiles/managed-process-output.json
```

The child reads a fixture prepared outside the timed interval and writes it in configurable chunks.
The report includes process wall and CPU time, throughput, poll count, maximum poll duration, and
exact retained-plus-dropped source-byte accounting. With multiple iterations, the maximum poll spans
all measured runs while the count and byte totals describe the final run. This is a lifecycle
measurement; use the direct benchmark above to attribute time to the retention kernel.

Benchmark the conforming Rust retention kernel in a release build with the same input size, chunk
size, workloads, and production limits:

```bash
cargo run --release -p wisp-process-text \
  --example process_output_benchmark -- \
  --size 1048576 --chunk 8192 --iterations 5
```

Python and Rust both execute `tests/fixtures/pending_text_conformance.json`. The fixture checks text,
dropped and retained source bytes, and per-character source-byte provenance at every drain. Current
comparison results and the integration boundary are recorded in
[`evidence/pending_text_rust_evidence.md`](evidence/pending_text_rust_evidence.md).

## Built-in Tools

Use `repository_search` for a Python-only comparison of the public `find` and `grep`
paths. Run it on the same checkout before and after a search change:

```bash
uv run python -m benchmarks.repository_search --root . --iterations 3 \
  --output profiles/repository-search.json

# In a native wheel or development environment with wisp._native installed:
uv run python -m benchmarks.repository_search --root . --iterations 7 \
  --grep-backend python --output profiles/repository-search-python.json
uv run python -m benchmarks.repository_search --root . --iterations 7 \
  --grep-backend native --output profiles/repository-search-native.json
```

`--root` must be inside the current working directory. The tool's normal protected-path,
ignore, and symlink rules apply. The report records the observed Python-file count (capped
at 10,001), result counts and truncation, and wall/CPU time per iteration. It contains no
matched source text. `--common-token` (default `def `) and `--max-results` (default 100)
select the capped literal-grep workload; keep these and the output bounds identical between
runs. Warmup and file discovery are outside the measured intervals. The literal miss
uses NUL, which the search tools exclude from searchable text.

Use `builtin_tools` for deterministic read, directory listing, find, and grep workloads,
or to compare the public `tool.run` interface with `ConfiguredToolExecutor`:

```bash
uv run python -m benchmarks.builtin_tools
uv run python -m benchmarks.builtin_tools \
  --file-counts 1000,5000 --file-bytes 4096 --iterations 3 \
  --output profiles/builtin-tools.json
```

Fixture construction and one warmup call per path happen outside the measured interval. The read
cases compare a first page with a page near end-of-file; `ls` and `find` retain sorted prefixes;
grep covers full-tree literal, regular-expression, and case-insensitive misses plus result-capped
literal and regular-expression searches.
Use `--grep-backend python|native` for a controlled scanner comparison when the native extension is
installed. Synthetic files live in a temporary directory. Every direct result is checked against
the fixture. Both runners verify that the final direct result count and truncation match the warmup.
Executor samples also reject tool errors and unexpected truncation before they are reported.

The executor layer includes registry lookup, policy, approval bypass for pre-approved read tools,
result copying, normalization, promotion, summary generation, and construction of the terminal
event. It deliberately stops before session persistence, RPC serialization, or rendering, which
already have separate benchmarks. To isolate tool work, use `--tool-only`.

Optional layers answer "what would native code buy?":

```bash
uv run python -m benchmarks.builtin_tools --root src --iterations 5 \
  --batch-size 8 --external-ceiling --bash --grep-backend python \
  --output profiles/builtin-tools-src-python.json
```

- `--root DIR` searches an existing tree inside the working directory with the default protected
  paths. It measures a read page when a UTF-8 file is available, `find` over Python files, and
  `grep` over the whole searchable tree. Misses must return zero matches.
- `--batch-size N` runs each scenario as one model tool batch of N identical calls through the
  production `ToolBatch` scheduler twice: `batch` with the runtime's parallel-safe metadata, and
  `batch.serial` with it removed so the same scheduler runs the calls one at a time. Their ratio
  is the measured gain or loss from overlapping calls.
- `--external-ceiling` times `rg` on the same full-tree scans, including process start, as an
  all-native upper bound. CPU time for this layer excludes the child process.
- `--bash` times end-to-end `bash` tool calls through a `ProcessSupervisor` next to a bare
  `/bin/sh -c` subprocess, for a trivial command, 1 MiB of short lines, and one 1 MiB line.

Normal timing runs leave `tracemalloc` disabled. Run allocation evidence separately:

```bash
uv run python -m benchmarks.builtin_tools --file-counts 1000 --iterations 1 --track-memory
```

The current cross-layer measurements and Python/Rust ownership decision are recorded in
[`evidence/tool_boundary_evidence.md`](evidence/tool_boundary_evidence.md).

## Context Estimation

Measure the complete transcript scans performed by context estimation and fingerprinting:

```bash
uv run python -m benchmarks.context_estimation
uv run python -m benchmarks.context_estimation --messages 100,1000 --iterations 5
```

Fixture construction is outside the measured operations. The combined measurement runs both
standalone operations without sharing work.

To measure reuse across provider requests, run `uv run python -m benchmarks.context_turns`.
It runs five independent loops per fixture with a scripted provider and local tool results.
Each loop reports the first request and the median of four subsequent requests, timed from
`TurnStarted` through `MessageCompleted` including context estimation and usage observation.
The digest covers all five budgets and observation fingerprints for comparison across revisions.
The 1,000 and 5,000 message histories use 16 KiB tool results. The 50,000 message stress case
uses 256-byte results.

`benchmarks.context_estimation` also reports `accuracy` samples measuring fallback-estimator error
against checked-in `cl100k_base` token counts across representative workloads (source code, JSON
schema, large tool results, CJK, emoji, and mixed conversation).

## RPC Streaming Codec

Measure event construction, JSON serialization, validation, and their complete round trip while
holding response size constant and varying provider delta size:

```bash
uv run python -m benchmarks.rpc_streaming
uv run python -m benchmarks.rpc_streaming --response-bytes 65536 --chunk-sizes 1,32,256
uv run python -m benchmarks.rpc_streaming --response-bytes 65536 --chunk-sizes 1,32,1024 --iterations 2
```

This isolates codec overhead from subprocess pipes and terminal rendering, making event-count and
batching costs visible before considering native JSON work.

## Session Loading

Measure cold and warm newest-page reads, complete parsing, replay, older-page reads, and appends
after index initialization:

```bash
uv run python -m benchmarks.session_loading
uv run python -m benchmarks.session_loading --entries 2000,10000,50000 --iterations 1
```

Session generation is intentionally outside the reported measurements.

## CPU Profiles

The standard library profiler can run every scenario without an additional dependency:

```bash
mkdir -p profiles
uv run python -m cProfile -o profiles/process-output.prof -m benchmarks.process_output \
  --sizes 1048576
uv run python -m pstats profiles/process-output.prof
```

At the `pstats` prompt, use `sort cumulative` followed by `stats 30`. Profiling changes absolute
timings, so use ordinary benchmark runs for before/after comparisons and profiles for attribution.
The optional `--track-memory` flag records peak traced Python memory but also adds overhead; do not
compare those timings with runs where memory tracking is disabled.
