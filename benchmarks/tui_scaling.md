# Headless transcript scaling

See the [Blood and Ratatui measurements](evidence/tui_scaling.md) for results
and limitations.

Build both release executables from the repository root after the
[Blood preview setup](../blood/README.md#build-the-preview) (Blood 0.0.22, locked
packages and generated logo). The existing Rust and Blood benchmarks run separately.

```sh
python3 -B blood/generate_events.py
build=$(mktemp -d)
(cd blood && blood build wisp.scaling.main --release -o "$build/scale-bench")
cargo build --release -p wisp-tui --features transcript-benchmark --example transcript_scaling
```

Use `200` for a smoke check. For evidence, run each size in a fresh process per
sample. On macOS, `/usr/bin/time -l` reports maximum resident set size in bytes
on stderr (Linux: use `/usr/bin/time -v`, KiB). Measure the executable directly:

```sh
for messages in 10000 50000 100000; do
    /usr/bin/time -l "$build/scale-bench" "$messages"
    /usr/bin/time -l ./target/release/examples/transcript_scaling "$messages"
done
```

Each invocation retains exactly `messages` alternating user and assistant entries
(`Question 1?`, `Answer 1.`, …) and prints a header and one space-separated row.
Times are integer wall-clock nanoseconds per frame, in this order:

| Column | Work |
| --- | --- |
| `first_ns` | First draw at the tail, 100×24 |
| `redraw_ns` | Mean of 200 unchanged draws |
| `up_ns`, `down_ns` | Mean per direction of 100 one-row moves up, then 100 back down, drawing after each move |
| `resize_ns` | Mean of 20 resize-and-draw frames: 80×24 and back to 100×24 ten times |

Fixture construction, visible-message and size checks, and reporting fall outside
the frame timers. Peak RSS covers the whole process, including setup. Blood runs
`draw_rpc` in `tui.TestApp`, fills the tail viewport with recent messages and
encodes ANSI in memory. Rust runs `LiveUi::draw` with Ratatui's `TestBackend`,
which applies cell updates in memory. Rust shows only the latest turn while
following the tail. The short lines fit both widths, but row spacing differs,
so scrolling the same row count crosses different numbers of messages.
No terminal I/O, RPC or provider work enters the frame timings.
