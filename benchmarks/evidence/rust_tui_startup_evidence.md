# Rust TUI fresh-launch startup breakdown (HY-288)

Measured 2026-11-30 on macOS arm64 (`Mac14,15`, Apple M2, Darwin 27.0.0) at commit `dc931856` (`v0.17.2`), using Python 3.12.12 (`.venv/bin/python`) and a release `wisp-tui` binary built with `rustc 1.88.0`. All timings come from disposable non-git fake-provider workspaces (`WISP_PROVIDER=fake`, `WISP_TRUST=1`, 0 saved messages) after warm OS/bytecode caches. Raw JSON and `-X importtime` captures stay under ignored `profiles/`.

```bash
cargo +1.88.0 build --release -p wisp-tui
uv run python -m benchmarks.rust_tui_hydration \
  --rust-binary "$PWD/target/release/wisp-tui" \
  --runs 5 --history-messages 0 --no-profile --ready-hold-seconds 1 \
  --output profiles/rust-tui-startup-e2e.json

.venv/bin/python -X importtime -c "import wisp.cli.application, wisp.cli.native_tui.rust_launcher" \
  2> profiles/importtime-launcher.txt
.venv/bin/python -X importtime -m wisp --mode rpc < /dev/null \
  2> profiles/importtime-rpc.txt
```

## End-to-end fresh startup and resident memory

Across 5 PTY runs in `benchmarks.rust_tui_hydration`, a fresh session reaches the ready composer (idle footer, connected model, and numeric `ctx` badge after `get_session_stats`) in **842.4 ms** median (**864.7 ms** p95; range 835.7–868.9 ms), down from the September 2026 ~1.1 s baseline (`rust_tui_hydration_evidence.md` also recorded 854 ms on 2026-11-27).

| Metric | Median | p95 | Min / Max |
| --- | ---: | ---: | ---: |
| `launch_to_ready_ms` (0 messages) | 842.4 ms | 864.7 ms | 835.7 / 868.9 ms |
| Observed process-tree CPU | 882.4 ms | 919.8 ms | — |
| Observed simultaneous peak tree RSS | 165.0 MiB | 166.2 MiB | — |

| Process | Role | Ready RSS (median) | Settled RSS (+1 s, median) |
| --- | --- | ---: | ---: |
| Outer Python launcher | `src/wisp/cli/native_tui/rust_launcher.py` | 69.9 MiB | 69.9 MiB |
| Python RPC backend | `python -m wisp --mode rpc --all-tools` | 70.2 MiB | 70.2 MiB |
| Rust TUI frontend | `target/release/wisp-tui` | 24.7 MiB | 24.7 MiB |

The outer Python launcher stays resident for the lifetime of the TUI at **69.9 MiB** (42% of settled tree RSS) to handle signal forwarding, terminal restoration, and foreground/process-group cleanup.

## Critical-path stage breakdown

Today's launch path is strictly serialized across three processes (`launcher` → `wisp-tui` → `wisp --mode rpc`): the launcher completes preflight before spawning `wisp-tui`, and `wisp-tui` awaits `rpc.handshake.accepted` before calling `open_terminal` and dispatching startup RPC commands (`rust/wisp-tui/src/lib.rs`). Isolated stage medians below come from 5 warm runs after 1 warmup (`profiles/rust-tui-startup-breakdown.json`), expressed as a share of the 842.4 ms end-to-end median.

| Process | Stage | Median | p95 | Share of E2E |
| --- | --- | ---: | ---: | ---: |
| Launcher (Python) | Spawn to `Popen(wisp-tui)` ready | **367.6 ms** | **368.7 ms** | **43.6%** |
| ↳ | *Bare Python boot (`.venv/bin/python -c pass`)* | *12.2 ms* | *12.6 ms* | *1.4%* |
| ↳ | *Eager imports (`wisp.cli.application` + launcher)* | *332.9 ms* | *333.5 ms* | *39.5%* |
| ↳ | *First-call preflight (`resolve_project_context_root`, `_ConfigOverrides.build`, `_preflight_tui_options`, `resolve_settings`)* | *21.6 ms* | *22.2 ms* | *2.6%* |
| Rust TUI (`wisp-tui`) | Cold binary spawn (`wisp-tui --version`) | **4.9 ms** | **5.4 ms** | **0.6%** |
| RPC backend (Python) | Spawn to `get_session_stats` finished | **422.9 ms** | **439.4 ms** | **50.2%** |
| ↳ | *Spawn to `rpc.handshake.accepted` (boot, imports, Typer parse, handshake)* | *350.7 ms* | *366.2 ms* | *41.6%* |
| ↳ | *Handshake to first event (`resolve_project_context_root`, `build_session_runtime` 3.0 ms, `RpcHost.create` 15.2 ms)* | *36.7 ms* | *36.9 ms* | *4.4%* |
| ↳ | *Startup batch 1 (`get_messages`, `get_state` ×2, `get_processes`, catalogs, `get_commands`, `get_skills`, `get_permissions`)* | *8.5 ms* | *8.6 ms* | *1.0%* |
| ↳ | *Follow-up `get_session_stats` (drives numeric `ctx` badge)* | *27.3 ms* | *27.9 ms* | *3.2%* |
| **Isolated sum** | **Launcher + Rust spawn + RPC to `stats`** | **795.4 ms** | — | **94.4%** |
| Residual (Rust + PTY) | `TerminalGuard::enter`, theme load, first Ratatui draw, PTY resize/read settle | **~47.0 ms** | — | **5.6%** |
| **End-to-end total** | **`launch_to_ready_ms` (median)** | **842.4 ms** | **864.7 ms** | **100.0%** |

