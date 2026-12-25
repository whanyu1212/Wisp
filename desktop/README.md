# Wisp Desktop

Standalone GPUI desktop shell (`wisp-desktop`) sharing `wisp-client` and `wisp-protocol` over per-workspace stdio JSONL-RPC (`wisp --mode rpc`).

This crate intentionally keeps its own `[workspace]` and toolchain (`desktop/rust-toolchain.toml`, Rust 1.89+) outside the root Cargo workspace (`desktop` is listed under `exclude` in root `Cargo.toml`) so `gpui-kit` MSRV upgrades never affect `wisp-tui` CI (`1.88.0`).

## Version Contract

`wisp-desktop` must match `pyproject.toml` (`wisp.__version__`) at release boundaries. The backend rejects mismatched clients during the RPC handshake (`BackendVersionMismatch`). Pre-release Cargo versions (`0.17.2-alpha.1`, `0.17.2-rc.1`) translate to PEP 440 spelling (`0.17.2a1`, `0.17.2rc1`) via `wisp_client::lifecycle::python_package_version`.

## Backend Executable Resolution

When launching `wisp --mode rpc --cwd <workspace> --all-tools`, `desktop/src/launch.rs` searches in strict order:

1. **`WISP_DESKTOP_BACKEND_BIN` environment override**
   Must point to an existing regular executable file via an **absolute path** (relative paths are rejected). The variable is stripped from the spawned child environment.
2. **Packaged bundle sidecars relative to the desktop binary (`current_exe`)**
   - macOS `.app` bundle (`<App>.app/Contents/MacOS/wisp-desktop`):
     1. `<App>.app/Contents/Resources/wisp/bin/wisp`
     2. `<App>.app/Contents/MacOS/wisp-backend`
   - Flat packaged directory (`<exe_dir>/wisp` / `wisp.exe`, then `<exe_dir>/backend/wisp` / `wisp.exe`).
3. **Source-checkout virtual environment (debug/dev builds only)**
   When built with debug assertions, walks ancestors of the running binary and `CARGO_MANIFEST_DIR` looking for a verified Wisp repository root (`pyproject.toml` for `wisp-ai` paired with `src/wisp/`) containing `.venv/bin/wisp` (Unix) or `.venv\Scripts\wisp.exe` (Windows). Release builds skip compile-time manifest paths and source-tree probing.
4. **Ambient `PATH` fallback**
   Searches only **absolute** directory entries on `PATH` for `wisp` (`wisp.exe`), ignoring empty or relative segments (such as `.`).

## CLI Flags & Environment Variables

| Option / Env Var | Purpose |
| --- | --- |
| `--cwd <path>` / `--project-dir <path>` | Workspace directory passed to `wisp --mode rpc --cwd`. |
| `WISP_DESKTOP_WORKSPACE` | Fallback workspace directory when `--cwd` is omitted (defaults to current working directory). |
| `--provider <name>` | Override the active model provider (e.g. `--provider fake` for smoke testing). |
| `--session-dir <path>` | Override the JSONL session storage directory passed to the backend. |
| `WISP_DESKTOP_BACKEND_BIN` | Absolute path override to the `wisp` executable. |

## Development & Verification

Ensure the Python environment exists at repo root (`uv sync --locked`), then from `desktop/`:

```bash
cd desktop
cargo check
cargo clippy --all-targets -- -D warnings
cargo test
```

Launch the desktop window against a test workspace with the deterministic `fake` provider:

```bash
cd desktop
cargo run -- --cwd /path/to/workspace --provider fake
```

Closing the window sends an RPC `shutdown` command via `wisp_client::lifecycle::ShutdownObservation` and awaits clean subprocess termination before exiting.
Once the writer finishes, the desktop and terminal clients allow two seconds for a successful shutdown reply.
With that reply, they allow up to six seconds total from writer completion for the backend to exit and its output stream to close.
Both clients return as soon as shutdown completes. A timeout still triggers process cleanup.
