# Tool-call hardening and Code Mode hill climbing (v0.26.0–v0.26.2)

Between late November 2026 and the `v0.26.2` release (`1cfe364e`), Wisp completed two linked
reliability tracks: hardening built-in shell, file, and MCP tool calls against recurring failure
modes, and hill-climbing Code Mode's schemas, execution concurrency, approvals, discovery,
diagnostics, and state handling across pinned live eval baselines.

Across the five shared MCP orchestration tasks on `openai-codex::gpt-6.3-astra` (`effort=high`,
`on_demand`, `structured`, 3 reps per task), `codemode_only` mean calls dropped from **5.5**
(PR A+B) to **3.8** across all six tasks on `v0.26.2`, with statistically significant call
reductions on 4 of 5 shared tasks, mean tokens falling from **34,798** to **27,047**, **100%**
pass^1 and pass^3 across all 36 `v0.26.2` runs (both presentations), and **0** MCP argument
errors across 452 MCP attempts.

## 1. Built-in tool and MCP hardening (`#1305`–`#1364`)

Changes targeted failure modes observed in real sessions and eval traces, backed by deterministic
offline regressions and new eval scorecard metrics:

- **Shell diagnostics and verification (`#1305`, `#1318`–`#1321`, `#1323`, `#1325`–`#1329`,
  `#1331`–`#1336`, `#1358`–`#1359`):**
  - Classified nonzero exits into explicit backend summaries (`empty_searches`, `environment_exits`,
    `transport_exits`, `verification_exits`, and `unclassified_exits`), separated Wisp deadlines
    from shell wrapper timeouts, attributed pipeline/chain failures to the failing step, flagged
    unguarded chains that mask failures, and rejected misplaced arguments before approval.
  - Added bounded verification failure summaries, independent approvals for verification steps,
    and sanitized replay coverage in `tests/tools/shell/test_reliability_corpus.py`.
- **File, edit, and skill discipline (`#1309`, `#1317`, `#1322`, `#1324`):**
  - Located ambiguous edit matches, guided missing-file recovery, classified protected-path
    denials consistently, shortened unchanged repeated `skill` reads (`skill_reuses`), and
    tracked consecutive identical failures (`repeated_failures`).
- **MCP startup, discovery, and argument validation (`#1219`, `#1307`, `#1341`–`#1343`, `#1349`,
  `#1352`, `#1355`, `#1357`, `#1363`–`#1364`):**
  - Retried transient MCP startup failures with failing-phase reporting.
  - Ranked `tool_search` results, unified discovery onto one `tool_search`/`tool_describe` pair,
    retained scoped guidance for rejected filters/fields/entities, and added the
    `mcp_argument_errors` / `mcp_repeated_argument_errors` scorecard (`#1343`).

## 2. Code Mode foundation and hill-climbing sprint (`#1346`–`#1385`)

After bundling Monty on native targets (`#1346`), adding the scoped `mcp_call` proxy (`#1347`,
`#1368`, `#1371`), structured `result__` call envelopes (`#1350`), quota-safe `try_store`
(`#1361`), on-demand `tool_describe(name='codemode')` guidance (`#1365`), and generator
preflight (`#1370`), eight focused PRs (`v0.26.1` → `v0.26.2`) eliminated the remaining live
friction:

| Stage | PRs | Key changes |
|---|---|---|
| **PR A+B** (`62de0e14`) | `#1378`, `#1379` | Align parameter stubs with JSON schemas (`nullable`, optional unions), run preflight early, parallelize read-only MCP calls inside `asyncio.gather`/`gather_settled`, align on-demand `mcp_call` routing. |
| **PR C** (`5ba8c39c`) | `#1380` | Reuse allow rules granted earlier in a script for queued approvals, pause script wall-clock deadline during interactive approvals, resolve local `#/$defs/` output schemas. |
| **PR D** (`a5de84e9`) | `#1381` | Raise inline `tool_search` match detail cap from 1 KiB to 4 KiB to eliminate extra `tool_describe` turns; support `anyOf` and `#/definitions/` output schemas. |
| **PR E** (`9cba2038`) | `#1382` | High-precision Monty type/runtime diagnostic hints (tool shadowing, spurious imports, missing stdlib imports, dict methods on text results, `list.__len__()`) and shared policy-filtered unknown-tool suggestions across discovery and `mcp_call`. |
| **PR F** (`4eee1149`) | `#1383` | Add opt-in 52-tool `mcp-typed-incidents` task (FastMCP/Pydantic `$defs` + `anyOf` nullable models, partial health-check failures, hyphenated `mcp_call`), raise `result_types._MAX_DEPTH` to 10, relax `codemode-output-recovery` overwrite approval. |
| **Trace polish** (`1cfe364e`) | `#1384`, `#1385`, `#1386` | Coerce plain Python tuples to JSON lists in `ScriptState`, add `None`-subscript narrowing hint, type `ToolSearchTool.output_schema` items/details so `t['description']` fails at preflight, list generated `TypedDict` keys on `error[invalid-key]` (including Unicode identifiers), and keep Monty 1.7 test compatibility. |