Additional in-process observations:

- Within launcher preflight, repeated warm calls measured `16.7 ms` total: `12.8 ms` in `resolve_project_context_root` (`git rev-parse --show-toplevel`) + `_ConfigOverrides.build`, `3.8 ms` in `_preflight_tui_options` (`build_runtime` + `select_session` + `aclose`), and `0.1 ms` in `resolve_settings`.
- Both Python interpreters run `resolve_project_context_root` separately (`src/wisp/cli/application.py`), paying `git rev-parse` twice on startup (~12.8 ms each in a non-git directory).
- `CellSize::query_stdout()` in `rust/wisp-tui/src/terminal_images.rs` uses `crossterm::terminal::window_size()` (`ioctl`), not an escape-sequence round trip.
- Packaged wheel cold binary startup for `wisp-tui` is also recorded per matrix target in `rust_tui_distribution_evidence.md`.

## Python `-X importtime` breakdown

Both interpreters import almost the exact same module graph before executing a single line of TUI or RPC logic: `827` module entries (`361.6 ms` profiler self-time sum) in the launcher and `823` entries (`355.1 ms` profiler self-time sum) in `--mode rpc`. Nearly all of it comes from `import wisp.cli.application` (`338.6 ms` cumulative under `-X importtime` in RPC), where importing `wisp.cli.auth` pulls in `wisp.cli.trust` → `wisp.coding.prompt` → `wisp.coding` → `wisp.runtime` / `wisp.tools` / `wisp.events` / `pydantic` / `rich` / `httpx`.

Grouping `profiles/importtime-rpc.txt` self-times by package family (`355.1 ms` under `-X importtime`, which adds profiler overhead compared to the ~333 ms unprofiled import time):

| Package family | Modules | Self time (`-X importtime`) | Share |
| --- | ---: | ---: | ---: |
| `wisp.events` (Pydantic event schemas) | 8 | 56.0 ms | 15.8% |
| `wisp` other (`config`, `openai_compatible`, `auth`, `providers`, `mcp`, etc.) | 86 | 53.9 ms | 15.2% |
| Python stdlib / interpreter startup | 229 | 43.1 ms | 12.1% |
| `wisp.rpc` (`commands`, `host`, `execution`, `coordinator`, handlers) | 32 | 32.3 ms | 9.1% |
| `wisp.tools` (built-ins, shell supervisor, codemode, search) | 45 | 28.3 ms | 8.0% |
| `pydantic` / `pydantic_core` / `typing_extensions` | 44 | 24.6 ms | 6.9% |
| `wisp.sessions` | 12 | 21.8 ms | 6.1% |
| `jsonschema` / `referencing` / `attrs` | 40 | 17.7 ms | 5.0% |
| `rich` / `pygments` | 69 | 14.5 ms | 4.1% |
| `wisp.coding` | 24 | 11.8 ms | 3.3% |
| `anyio` | 31 | 8.8 ms | 2.5% |
| `regex` / `pathspec` | 38 | 8.3 ms | 2.3% |
| `typer` / `click` | 39 | 8.2 ms | 2.3% |
| `yaml` | 18 | 6.9 ms | 1.9% |
| `httpx` / `httpcore` / `h11` / net | 32 | 6.4 ms | 1.8% |
| Remaining packages (`packaging`, `wisp.cli`, `tomllib`, etc.) | 76 | 12.4 ms | 3.5% |

**Heavy SDK check:** `anthropic`, `openai`, `google-genai`, `mcp`, and `cryptography` are **not imported** on either the launcher path, the `--mode rpc` handshake path, or `build_runtime` / `build_session_runtime(connect_mcp=False)`. (`pygments` adds only ~2.8 ms via `rich`.)

## Key takeaways for follow-ups

1. **Duplicated Python import cost dominates (~81% of launch time):** Across the two Python processes, eager launcher imports (`332.9 ms`) plus RPC pre-handshake after bare Python boot (`350.7 - 12.2 = 338.5 ms`) total **~671 ms** (~80% of the 842.4 ms launch, or ~696 ms / 83% including both 12.2 ms interpreter boots) importing the same 820+ modules (`wisp.events`, `wisp.rpc`, `wisp.tools`, `wisp.coding`, `pydantic`, `jsonschema`, `httpx`, `rich`).
2. **Targets for `HY-610` (lazy imports):** Provider SDKs (`anthropic`, `openai`, `google-genai`, `mcp`, `cryptography`) are already lazy at startup. The actual import wins come from:
   - keeping the outer TUI launcher (and `wisp.cli.entrypoint` / `application.py`) from importing `wisp.coding`, `wisp.rpc`, `wisp.tools`, and `wisp.events` before deciding to launch the Rust TUI (saves up to **~300–330 ms** in the outer launcher alone);
   - deferring unused CLI subcommands (`auth`, `mcp`, `update`, `skills`) and heavy `--mode rpc` runtime modules until after `rpc.handshake.accepted` or first use (shifts work out of the pre-handshake critical path and trims `--mode rpc` startup).
