# Blood and Ratatui transcript scaling (HY-713)

**2026-12-26.** Both clients rendered and navigated all three histories. At 100,000
messages, Blood used 6.66 MiB peak RSS and Ratatui used 63.86 MiB in these headless
processes. Blood's median single-row scroll stayed near 11 µs across sizes. Ratatui's
rose from about 125 µs to 915 µs. Both clients kept the median scroll under 1 ms.

## Results

Ten fresh processes per client and size. Each cell gives the **median (minimum–maximum)**
across processes. Timings are microseconds per frame. Except for the single first draw,
each process reports a batch mean, so the ranges describe variation between runs and
can hide individual slow frames.

| Messages | Client | First draw (µs) | Unchanged redraw (µs) | Peak RSS (MiB) |
| ---: | --- | ---: | ---: | ---: |
| 10,000 | Blood | 58.17 (51.83–69.50) | 7.16 (6.95–8.16) | 2.94 (2.91–2.94) |
| 10,000 | Ratatui | 449.48 (438.29–6301.29) | 110.14 (106.88–117.62) | 16.90 (16.81–16.95) |
| 50,000 | Blood | 59.56 (50.92–65.92) | 7.26 (7.11–7.79) | 5.12 (5.12–5.17) |
| 50,000 | Ratatui | 1187.73 (1151.00–1208.12) | 300.56 (287.41–324.34) | 37.66 (37.59–38.09) |
| 100,000 | Blood | 62.88 (57.92–67.00) | 7.28 (7.12–7.71) | 6.66 (6.66–6.70) |
| 100,000 | Ratatui | 2358.58 (2284.88–2624.50) | 899.81 (879.00–955.62) | 63.86 (63.78–63.92) |

| Messages | Client | Up (µs) | Down (µs) | Resize (µs) |
| ---: | --- | ---: | ---: | ---: |
| 10,000 | Blood | 11.15 (11.04–12.65) | 10.94 (10.83–12.91) | 23.07 (22.21–24.79) |
| 10,000 | Ratatui | 125.18 (124.58–133.35) | 125.91 (125.15–133.13) | 130.63 (126.62–138.35) |
| 50,000 | Blood | 11.36 (11.13–11.95) | 11.23 (11.07–12.18) | 23.26 (22.52–24.00) |
| 50,000 | Ratatui | 315.98 (309.15–361.25) | 312.88 (308.90–378.42) | 322.48 (311.63–458.99) |
| 100,000 | Blood | 11.41 (11.20–11.94) | 11.17 (11.01–11.71) | 23.74 (23.14–24.52) |
| 100,000 | Ratatui | 918.27 (890.14–935.25) | 912.59 (903.32–1046.21) | 938.90 (913.18–1131.53) |

## Method and scope

See the [original comparison commands](https://github.com/whanyu1212/Wisp/blob/01b55952268ae1676d97c1125b66c3ff588797c6/benchmarks/tui_scaling.md)
or the [current Ratatui benchmark](../tui_scaling.md). Clients based on
`16d30af3`, Blood 0.0.22 and Rust 1.88.0, Apple M2, 16 GiB, macOS 27.0.1 arm64.
After 200-message smoke runs, repeat the ascending size sweep ten times, switching
which client runs first each sweep. Run one executable at a time. Divide the macOS
`/usr/bin/time -l` maximum resident set size in bytes by 1,048,576 for MiB.

- Both fixtures retain the same alternating short questions and answers, from
  5,000 to 50,000 pairs. Rendering starts with a populated history at 100×24.
  Check the tail, redraw 200 times, move up 100 rows and back down 100, then
  alternate 80×24 and 100×24 for 20 frames. Each process checks visible content,
  scroll recovery and resize dimensions outside the frame timers.
- Peak RSS includes fixture construction, display checks, allocation peaks and
  the rest of the benchmark executable. It excludes the Python backend. It cannot
  predict memory after loading a saved session page by page.
- The workloads match input and navigation, while the views retain their own
  layouts and rendering features. Blood fills the viewport and encodes ANSI in
  memory. Ratatui follows the latest turn, draws richer UI and updates a test
  cell buffer. A row can represent different amounts of content. No terminal
  scheduling, input, RPC traffic, rich Markdown or tool-heavy sessions are measured.
  The results describe these client paths; they cannot isolate compiler or language
  effects or establish a performance advantage at feature parity.