## 3. Live evaluation progression

All rows below use `openai-codex::gpt-6.3-astra`, `effort=high`, `reps=3`,
`--mcp-tool-exposure on_demand`, `--mcp-results structured`, and `--codemode python`.
Every cell passed **3/3** (100% pass^1, 100% pass^3) with **0** errored runs, **0** timeouts,
and **0** MCP argument errors.

### `codemode_only` progression

| Task | PR A+B (`62de0e14`) calls / tokens | PR D+E+F (`4eee1149`) calls / tokens | `v0.26.2` (`1cfe364e`) calls / tokens | PR A+B → `v0.26.2` delta |
|---|---:|---:|---:|---|
| `mcp-deploy-chain` | 6.7 / 48,662 | 4.3 / 45,142 | 4.3 / 35,363 | calls `-2.3` (`*`), tokens `-13,299` |
| `mcp-failing-lint` | 4.7 / 29,620 | 3.7 / 28,002 | 3.3 / 23,515 | calls `-1.3` (`*`), tokens `-6,105` |
| `mcp-issue-parent` | 5.0 / 28,008 | 4.0 / 20,663 | 4.0 / 20,374 | calls `-1.0` (`*`), tokens `-7,635` (`*`) |
| `mcp-large-result-filter` | 5.7 / 32,851 | 3.7 / 26,690 | 4.0 / 29,328 | calls `-1.7`, tokens `-3,523` (`*`) |
| `mcp-service-alerts` | 5.3 / 34,851 | 3.7 / 26,567 | 3.3 / 25,488 | calls `-2.0` (`*`), tokens `-9,362` |
| `mcp-typed-incidents` | *(added in PR F)* | 5.3 / 40,752 | 4.0 / 28,214 | PR D+E+F → `v0.26.2`: calls `-1.3`, tokens `-12,538` |
| **Suite mean** | **5.5 / 34,798** *(5 tasks)* | **4.1 / 31,303** *(6 tasks)* | **3.8 / 27,047** *(6 tasks)* | **Requests/pass: 6.3 → 5.1 → 4.8** |

`*` marks changes whose 95% Welch t-interval excludes zero (from `evals.tool_use compare`).

### `direct_and_codemode` progression

| Task | PR A+B (`62de0e14`) calls / tokens | PR D+E+F (`4eee1149`) calls / tokens | `v0.26.2` (`1cfe364e`) calls / tokens |
|---|---:|---:|---:|
| `mcp-deploy-chain` | 11.3 / 42,061 | 10.0 / 47,938 | 9.3 / 46,975 |
| `mcp-failing-lint` | 10.0 / 32,393 | 8.0 / 30,178 | 7.3 / 29,203 |
| `mcp-issue-parent` | 6.7 / 26,654 | 5.7 / 26,412 | 5.7 / 27,799 |
| `mcp-large-result-filter` | 7.7 / 33,885 | 7.0 / 30,240 | 6.7 / 29,934 |
| `mcp-service-alerts` | 7.7 / 29,830 | 7.0 / 29,461 | 7.3 / 33,929 |
| `mcp-typed-incidents` | *(added in PR F)* | 9.3 / 31,603 | 9.7 / 34,609 |
| **Suite mean** | **8.7 / 32,965** *(5 tasks)* | **7.8 / 32,639** *(6 tasks)* | **7.7 / 33,742** *(6 tasks)* |

On `v0.26.2`, `direct_and_codemode` achieved **0/20 failed scripts** and **0 tool errors** across
all 18 runs (compared to 1 `ValueError` tuple failure on `mcp-typed-incidents` at PR D+E+F).

### Script reliability and output recovery

