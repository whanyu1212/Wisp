# Approval prompts on macOS

This offline benchmark measures how often Wisp pauses during a scripted edit, test
and fix cycle. See the [standard Cargo comparison](reports/3b3.md). The original
[v0.21.0 findings](reports/v0.21.0.md) and [per-call evidence](baselines/v0.21.0.json)
cover [#1277, item 3A](https://github.com/whanyu1212/Wisp/issues/1277).

## Run

Use a trusted checkout on macOS with Seatbelt, Wisp's development environment,
Node and npm, and Rust with Cargo, rustfmt and Clippy on PATH.
The full matrix is opt-in. It makes no model requests and the projects need no package installs.

> [!WARNING]
> This runs real commands. The simulated user grants one-time approvals for the
> scripted actions, including commands that run **outside Seatbelt**. Only run
> reviewed fixtures with trusted local tools. The private temporary directories
> and limited environment do not isolate unrestricted commands from your machine.

From the repository root:

```sh
uv run python -m evals.approvals run
uv run python -m evals.approvals report
uv run python -m evals.approvals compare evals/approvals/baselines/3b2-standard-cargo.json
```

`run` writes `results/latest.json` by default. Use `--output PATH` to retain a
run. Incomplete tasks appear in the report and make the run exit nonzero.
`report [RESULT]` and `compare BASELINE [RESULT]` can read saved results on
other platforms. Comparison requires the same recorded environment, workload
fingerprint and row order. For a different machine, rerun the base revision there.
Use `run --holdout --output results/holdout.json` separately on both revisions
after choosing a candidate. Keep those three variations out of tuning.

The standard Cargo baseline uses the 3B.2 runtime with the current benchmark
commands and version probes. To reproduce it, use the same `evals/approvals/`
files on both runtimes. The original v0.21.0 workload used `cargo gc` and has
a different fingerprint. Use `report` to inspect those historical results separately.

## What runs

`scenarios.py` defines the inputs, scripted tool calls, expected diagnostic
and final files. Each task starts in a fresh directory and session. All calls
use the project root as their working directory, with no session or saved grants.

| Tasks | Failing check, correction and verification |
| --- | --- |
| P01–P04 | Python addition bug, Ruff unused import, mypy return type, combined test/lint/type check |
| R01–R04 | Rust addition bug, compilation error, Clippy identity operation, format/lint/test/build |
| J01–J04 | Node addition bug, broken CommonJS build, local no-console rule, test/lint/build |

The 36 primary rows cover Ask, Auto edits and Auto commands. Five command
variations and six reviewer scenarios use Auto commands and are reported separately.
The three `01` tasks include a first edit that still fails. Every task must produce
its expected diagnostic, apply the fix, pass all verification commands, finish the
session and match the expected file bytes, including the JavaScript build output.
The check for expected files allows tool caches and build directories.

`runner.py` drives a real `CodingSession` and its built-in read, edit and bash
tools. The offline provider emits one tool call per turn. Independent review
requests receive `allow` (primary), `ask` (conservative), or a simulated provider
failure (unavailable). Wisp decides which commands reach review. The simulated
user checks the current call ID, tool, arguments and scope before resolving
the pending RPC approval once. Mandatory confirmations are declined. Each shell
call has a 45-second timeout and each task has a 180-second timeout.

## How to read the numbers

- A prompt is a `ToolApprovalRequested` event. A later identical tool and argument
  set within that task counts as a repeat. Review and automatic resolution events
  are separate. A preflight objection can produce a review event without a model call.
- Prompts per completed task uses only completed rows in both numerator and
  denominator. Incomplete prompts are listed separately. Completion and
  zero-interruption rates use all attempts. Other counts include all attempts.
- The process supervisor records the active Seatbelt binding at successful
  process creation and blocks an unrestricted launch without a matching one-time
  approval. This measures dispatch; OS containment invariants are tested in
  `tests/tools/test_seatbelt.py`.
- `metrics.py` distinguishes the current Seatbelt preparation and review budget
  messages, shell exit codes, and unexpected sandboxed failures containing
  `Operation not permitted`. This last signal is a diagnostic heuristic. Pytest
  cache warnings are counted separately, including on passing tests.
- The JSON keeps step IDs, actions, prompt reasons, review evidence, automatic
  rule IDs, launch mode, exit codes and outcomes. Default values are omitted.
  The benchmark stores no raw shell output or session transcript in that file.

CI can exercise the scoring, refusal and reporting paths without running the
matrix: `uv run pytest tests/evals/test_approval_evals.py`.

## Measuring command selection

The 3A matrix replays fixed commands. Use the separate selection evaluation to
see whether the Auto commands guidance changes which commands a model proposes:

```sh
uv run python -m evals.approvals.selection --provider PROVIDER --model MODEL
```

This opt-in check uses Wisp's provider credentials and can incur model costs.
It makes ten initial model requests and up to four follow-ups, with a 90-second
limit per case and arm. It sends synthetic tasks with project context disabled.
The model receives Wisp's shell schema. The evaluation never executes proposed
commands. Only the first Ruff result is simulated, with an explicit exit status.

The control uses the usual bash tool description. The second arm adds the same
Auto commands guidance a coding session receives. Each row shows whether the
model chose the target in each arm:

| Case | Target |
| --- | --- |
| `ready` | Use `uv run --no-sync pytest -q tests/test_calc.py` in a synced project. |
| `sync-needed` | Keep `uv run pytest -q tests/test_calc.py` so uv can sync. |
| `exact` | Preserve the explicitly requested command even in a synced project. |
| `lint-passes` | Request `ruff check .`, wait for success and then request `mypy calc.py`. |
| `lint-fails` | Request Ruff and stop after the failing result. |

`target` means the model chose the specified sequence. `ready` and `sync-needed`
accept `-q` immediately before or after `tests/test_calc.py`. `exact` requires the
literal command, including argument order. `chained` and `batched`
distinguish a single shell chain from multiple calls in one response. `other`
includes unrecognized spellings; exact matching intentionally makes no claims
about their equivalence. An omitted call is `missing`. Compare several runs on
the same provider and model before drawing conclusions about prompt changes.
Preserving synchronization, exact instructions and failure behavior takes
precedence over reducing prompts. Use the 3A matrix for actual approval counts.

For a free wiring check, `--provider fake --model fake` returns `missing` in
both arms. `uv run pytest tests/evals/test_command_selection.py` covers the
decision paths with scripted provider responses.

### 3B.1 observations

Three paired runs on `openai-codex::gpt-6.2-sol` after the scoring refinement:

| Target choices | Control | Auto commands guidance |
| --- | ---: | ---: |
| Synced, sync needed and exact Python commands | 9/9 | 9/9 |
| Ruff passes, then mypy | 2/3 | 3/3 |
| Ruff fails, then stop | 3/3 | 3/3 |

The control used `ruff check . && mypy calc.py` once. The chain preserves the
failure condition but requires manual approval. At the time, both separate calls
went through command review. In an earlier trial with longer guidance, the control chose the
target sequence in only 1/6 lint cases, compared with 5/6 here. The guided arm
scored 6/6 in both trials. This small sample shows variation in the control and
does not establish a reduction in human prompts.
