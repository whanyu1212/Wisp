# Wisp Architecture

## Layer ownership

Wisp has one agent loop and a strict adapter stack:

```text
CLI / JSONL-RPC adapters -> RPC command host -> CodingSession -> AgentHarness -> run_agent_loop
```

- `run_agent_loop` owns the provider/tool-call cycle and context estimation. It does not know about
  sessions, persistence, or frontends.
- `AgentHarness` owns the in-memory transcript, queued steering and follow-ups, and cancellation.
- `CodingSession` owns project prompts, persistence, trust, tool policy, compaction, and cost.
- The RPC command host owns command scheduling, approvals, selected-session state, and runtime
  transitions.
- CLI, RPC, and TUI adapters parse input and render typed events; they do not own agent policy.

Change behavior at the narrowest layer that can express it. Do not add a frontend-specific agent
loop or move runtime behavior into an adapter.

## Finding code

Start from each layer's entry module under `src/wisp/`:

- `agent/harness/runner.py` for the transcript and queues across runs, then `agent/loop/runner.py`
  for one run. Each package keeps its configuration in `config.py`.
- `coding/session.py` for `CodingSession`; prompt assembly lives in `coding/prompt/`.
- `sessions/jsonl.py` for session persistence, with durable file handling in `sessions/file_io.py`.
- `rpc/host.py`, then `rpc/coordinator.py` and `rpc/execution.py`, for the RPC command host.
- `config/runtime.py` for `WispConfig`; `config/settings.py` resolves user and project settings.
- `trust/records.py` for project trust; `trust/permissions.py` for saved permission modes.
- `mcp/` for MCP connections, tool adaptation, and on-demand discovery.
- `events/` for the typed event vocabulary; import from `wisp.events`.

`wisp.messages` holds the provider-neutral message records and sits below `wisp.providers`:
providers know messages, and the agent knows providers. Import from defining modules rather than
restoring removed shims such as `wisp.agent.prompt` or `wisp.agent.messages`.

## Settings scripts

On a dedicated RPC connection, finish the handshake and call
`await wisp.rpc.readiness.wait_for_mcp_startup(send, receive)` before any other commands.
Send and flush the typed request, and return decoded events from the reader. With JSONL, use
`get_mcp_status`, await its matching `rpc.mcp` and successful `rpc.command.finished`, and retain
any `mcp.status.updated` received during the request. If still connecting, wait for that update
under a deadline. Avoid fixed sleeps. Read settings and await completion before submitting a
change. The host can still be busy. Never replay a write on timeout without checking its effect.

## Events and persistence

`wisp.events` defines the typed event contract. Events carry no per-event version, and backend and
frontend must be the same release. Provider streams and tool executors have strict terminal-event
ordering. After any event, command, or handshake model change, regenerate `schemas/live-rpc/` and
run `uv run python -m wisp.rpc.protocol_schema --check`. Before broad checks, run
`uv run pytest tests/rpc/test_protocol_schema.py tests/rpc/test_event_decoding_conformance.py`
to catch stale discovery and decoding fixtures. After an event-model change, also regenerate
`tests/fixtures/event_decoding_conformance.json` and check Python/Rust decoding conformance. Inspect
both transport and persistence paths and test serialization through `model_dump_json()` and
`wisp_event_from_json()`.

Agent-loop and harness lifecycle rules that later refactors must preserve — one terminal per started
turn, Ended/Ready pairing, request-boundary decisions, queue FIFO — are listed in
`references/runtime-invariants.md`. When the run's cancellation token cancels a tool batch, both
sequential and prepared execution settle unfinished calls by distinct `call_id` within the batch,
using an interrupted result when no real terminal is available. IDs are unique within a batch: the
provider response lifecycle rejects a response that repeats one before any call runs. Reusing an ID
across separate batches does not share settlement state.
Caller-scope cancellation and executor errors can leave
calls unsettled; the harness repairs them before the next provider request. Named assertions live
in `tests/support/agent_runtime.py`.

Sessions persist messages and selected raw event types through independent paths. Check
`PERSISTED_SESSION_EVENT_TYPES` before deciding whether a session schema also changes. Bump a session
entry or persisted-event-envelope schema version only when older files would be misread or rejected;
a new optional field does not require a bump. Readers accept only the current schema versions and do
not upgrade older files.

## Frontend boundary

The Rust interactive terminal frontend is a process-isolated RPC client. Python remains
the sole authority for providers, MCP, tools and managed processes, trust, approvals, protected
paths, configuration, authentication, sessions, compaction, cancellation, and durable state.

Rust may own terminal input, frame scheduling, rendering, scrolling, overlays, pickers, frontend
command correlation, and disposable presentation preferences. It must use typed, bounded,
JSON-serializable commands and events; it does not read session JSONL, credential files, or project
policy directly. Python reads current-format session history and emits current live snapshots. Protocol
types are generated from Python rather than maintained as a handwritten Rust schema.

The Python launcher remains an external supervisor for a Rust invocation. Rust owns graceful RPC
shutdown, but the launcher and an OS-level process group or job must terminate the Python backend
within a fixed deadline when Rust panics, aborts, or is killed. Backend stdin reaching EOF and Rust
destructors are not fail-safe cleanup mechanisms.

`rust/wisp-tui/src/theme_catalog.json` is authoritative for curated theme order, metadata, and
semantic colors. Theme choices and terminal opacity or blur are presentation concerns and must not
enter RPC or session persistence.

Keep untrusted output bounded and terminal-safe. A frontend may choose presentation, but it must not
reconstruct runtime or safety policy from formatted output. A missing or incompatible Rust binary
fails interactive startup with actionable installation or source-build guidance; Python print, JSON,
and RPC interfaces remain available on pure-wheel installs.