3. **Targets for `HY-613` (launch topology / `exec` vs native entrypoint):**
   - Replacing `subprocess.Popen` with `os.execv` in the Python launcher reclaims the **69.9 MiB (42%)** resident launcher RSS, while still paying whatever Python boot, imports, and preflight run before `exec` (so latency savings depend on how much `HY-610` defers first).
   - Bypassing the outer Python process altogether with a thin native entrypoint before `wisp-tui` targets the full **367.6 ms (44%)** outer Python startup and preflight (assuming any required preflight moves or defers to `wisp-tui` / the RPC backend), which overlaps with rather than stacks on top of `HY-610`'s ~300–330 ms launcher import savings.
   - Because signal forwarding, terminal restoration, and foreground/process-group cleanup (`rust_launcher.py`) are a reliability boundary (`AGENTS.md`), moving them into Rust in either approach requires adversarial process-cleanup tests before changing topology.
4. **Overlapping init without removing the launcher saves little:** `TerminalGuard::enter` + first draw is small (~47 ms including PTY settle) compared to the two ~350 ms Python boots.

## Limitations

- Single macOS arm64 host (`Mac14,15`, Apple M2) with warm filesystem and `.pyc` caches; first-launch bytecode compilation after package install is slower.
- Non-git disposable fake-provider workspace (`WISP_PROVIDER=fake`, `WISP_TRUST=1`); real Git repositories add `git status` cost during prompt/session setup, and real MCP servers connect asynchronously post-startup.
- `launch_to_ready_ms` observes PTY output rather than displayed pixels, and `psutil` sampling runs at 20 ms intervals.

## HY-610: lazy CLI, launcher, and RPC pre-handshake imports

Measured 2026-11-30 on the same Apple M2 macOS arm64 host and release `wisp-tui` binary after making package roots (`wisp.coding`, `wisp.providers`, `wisp.rpc`, `wisp.runtime`) PEP 562 lazy, deferring CLI subcommand/mode imports in `wisp.cli.{application,auth,mcp,output,skills,trust,types,update}`, splitting pre-handshake imports from `wisp.rpc.host` / `wisp.rpc.commands` in `wisp.cli.{rpc,rpc_transport}`, and validating built-in TUI providers without `build_runtime()` in `wisp.cli.native_tui.launch` (`BUILTIN_PROVIDER_NAMES`).

| Metric (median, 5 runs) | Baseline (`4afd0754`) | After HY-610 | Delta |
| --- | ---: | ---: | ---: |
| `launch_to_ready_ms` (0 messages E2E) | 842.4 ms | 706.8 ms | -135.6 ms (-16.1%) |
| Observed process-tree CPU | 882.4 ms | 693.6 ms | -188.8 ms (-21.4%) |
| Observed simultaneous peak tree RSS | 165.0 MiB | 145.2 MiB | -19.8 MiB (-12.0%) |
| Settled launcher RSS (+1 s) | 69.9 MiB | 50.4 MiB | -19.5 MiB (-27.9%) |
| `wisp --version` subprocess (`python_cli_version_ms`) | 393.1 ms | 60.3 ms | -332.8 ms (-84.7%) |
| Launcher spawn to `Popen(wisp-tui)` ready | 367.6 ms | 223.6 ms | -144.0 ms (-39.2%) |
| RPC spawn to `rpc.handshake.accepted` | 350.7 ms | 111.5 ms | -239.2 ms (-68.2%) |
| RPC handshake to first event | 36.7 ms | 274.5 ms | +237.8 ms (moved post-handshake) |
| RPC spawn to `get_session_stats` finished | 422.9 ms | 425.2 ms | +2.3 ms (unchanged total) |
| Launcher `-X importtime` entries / self-time | 827 / 361.6 ms | 264 / 55.9 ms | -563 mods (-84.5%) |
| RPC pre-handshake `-X importtime` entries / self-time | 823 / 355.1 ms | 394 / 108.6 ms | -429 mods (-69.4%) |

Separately, replacing per-entry `RpcProjectFile.model_dump_json()` in `src/wisp/rpc/handlers/project_files.py` (`project_files_report`) with exact UTF-8 byte-length accounting cut a 10,000-entry `ProjectSnapshot` report from **26.29 ms** to **20.27 ms** (-22.9%, 10-iteration mean, dominated thereafter by `RpcProjectFile` Pydantic validation). Note that `src/wisp/sessions/summaries.py` already scanned `/resume` summaries via `json.loads()` without Pydantic validation.
