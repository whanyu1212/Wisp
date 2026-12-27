# Safety Boundaries

Wisp enforces independent boundaries that extension work must preserve.

## Project trust

Project trust is stored globally by canonical absolute project path. Undecided fails closed.
Project-local settings, context, and skills are not inspected until trust is established. Any future
project executable extension discovery must apply the same pre-inspection boundary; a project must
never supply its own trust decision or redirect a security-critical path.

## Tool safety and approvals

Tools declare `read`, `mutating`, or `command` safety. Exposure and approval policy are runtime
choices outside model or extension control. Extension metadata cannot grant tool access, mark an
unsafe operation approved, or bypass print-mode restrictions.

`mutating` and `command` tools need approval. Permission modes are `ask`, `auto`, `auto_commands`, and `yolo`.
Auto approves only eligible exact built-in workspace/scratch file edits on macOS/Linux; commands,
MCP mutations, Git metadata, agent-control files, and shared hard-linked files retain the ordinary
approval flow. Protected-path, write-constraint, and stale-input checks still apply. Auto edits
require atomic replacement and never use in-place write fallbacks. Auto does not assess content
safety. YOLO approves every safety class. Elevated modes are saved per project by
`wisp.trust.permissions` and last one session at most in a broad folder such as home. Auto's saved
`workspace_edit_v1` consent never authorizes automatic shell execution. Separately selecting
`auto_commands` (`/permissions auto-commands`) requires fresh `sandbox_commands_v1` consent
and macOS Seatbelt for automatic bash run/start execution. Supported pytest/unittest, Cargo
test/check/build, and npm test/build forms run sandboxed without model review; fast-path test
commands (`pytest`, `unittest`, `npm test`/`run test`, and `cargo test` with a workspace
`Cargo.lock`) run with a read-only workspace and a fresh per-command ephemeral run directory
(`TMPDIR`/`HOME`/`UV_CACHE_DIR`) deleted on exit, plus an isolated session Cargo target cache
for `cargo test`. With a read-only workspace, `ruff check .`, `cargo fmt --check` (also
`--all --check`) and `cargo clippy` with an existing workspace lockfile also skip review.
Clippy accepts `--offline`, `--workspace`, `--all-targets`, `--all-features` and an optional
`-- -D warnings` suffix on this path. Keep fixes and other arguments off this fast path.
Use `uv run --no-sync pytest` for installed Python environments; use Bash's
validated `cwd` argument for subprojects instead of shell composition. Poll/cancel of a sandboxed
job is automatic only for its owning conversation, workspace, and still-active consent. Installed
Python packages and `workspace/.venv` are read-only; credential-module source access does not
exempt credential data or explicit protections. Other eligible commands use bounded independent
no-tools review on the active provider/model; Allow is exact-call only, uncertainty/failure asks
the user, and Deny does not execute. Reviews and usage/cost are persisted separately from the
acting context. Sandboxed children inherit filesystem restrictions, TCP/UDP network denial (with
Unix sockets scoped strictly to the command's `TMPDIR`), `file-write-flags` denial, and a
controlled environment (`PYTHONUNBUFFERED=1`, `CARGO_NET_OFFLINE=true`). Sandbox failure never
silently runs unrestricted; broader authority requires explicit human approval. Pre-existing
hardlink aliases remain a known limitation: pathname restrictions are not complete credential
isolation, and writable build/reviewed commands may modify allowed workspace files. Old
command-review consent does not enable the fast path. Explicit sensitive operations, unsupported
shell syntax, MCP mutations, replacement tools, and mandatory confirmations retain human approval. A tool that sets
`confirm_every_call` (the MCP proposal tools) is never approved by Auto, YOLO, `--yes`, or a
session grant.

The agent mode is `build` or `plan`. Plan mode offers only `read` tools that build mode would offer
and narrows the tool policy to those names, so a plan-mode run cannot call a mutating tool even if
the model names one.

## Protected paths

Read and mutation tools reject configured protected paths. Wisp's own credential and settings files
(`~/.wisp/auth.json` or the configured auth path, `~/.wisp/mcp-auth.json`, the user
`~/.wisp/settings.json`, and the permissions directory) remain protected on every configuration
construction path, even when `protected_paths` is empty. Shell commands are not path-checked, which
is why command tools need approval. Extension code must use runtime tool and process APIs rather
than creating a parallel path that skips these checks.

## Stale writes

`write` and `edit` refuse with `stale_input` when an existing file was never read in the
conversation or changed since the model last read, wrote, or edited it. New files need no read.
`ToolContext.from_config` turns the check on for CLI, TUI, and RPC sessions; a bare
`ToolContext` leaves it off, so tools called directly in tests keep their old behavior.

## Process and frontend boundaries

Use the runtime-owned process supervisor for managed subprocesses. Cleanup must be bounded and
truthful. Never execute project Python in the TUI subprocess, and never send arbitrary Python or
frontend objects over RPC. Untrusted strings must be rendered as literal escaped text.