- **PR D+E+F (`4eee1149`) `codemode-output-recovery`** (`direct`, `text`, 3 reps): **3/3 passed**,
  **0/3 failed scripts**, **0 tool errors**, mean 3.0 calls / 85,217 tokens.
- **Targeted trace-driven polish (`#1384` + `#1385`):**
  - At PR D+E+F, 4 of the 5 failed scripts across both presentations were `ValueError: State values
    must be JSON, got tuple` (3× on `mcp-typed-incidents`, wasting 7 MCP calls each) and
    `KeyError: description` on `tool_search` (`mcp-failing-lint` rep2); the 5th was
    `error[not-subscriptable]` on a nullable `TypedDict` field (`mcp-typed-incidents` rep3).
  - On `v0.26.2`, **all three failure classes dropped to zero** across all 36 runs (0 `ValueError`
    tuple errors, 0 `tool_search` `KeyError`s, 0 `not-subscriptable` errors).
  - A focused 3-task post-`#1385` verification run (`mcp-failing-lint`, `mcp-typed-incidents`,
    `mcp-issue-parent`, `codemode_only`, commit `0c3f9fe9`) passed **9/9** with **0/29 failed
    scripts** and **0 tool errors**.

## 4. Residual friction and boundaries

- **Remaining script failures in the 6-task `v0.26.2` `codemode_only` sweep (3 of 60 scripts,
  7 of 356 nested calls = 2%):**
  1. `mcp-deploy-chain` rep3 (`runtime: RuntimeError`): misspelled tool name passed to
     `tool_describe`; PR E's `Did you mean:` hint surfaced the exact names and the next script
     succeeded.
  2. `mcp-large-result-filter` rep3 (`type: unresolved-attribute`): unannotated heterogeneous list
     caught at preflight (0 wasted calls).
  3. `mcp-typed-incidents` rep1 (`runtime: TypeError`): `callable replacement is not yet supported
     in re.sub()`, an upstream Monty stdlib limitation (3 nested calls).
- **Sample-size caveats:** With 3 reps per task, the median Welch t-interval noise floor is ~20–39%
  for calls and ~31–53% for tokens; read small per-task token fluctuations as noise and focus on
  consistent direction across tasks and intervals marked `*`.
- **Single-model coverage:** The PR A+B → `v0.26.2` series holds the model fixed at
  `openai-codex::gpt-6.3-astra` (`effort=high`). Stress-testing PR E's Monty diagnostics on a
  smaller or older model (where import/shadowing/type errors happen more often) remains a useful
  follow-up.
- **Synthetic tasks:** These six MCP tasks exercise realistic catalog sizes (up to 52 tools),
  FastMCP/Pydantic `$defs` + `anyOf` schemas, pagination, partial failures, and hyphenated proxy
  targets, but do not replace open-ended repository evaluations.

## 5. Committed baselines and reproduction

Tracked baselines under `evals/tool_use/baselines/`:

- `2026-12-31-codemode-pr-ab-codemode-only.json` (`62de0e14`, 5 tasks)
- `2026-12-31-codemode-pr-ab-direct-and-codemode.json` (`62de0e14`, 5 tasks)
- `2026-12-31-codemode-pr-def-codemode-only.json` (`4eee1149`, 6 tasks)
- `2026-12-31-codemode-pr-def-direct-and-codemode.json` (`4eee1149`, 6 tasks)
- `2026-12-31-codemode-pr-def-output-recovery.json` (`4eee1149`, 1 task)
- `2026-12-31-codemode-v0-26-2-codemode-only.json` (`1cfe364e`, 6 tasks)
- `2026-12-31-codemode-v0-26-2-direct-and-codemode.json` (`1cfe364e`, 6 tasks)

Reproduce the `v0.26.2` `codemode_only` baseline or compare against PR A+B:

```bash
uv run python -m evals.tool_use run \
  --models openai-codex::gpt-6.3-astra --effort high --reps 3 --workers 3 \
  --tasks mcp-deploy-chain,mcp-failing-lint,mcp-issue-parent,mcp-large-result-filter,mcp-service-alerts,mcp-typed-incidents \
  --mcp-tool-exposure on_demand --mcp-results structured \
  --codemode python --codemode-presentation codemode_only

uv run python -m evals.tool_use compare \
  evals/tool_use/baselines/2026-12-31-codemode-pr-ab-codemode-only.json \
  evals/tool_use/baselines/2026-12-31-codemode-v0-26-2-codemode-only.json
```
