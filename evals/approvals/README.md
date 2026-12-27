# Approval prompts on macOS

This offline benchmark measures how often Wisp pauses during a scripted edit, test
and fix cycle. See the [v0.21.0 findings](reports/v0.21.0.md) and
[per-call evidence](baselines/v0.21.0.json) for [#1277, item 3A](https://github.com/whanyu1212/Wisp/issues/1277).

## Run

Use a trusted checkout on macOS with Seatbelt, Wisp's development environment,
Node and npm, Rust with rustfmt and Clippy, and the `cargo-gc` subcommand on PATH.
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
uv run python -m evals.approvals compare evals/approvals/baselines/v0.21.0.json
```

`run` writes `results/latest.json` by default. Use `--output PATH` to retain a
run. Incomplete tasks appear in the report and make the run exit nonzero.
`report [RESULT]` and `compare BASELINE [RESULT]` can read saved results on
other platforms. Comparison requires the same recorded environment, workload
fingerprint and row order. For a different machine, rerun the base revision there.
Use `run --holdout --output results/holdout.json` separately on both revisions
after choosing a candidate. Keep those three variations out of tuning.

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
