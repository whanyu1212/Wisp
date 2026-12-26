# Blood and Ratatui responsiveness (HY-712)

**2026-12-26.** Blood painted its connecting screen much earlier and echoed edits sooner.
The difference narrowed by the time the clients could accept a prompt: median readiness
was 509 ms for Blood and 521 ms for Ratatui. Blood also had the slowest launch at
762 ms. Both finished displaying the fixed reply in about 0.8 seconds.

## Results

Milliseconds, **median / interpolated p95 / maximum** over ten fresh processes per client.
The upper percentiles describe this small sample only.

| Interval | Blood | Ratatui |
| --- | ---: | ---: |
| Launch → first nonempty paint | 4.67 / 5.00 / 5.07 | 162.17 / 192.26 / 207.27 |
| Launch → editor visible | 4.67 / 5.00 / 5.07 | 520.81 / 547.29 / 564.47 |
| Launch → ready to submit | 508.93 / 654.04 / 762.05 | 520.81 / 547.29 / 564.47 |
| Idle input → draft visible | 0.064 / 0.074 / 0.076 | 18.28 / 18.78 / 18.90 |
| Enter → prompt in transcript | 0.067 / 0.074 / 0.074 | 16.54 / 16.86 / 16.96 |
| Enter → first reply word | 80.72 / 83.12 / 83.14 | 127.70 / 128.09 / 128.25 |
| Input during reply → draft visible | 0.058 / 0.063 / 0.063 | 18.74 / 18.86 / 18.94 |
| Enter → final reply word | 789.43 / 791.22 / 791.72 | 793.13 / 800.47 / 804.26 |
| First word RPC write → paint | 4.98 / 7.49 / 7.55 | 57.04 / 57.61 / 57.64 |
| Final word RPC write → paint | 2.76 / 6.60 / 7.56 | 11.10 / 17.30 / 18.77 |

## Reproduce

Client and backend revision `16d30af3` (Wisp 0.20.0), Apple M2, 16 GiB, macOS 27.0.1
arm64, Python 3.12.12, Blood 0.0.22, Rust 1.88.0. From the repository root after
[Blood setup](../../blood/README.md#build-the-preview), use fresh output paths:

```sh
build=$(mktemp -d)
python3 -B blood/generate_events.py
(cd blood && blood build wisp.main --release -o "$build/wisp-blood")
CARGO_TARGET_DIR="$build/target" cargo build --release --locked -p wisp-tui
uv run python -m benchmarks.tui_responsiveness --runs 10 \
  --blood "$build/wisp-blood" --ratatui "$build/target/release/wisp-tui"
```

The JSON contains every sample and per-client summaries. Run on an otherwise idle
machine. The harness runs one client at a time, Blood first in odd pairs and Ratatui
first in even pairs. The binaries had already run smoke tests; caches were warm.

## Measurement boundaries

- Start immediately before launching the native executable directly in a 100×24 PTY.
  Each gets an empty project, disposable home and the same source Wisp RPC backend
  with the fake provider. This excludes the Python `wisp tui` launcher. Ratatui
  negotiates with the backend before entering its screen; Blood can draw while connecting.
- Paint means the PTY reader received a complete update. Blood's first update ends
  with cursor display; the harness answers its synchronized-output query. Subsequent
  updates and Ratatui frames end at the synchronized-update terminator. Blood emits
  the short markers together; Ratatui's incremental frames are replayed into cells.
  The timings exclude terminal emulator rendering and display refresh.
- Editor visibility uses the empty composer placeholder. Blood can accept a draft
  while connecting; readiness requires `Enter send`. Ratatui can reject submission
  during context refresh, so readiness requires its connected idle welcome with
  resolved context. Its editor and readiness appeared together in all ten runs.
  Once the client is ready, the harness writes
  an eight-character draft in one burst, waits for its echo, submits it, and checks
  for the transcript copy. A second burst must appear after the first reply word
  and before the backend sends the final word. PTY echo must be off.
- The reply has 18 words, including 12 filler words, delayed by 40 ms each. A
  benchmark-only wrapper timestamps the first RPC frame containing each boundary
  word immediately before writing it. Both processes use the same monotonic clock.
  RPC-to-paint includes pipe transit, scheduling, batching, intentional stream pacing
  and drawing. Ratatui keeps its default pacing and richer layout. This experiment
  cannot attribute the difference to language speed or predict real provider latency.
- Samples require a completed turn, successful exit, alternate-screen teardown
  and restored terminal attributes (excluding Darwin's transient `PENDIN` flag).
