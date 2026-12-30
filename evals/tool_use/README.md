# Tool-use evals

These evals measure how real models use Wisp's built-in tools on small synthetic tasks. They
compare Wisp *setups* with the model held fixed, for example every MCP tool shown versus on-demand
discovery, or an edit-recovery behavior on versus off. They are not a model leaderboard. Design and
decisions: [HY-443](https://linear.app/queryverse/issue/HY-443).

The suite is run by hand or on a schedule, never in CI: it calls paid models. CI tests the runner
itself (`tests/evals/`) with the `fake` provider, and runs the scripted layer,
`tests/evals/test_scripted_sequences.py`: fixed tool-call sequences on Wisp's real tools that
pin the recovery paths these tasks exercise (reading cut output with `read_output`, retrying an
ambiguous edit, finding and calling an MCP tool).

> [!WARNING]
> Runs execute real shell commands on this machine. Each run gets a fresh temporary folder, a
> private `HOME`, an allowlisted environment, and its own process group that is killed when the
> run ends, but that confines files and leftovers, not commands. Tasks are synthetic and benign,
> and each exposes only the tools it needs.

## Run

```bash
uv run python -m evals.tool_use run --models openai-codex::gpt-6.1-sol,openai::gpt-6.1-sol \
  --reps 3 --budget-usd 10 --budget-tokens 2000000
uv run python -m evals.tool_use report evals/tool_use/results/<timestamp>
```

`run` options:

| Option | Meaning |
|---|---|
| `--models` | Comma-separated `provider::model` list |
| `--reps` | Repetitions of each task and model (default 3) |
| `--tasks`, `--tags` | Run only these task ids, or tasks with any of these tags |
| `--workers` | Runs in flight at once (default 2) |
| `--project-guidance FILE` | Add experimental guidance to the trusted project prompt without writing to the fixture. Rows and suite metadata record its SHA-256 and the prompt transport. |
| `--core-prompt FILE` | Replace the built-in core instructions with an exact prompt snapshot for a controlled comparison. Rows and suite metadata record the core prompt SHA-256. |
| `--budget-usd` | Stop starting rounds once priced runs (OpenAI API) cost this much |
| `--budget-tokens` | Stop starting rounds once unpriced runs (Codex subscription) used this many tokens |
| `--env-file`, `--auth-file` | Credential sources (default: the repo's `.env` and `~/.wisp/auth.json`) |
| `--results` | Output folder (default: a new timestamped folder under `results/`) |
| `--mcp-tool-exposure` | `direct` (default) sends every MCP tool's definition; `on_demand` offers discovery via `tool_search` and `tool_describe` when available, otherwise `mcp_search` and `mcp_describe`. Direct on-demand calls use `mcp_call`. `auto`, Wisp's own default, picks one by catalog size |
| `--codemode` | `off` (default), or `python` to offer the experimental `codemode` tool; rows then also count `scripts`, `failed_scripts`, `nested_calls` and why scripts failed (`script_failures`) |
| `--codemode-presentation` | `direct_and_codemode` (default) or `codemode_only`; recorded in suite, run, and baseline metadata. Pair with `--codemode python` to compare presentations |
| `--mcp-results` | `text` (default), or `structured` to have the devhub task tools declare an output schema and return their result as data beside the same text, so a codemode script receives a typed dict. Every other tool, and every answer's text, is the same in both; an answer that is an error, such as an unknown repository, becomes a failed call |

Runs happen in rounds: one repetition of every task and model per round. The budget is checked
before each round, so a stopped suite has the same number of runs for every pairing.

## Code Mode comparison

Use the same model, repetition count, exposure and structured responses across
three runs. Start with `--tasks edit-repeated-blocks,mcp-similar-servers,mcp-deploy-chain,mcp-issue-parent`
and `--mcp-results structured --mcp-tool-exposure direct`. Give each run a separate
results directory.

| Setup | Flags |
|---|---|
| Direct tools | `--codemode off` |
| Mixed | `--codemode python --codemode-presentation direct_and_codemode` |
| Code Mode only | `--codemode python --codemode-presentation codemode_only` |

Check `codemode_offered` in `runs.jsonl` before comparing results. A requested
mode can fall back to direct tools. Missing setup data produces `null`. Compare
completion, model requests, total input and output tokens, wall seconds and
actual script use. Count failed scripts even when the final answer is correct.
`mcp_denials` counts policy and approval denials, and `mcp_unknown_tools` counts
unknown MCP targets. Neither measures a tool the model never tried.

The opt-in parent task requires an Issue schema read, a filtered list with nested
selection and a separate ID retrieval whose name contains a hyphen. A scripted
test also sends an invalid operator and checks recovery without repeating it.
The approval and shell cancellation regressions run offline under `tests/coding/`.

Run `timeout 60 uv run python -m evals.tool_use.bench_monty` for median local
latency across 30 pairs of identical, type-checked calculations. The fresh
measurement includes pool startup and teardown. The warm measurement uses a new
checkout from a pool after one warm-up. This excludes model calls and tool
schemas, and does not establish whether sharing workers in production is safe.

## Credentials

The runner follows Wisp's own resolution:

- It always passes `WISP_AUTH_FILE`. Codex signs in with OAuth, which lives only in `auth.json`.
- For the OpenAI API, Anthropic and Google it passes `OPENAI_API_KEY`, `ANTHROPIC_API_KEY` and `GOOGLE_API_KEY` from the
  runner's environment or, failing that, from the git-ignored `.env`. Wisp prefers those variables
  over a key stored in `auth.json`.

Wisp itself does not read `.env` files. The runner reads only an allowlist of provider key names
from it, because a `.env` may also set `WISP_*` variables that would silently change the setup
under test. For the same reason, and to keep other services' tokens out of the model's commands,
a run inherits only a short allowlist of the runner's variables (`PATH`, locale, temp folders,
proxies and certificate paths); setup and verify commands get the same environment without any
credentials.
Each result row records whether the credential came from the `environment` or was `stored`, never
the value. The runner stops before any run if a requested provider has no credential.

## What a run does

1. Copies the task's `repo/` fixture into a temporary folder, commits it with `git`, and runs the
   task's `setup`, if any.
2. Runs the checkout's own `wisp` (next to the `uv run` interpreter, not one on `PATH`):
   `wisp -p PROMPT --mode json --provider P --model M --yes --timeout T --max-tool-iterations N`
   with only the task's tools allowed, a private `HOME` and `WISP_TRUST=1`.
3. Runs the task's `verify` command in the folder and checks the run's events. The verifier can
   read the event log at `WISP_EVAL_EVENTS`, which is set only for verification.
4. Appends one row to `runs.jsonl`. The run's `events.jsonl`, `stderr.txt`, `verify.txt` (and
   `setup.txt`) and session are kept under `results/<task>/<provider>__<model>/rep<n>/`.

Each command runs in its own process group, which is killed when the command ends or overruns, so
a stuck build or a background process the model started does not outlive the run.

A row's `status` is:

| Status | Meaning |
|---|---|
| `passed` | `verify` exited 0, every check held, and the run finished before its deadline |
| `failed` | `verify` or a check failed; or the run hit its deadline (`timed_out`), its tool-iteration limit, or its context window |
| `errored` | The run says nothing about the task: Wisp crashed or exited badly, could not sign in, ended on a provider error, setup failed, or an MCP server did not start |

Reports leave errored runs out of pass rates and count them on their own, so a rate limit does not
read as a task failure. Rows also record tool calls by name, tool errors by `failure_code`,
repeated `bash` commands, whether `read_output` was used, tokens (including cache reads), the known
cost, provider retries, the setup hashes from `agent.started`, the Wisp version, and the commit.
A proxied `mcp_call` counts under the MCP tool it ran, so both exposure modes count calls the same
way; rows also record the exposure, the number of proxied calls, and how many of them were
rejected for their arguments.

The MCP table counts completed direct and proxied calls plus nested results
recorded by Code Mode or subagents. `mcp_attempts` excludes omitted child records
and calls without a final result. `mcp_errors` includes denials. Only structured
`invalid_arguments` errors contribute to `mcp_argument_errors`. The subset
`mcp_repeated_argument_errors` counts the same resolved tool rejecting identical
arguments again, ignoring object key order. A different outcome for that request,
a new run, an injected message or completed compaction resets the comparison.
Unresolved targets and omitted arguments cannot establish a repeat. A corrected
query hitting a second constraint is a new failure. Earlier rows without these
counts are excluded. The scorecard stores counts only.

`shell_exits` counts bash tool results with a recorded status, including zero.
`shell_timeouts` counts explicit Wisp timeouts in tool results, including managed lifetimes.
Each metric counts a managed process once across repeated polls. Jobs without a terminal
tool result are unobserved. A foreground timeout also appears among tool errors. A shell
wrapper returning 124 alone counts as a nonzero exit. The report's separate `Timed out`
column counts entire evaluation runs stopped by the runner.

`empty_searches`, `environment_exits`, `transport_exits` (including rate limits)
and `verification_exits` count nonzero exits with those backend summaries. An
unclassified exit still counts toward the total. Repeated polls count once.
`unclassified_exits` counts nonzero results with no recognized backend label.
A label can identify just the failing stage. It does not prove a root cause or a
recovery. Empty searches include complete, empty top-level npm probes. A verification
plan contributes its single aggregate exit, with individual steps in the nested audit.
The first failed step supplies the label. If it has no specific diagnosis and the
plan completed without a tool error, `Verification` identifies the operation only.
An offline uv cache miss or a native Python extension load error counts as an
environment failure. A complete, silent `rg` or `grep` search under `pipefail`
with a single print-only `sed -n '1,Np'` preview can count as an empty search.
Old rows lacking this field stay unscored. Compare like-for-like workloads and inspect
the unknown cases alongside pass rate. Run the sanitized replay and negative controls
with `uv run pytest tests/tools/shell/test_reliability_corpus.py`.

`successful_reruns` counts a foreground nonzero exit followed by a clean zero exit
with identical arguments in the same context. Empty searches, masked exits and
managed jobs do not count as recoveries. This measures exit changes only. A rerun
can succeed without resolving the underlying task.

`nonzero_exits` counts observed nonzero `bash` exit statuses independently of tool errors.
A managed process counts once even if polled again. The report shows the mean per scored run
only when all scored rows for a task/model recorded it. Missing legacy counts are not zero.
Use this alongside pass rate and repeated commands: empty searches, negative tests and finding a
real failing build can all be useful. Do not optimize it by masking failures or skipping checks.

`repeated_failures` counts the same arguments producing the same failure code again on `read`,
`ls`, `find`, `grep` or `edit` (missing path, stale input, invalid arguments or pattern), or the
same foreground shell call exiting 126 or 127 again. A different outcome for that call resets
its count of consecutive failures. Tracking starts fresh after compaction, queued user input or
a new run. It measures repeat outcomes, not whether retrying was justified or a hint was shown.

`skill_reuses` counts direct `skill` results shortened because the complete result was already in
context. These calls still count as tool calls. Both metrics are means over scored runs in the
report, with no estimate for groups missing counts from older rows.

## Report

Current models pass most tasks, so `report` leads with how much work a run took: per task and
model, mean tool calls, mean tool errors and mean tokens, then passes, pass^1, pass^k, errored and
timed-out runs and cost. Per model it prints mean calls and tokens across tasks, and the mean
pass^1 with a 95% bootstrap interval over tasks. Compare calls and tokens only over the same
tasks. pass^k (from tau-bench) is the chance that k runs of a task all pass, so it shows
reliability that a plain pass rate hides.

`Model requests / pass` counts completed assistant responses. `Tool rounds / pass` counts those
responses that requested at least one tool, even if the response requested several in a batch.
Both rates divide the work across passed and failed tasks by the number of passes. They exclude
infrastructure errors, partial responses, provider retries, compaction requests, and subagent
requests. A group with zero passes or missing counts has no rate. Older baselines retain their
original measurements.

Tokens are counted the same way for every provider. `Mean input` is every input token, `Cached` is
the part of it read from the provider's cache, and `Mean output` is the output tokens. Providers
report these differently: OpenAI's input count includes cached tokens, while Anthropic's leaves
out both the tokens read from its cache and those written to it, so a cached Anthropic run reports
a few hundred input tokens for a request of tens of thousands. The per-model `Mean tokens` is input
plus output.

`Known USD` is the cost of runs that had a price when they ran. `Est. USD` covers the runs that
had none, such as Codex subscription runs: their tokens at today's API list price for the same
model (`openai-codex` at `openai`'s prices), at the base price band. It is an estimate for
comparing setups, not what was charged, and it changes when the catalog's prices do.

For runs that offered codemode, a last table lists each model's scripts, how many failed, and why:
the failure kind, with the type checker's diagnostic code or the exception's class, such as
`type: unresolved-reference` or `runtime: KeyError`. It never quotes the error text, which can
hold local paths, so baselines keep it.

It also warns when one task and model's runs offered different tools (`tools_sha256`, from
`agent.started`), for example because an MCP server failed to connect in some runs. Compare
results only when it gives no such warning. The instructions hash is recorded but not compared: it
covers project context, which names each run's own temporary folder.

Baselines dated 2026-11-11 or earlier did not count cache writes. For Anthropic, whose cache writes are
not part of its input count, their input tokens are too low: by 13% to 28% of all tokens, going by
what those runs cost. The report warns with how many such
runs it read.

With about a dozen tasks and three repetitions, only large differences stand out from noise. Read
small differences as no difference.

## Compare and baselines

```bash
uv run python -m evals.tool_use compare evals/tool_use/baselines/<date>-current-tools.json \
  evals/tool_use/results/<timestamp>
uv run python -m evals.tool_use baseline evals/tool_use/results/<timestamp> --label current-tools
```

`compare BEFORE AFTER` pairs runs by task and model (each side a results folder, its
`runs.jsonl`, or a baseline file) and prints, per pair, passes before and after and the change in
mean tool calls, tool errors and tokens, with a 95% Welch t-interval for each change. A change
whose interval excludes zero is marked `*`. A t-interval rather than a bootstrap, because a
bootstrap over two or three runs is far too narrow; the t distribution widens the interval for
the few runs it rests on. A side needs at least two scored runs for an interval; with fewer the
cell shows `—`. Errored runs are left out of the metrics and counted in the passes column.
`(tools differ)` after a task says the two sides offered different tools, which is expected when
the tools are what changed. Tokens are input plus output, counted as in `report`, so a baseline
recorded earlier compares with a new run on the same count. `(cache writes uncounted on one side)`
says one side was recorded before cache writes were counted and the other has some: that side's
tokens are too low, so read the tokens change as overstated.
The round columns compare requests and tool rounds per pass on each side. They use the same
scored-run denominator as `report` and do not carry a Welch interval.

Each interval is 95% on its own, so across one comparison's many cells about one in twenty is
marked by chance; the output says how many to expect. Trust a change that is marked on several
tasks or models, or that holds when rerun with more repetitions, not a single `*`. The noise floor
line gives, for calls and tokens, the median interval half-width as a share of the earlier mean:
changes smaller than that are within noise. With three runs a side it is about ±25%, so this suite
detects large effects only; use more repetitions for smaller ones.

`baseline` saves a results folder as `baselines/<date>-<label>.json`: the suite's settings and,
for each run, its task, model, status, tool calls and errors, tokens, cost, setup hash and why
its scripts failed. It leaves out folders, error text and credential sources, takes only a finished results folder (one
with `suite.json`), and never overwrites an existing baseline. Baselines are
committed so later changes to Wisp's tools are compared against the same numbers. Record one on
the commit the change starts from, with the models the change will be measured on.

## Recorded results

| Baseline | What it measures |
|---|---|
| `2026-11-23-verification-rounds-before.json`, `2026-11-23-verification-rounds-after.json` | Exact prompt A/B for the wording-edit verification rule, with model-request and tool-round counts |
| `2026-11-08-current-tools.json` | All 12 tasks before the `bash` head-and-tail preview (#921) |
| `2026-11-08-bash-preview.json` | All 12 tasks after it; compare tool changes against this |
| `2026-11-08-mcp-direct.json`, `2026-11-08-mcp-on-demand.json` | The MCP tasks, 5 runs each, with every MCP tool's definition sent and with on-demand discovery |
| `2026-11-09-mcp-sweep-direct.json`, `2026-11-09-mcp-sweep-on-demand.json` | The `mcp-sweep` tasks, 5 runs each in each mode: the inventory question with 6, 12, 20, 30 and 50 tools |
| `2026-11-10-orchestration-direct.json` | The `orchestration` tasks, 5 runs each, with no codemode: the baseline codemode prototypes are compared against (HY-431) |
| `2026-11-10-codemode-off.json`, `2026-11-10-codemode-python.json` | The `orchestration` tasks and `mcp-triage`, 5 runs each on gpt-6.1-sol, gpt-5.6-luna and claude-sonnet-5-5, without and with the Python codemode tool (HY-495). Sonnet's `mcp-flaky-comments` runs errored on a `bash` schema Anthropic rejected (fixed in #957) |
| `2026-11-10-flaky-sonnet-codemode-off.json`, `2026-11-10-flaky-sonnet-codemode-python.json` | Sonnet's `mcp-flaky-comments` runs after that fix, 5 each, without and with codemode |
| `2026-11-10-on-demand-codemode-off.json`, `2026-11-10-on-demand-codemode-python.json` | The same 5 tasks and 3 models with MCP tools found on demand, without and with codemode, whose scripts call catalog tools by name (HY-498) |
| `2026-11-11-core-codemode-off.json`, `2026-11-11-core-codemode-python.json` | The 10 tasks without MCP tools, 5 runs each on the same 3 models, without and with codemode: whether offering it hurts ordinary coding work (HY-431) |
| `2026-11-11-stage2-on-demand-codemode-{off,python}.json` | The orchestration tasks and `mcp-triage` with MCP tools found on demand, without and with codemode, on the code that made codemode the default there (HY-509) |

On-demand discovery cut tokens per run by 76–77% on `mcp-triage` (102 tools) and 28–46% on
`mcp-pick-tool` (50 tools), and cost 20–34% more on `mcp-similar-servers` (6 tools), with every run
passing in both modes. On the one-question sweep it broke even at about 20 small tools, which placed
the `auto` threshold; see [the tools guide](../../site/src/content/pages/guide/tools-and-safety.md#what-on-demand-discovery-saves).

Without codemode, both models already batch: the 34 check-runs calls of `mcp-failing-lint` took
4 to 7 turns, not 36, and no task needed more than 8. So a script's room to save round trips is
small, and what it can save is tokens (100k–160k per run) and accuracy. gpt-6.1-sol passed every
run. gpt-5.6-luna passed 55% of them: it matched check results to the wrong pull requests
(0/5 on `mcp-failing-lint`), added up the comments wrongly (2/5 on `mcp-flaky-comments`), and once
named the wrong service. Those are the mistakes keeping results and their calls together in a
script should prevent.

## Verification rounds baseline

The November 23 baseline records two repetitions of eight tasks on GPT-6.2 Sol and Astra at
medium effort. It includes wording edits, a failing-test repair, configuration lookup, a
formatter followed by an edit, and a multi-file rename. Both arms passed 32/32. Requests fell
from 174 to 172 overall. The 12 matched wording-edit runs went from 54 to 43 requests and from
42 to 31 tool rounds. The multi-file rename varied in both arms. A separate Sol rename follow-up
passed twice per arm and took 20 requests before and 19 after.

The [before core prompt](guidance/2026-11-23-verification-rounds-before.txt) and
[after core prompt](guidance/2026-11-23-verification-rounds-after.txt) match the hashes saved in
the baselines. They were tested on the same working source tree using the two prompts as the
only intentional change. Request counts were recovered from the recorded events. The saved
formatter runs all showed the required reread and a successful test command. The current
formatter task names the built-in file tools and checks that sequence in the verifier. The
saved rows retain the task and fixture fingerprints from the recorded checkout.

```bash
uv run python -m evals.tool_use compare \
  evals/tool_use/baselines/2026-11-23-verification-rounds-before.json \
  evals/tool_use/baselines/2026-11-23-verification-rounds-after.json
```

For a fresh rerun, pass each saved prompt to `run --core-prompt`, set `--effort medium`, and
select the same provider-model pairs and task IDs listed in the baseline's `suite` object.

## Agent-discipline experiments

The opt-in `discipline` tasks exercise uncertain module paths, stale source-map offsets, and
formatting between a read and an edit. Their verifiers live outside the editable fixture and
reject changes to the tests/formatter. A passing run must solve the task with zero tool-invocation
errors; nonzero shell exits are a separate command outcome, not automatically an agent mistake.
The formatter verifier also checks the observed read, format, reread, edit, and successful
test sequence. The scripted tests pin out-of-bounds recovery and the read-after-format safety
guard.

```bash
uv run python -m evals.tool_use run --models openai-codex::gpt-6.1-sol --tags discipline \
  --reps 2 --workers 1 --budget-tokens 250000 --budget-usd 2 --results evals/tool_use/results/discipline-current
uv run python -m evals.tool_use run --models openai-codex::gpt-6.1-sol --tags discipline \
  --reps 2 --workers 1 --budget-tokens 250000 --budget-usd 2 \
  --project-guidance evals/tool_use/guidance/file-discipline.md --results evals/tool_use/results/discipline-guided
uv run python -m evals.tool_use compare evals/tool_use/results/discipline-current evals/tool_use/results/discipline-guided
```

Guidance is added in the eval subprocess as a trusted project prompt section. The fixture and
its Git state stay identical across arms. Baselines retain `project_guidance_sha256` and
`project_guidance_transport`. The historical November 17 run predates prompt injection and
used a fixture-level `AGENTS.md` overlay.

The [2026-11-17 experiment](reports/2026-11-17-file-discipline.md) found no demonstrated benefit:
6/6 passes and no tool errors on either side. This is a small single-model ceiling result, not
evidence that reminders never help. The candidate remains eval data; no production prompt rule
was added on the strength of it.

## Add a task

Create `tasks/<id>/` with a `repo/` fixture, a `solution/` folder holding the files that solve
it, and a `task.toml`. If a solved run also leaves files in `HOME`, such as a log a verifier
counts, put them in `solution-home/`. `tests/evals/test_shipped_tasks.py` checks that every
verifier rejects the untouched fixture and accepts the fixture with `solution/` copied over it.
Ruff and mypy skip `tasks/`, so fixtures stay byte-exact.

```toml
id = "fix-failing-test"          # must match the folder name
title = "One line saying what the task asks for"
tags = ["general"]               # general, long-output, edit, mcp, mcp-sweep, multi-read,
                                 # orchestration, scale, discipline
prompt = "What the user types"
setup = "optional command run after the fixture is committed"
verify = "{python} -m unittest -q"   # exit 0 means passed
timeout_seconds = 300
max_tool_iterations = 30
tools = ["read", "edit", "write", "bash", "grep", "find", "ls"]
mcp_servers = ["inventory"]      # optional; synthetic servers from servers/catalogs.py
opt_in = false                   # optional; true runs it only when named by id or tag

[checks]                         # optional; a passing run must also meet these
no_rerun = "make build"          # a bash command containing this may run only once
uses_tool = "read_output"
max_tool_errors = 2
```

A task's `mcp_servers` start for each run from the run's private `HOME`, and all their tools are
exposed with the built-in `tools`. `servers/catalogs.py` defines each server's tools and answers;
decoy tools return plausible wrong values rather than errors, so a model cannot find the right
tool by trying them all. A run whose server failed to start is `errored`, since that says nothing
about the model: Wisp reports it as an `MCP server … is unavailable` error, and in direct mode the
run is also missing the server's tools. On demand, the run must have been offered the three
discovery tools.

`inventory` (50 small tools), `billing`, `billing-legacy` and `billing-sandbox` keep definitions
short. `devhub` (`servers/devhub.py`) is about 100 tools of a code-hosting API with descriptions
of a few sentences and typed, partly nested parameters, close to real servers, so it measures
what large catalogs cost; `mcp-triage` uses it over several steps.

The `orchestration` tasks measure work a script could do in one tool call (HY-431, codemode):
many calls, or calls that depend on earlier answers. Their repositories live in
`servers/devhub_repos.py`, which answers only for them, so devhub's definitions and its `acme/web`
answers stay what the earlier baselines measured. They are opt-in, so a whole-suite run does not
pay for them: select them with `--tags orchestration`.

| Task | What it takes |
|---|---|
| `mcp-failing-lint` | Two pages of open pull requests, then one check-runs call for each of 34 |
| `mcp-flaky-comments` | Adding up the comments on 127 issues across two pages of 100 |
| `mcp-deploy-chain` | Run, then its commit, then the pull request it merged, then that pull request's reviews |
| `mcp-service-alerts` | A local list of 20 services, then one alerts call for each |
| `mcp-large-result-filter` | Filter release decisions from ~77 KB default pages, with required evidence beyond the model-facing cap; direct calls can recover through smaller pages |

The large-result task covers HY-511. It uses `acme/release-audit` without changing the
existing catalog definitions or other repositories' answers. A default page places a required
match at byte 69,740, beyond the 50 KB model-facing cap but within codemode's 512 KiB internal
limit. Ten-record pages fit below 50 KB, so the same task remains solvable without codemode.
The verifier requires all three matching issues and rejects closed issues, the wrong region,
and a similar but nonmatching label. The prompt does not require a script.
The [2026-11-17 HY-511 report](reports/2026-11-17-hy511.md) records GPT/Claude results,
trace evidence, budgets, reproducible commands and limitations.

Commands run with `bash -c` in the run's folder. `{python}` becomes the runner's interpreter and
`{task}` the task's own folder, so a verifier script can live beside `task.toml`, out of the
model's reach. To check that the model left a file alone, compare it with the fixture
(`cmp -s {task}/repo/FILE FILE`), not with `HEAD`, which the model can move by committing. Keep
fixtures standard-library only so runs need no installs, and make `verify` reject plausible wrong
fixes, not only accept the right one.

## Session and approval scenarios (HY-547 / HY-546)

An opt-in task may replace `prompt` with a typed `scenario`. It uses the same fixtures,
verifier, credentials, budgets, reports and baselines as one-prompt tasks. The runner starts
`wisp --mode rpc` through `evals/tool_use/rpc_transport.py`'s version-checked JSONL transport. Scenario runs never
use `--yes`; decisions below respond to actual approval requests from the command host.

```toml
opt_in = true
# Keep id, title, tags, verify, tools and resource limits as in an ordinary task.
[[scenario.steps]]
type = "prompt"
prompt = "Write exactly hello followed by a newline to ANSWER.txt using write."
[[scenario.steps.approvals]]
name = "write"
arguments = {path = "ANSWER.txt", content = "hello\n"}
approved = true
scope = "once"

[[scenario.steps]]
type = "checkpoint"
name = "saved"
[[scenario.steps]]
type = "prompt"
prompt = "Acknowledge this follow-up."
[[scenario.steps]]
type = "navigate"
checkpoint = "saved"
[[scenario.steps]]
type = "resume"
```

- `prompt`: run a user prompt to completion. Its optional approval decisions are ordered
  and must match the effective tool name and exact JSON arguments. A denied decision has
  `approved = false` and no scope. Allowed scopes are `once` and `tool_session`; a session
  grant can suppress later requests, so list only the requests expected to occur.
- `checkpoint`: record the current session and active leaf under a unique name.
- `navigate`: select an earlier checkpoint in the same session and verify the active leaf.
  This changes conversation history, not filesystem contents; it does not undo tool effects.
- `resume`: close the backend, start a fresh process, explicitly select the prior session
  and verify its active leaf. It does not rerun preceding prompts.
- `compact`: optionally supply `instructions`. Require an actual successful
  `compaction.completed` event, not merely command acknowledgement. Wisp requires at least
  two complete user turns on the selected branch before compaction.

Approval matching defaults to an exact target and JSON argument object. A decision may
list `alternative_arguments`, an array of complete argument objects accepted in addition
to `arguments`. Each variant is still an exact match, including JSON value types; extra
fields are rejected. Use explicit variants only where the task permits each operation
(for example, omitted or boolean `overwrite` for a file absent from the fixture).

Missing decisions, unexpected or mismatched requests, unsuccessful commands, wrong answers
and incomplete steps prevent a pass. Unexpected requests are denied and the scenario stops.
Transport errors remain infrastructure errors. The task timeout covers the complete scenario,
including startup, approvals and restarts; `max_tool_iterations` remains a per-prompt bound.
The outer runner retains its process-group cleanup after exit or deadline. This is process
cleanup, not an OS sandbox for untrusted commands.

`scenario-config.json` records the steps and backend command without credential values;
`scenario-result.json` records completed steps and failures. `events.jsonl` includes all
observed RPC and model events across restarts. Usage includes every prompt and compaction;
turns are summed across prompt runs. Result rows and sanitized baselines retain step counts,
requested effort and SHA-256 fingerprints for task definitions, fixture files and synthetic
MCP server sources. Raw event traces and configuration stay in git-ignored results folders.

Use `--effort` to pin the model's reasoning effort rather than relying on a provider default.
An omitted effort is recorded as null. Use a single supported effort per comparison; do not
pool runs with different effective settings. The runner still checks budgets between rounds,
so a complete multi-step round can overshoot a threshold. Estimate that round before paid runs.

### First scenario and acceptance

`session-branch-recall` gives a codeword, creates a conflicting conversation branch, returns
to the original branch, restarts, compacts, and requests one approved write of the remembered
word. Its verifier requires the original codeword exactly. The primary metric is whole-scenario
success: all transitions and approval expectations must pass and `ANSWER.txt` must be correct.
Costs, latency, script adoption/errors and repeated calls are secondary metrics. A correct file
cannot compensate for a failed earlier transition or an unexpected approval.

```bash
uv run python -m evals.tool_use run --tasks session-branch-recall \
  --models openai-codex::gpt-6.1-sol --effort medium --reps 3 --workers 1 \
  --budget-usd 5 --budget-tokens 1000000 --codemode off
```

The HY-547 foundation established deterministic coverage; it did not establish a paid
performance baseline for new capabilities. HY-511's saved GPT/Claude baselines remain evidence for single-prompt, read-only
orchestration; they do not establish state persistence or interactive approval correctness.
Run fresh controls and candidates for each future capability on the same scenario/fixture
fingerprints, model/provider/effort, permissions and output limits. Current evaluation model
scope is GPT and Claude; Gemini is excluded.

### Capability boundary

| Capability | Current foundation / evidence | Future work |
|---|---|---|
| Read-only composition, structured results, large bounded results | Existing codemode tests and HY-511 GPT/Claude baselines | Targeted regressions as capabilities change |
| Unified tool discovery | Bounded local/MCP catalog, explicit schemas and invocation contracts (HY-550) | Broader adoption and schema-cost evaluation |
| Multiple prompts, backend resume and branch selection | RPC scenarios and transactional script-state reuse/isolation tests (HY-548) | Broader live state workloads |
| Explicit compaction | Verify subsequent history and retain branch-local script state outside summary text | Broader state workloads |
| Approve once, deny, session grants | Scripted decisions exercised against the shared RPC host | Codemode inner-action approval and cancellation scenarios |
| Mutating tools inside scripts | Still prohibited by the existing read-only executor | Separate codemode policy boundary before exposing mutations |
| Persistent store/load/delete | Bounded JSON transactions, durable result snapshots, branch/resume/compaction coverage (HY-548) | Broader workload and quota evaluation |
| Recoverable text script artifacts | Process-owned saved output, line/character paging, failure recovery and bounded cleanup tests | Durable artifacts and broader live workloads |
| Image/model helpers | Not implemented | HY-546 capability slices and dedicated acceptance metrics |

Windows, interactive TUI approval UX and paid-model reliability are not established by the
foundation tests. Keep deterministic CI coverage small; live comparisons and stress sweeps
remain opt-in.


### Persistent-state pilot (HY-548)

`mcp-session-reuse` fetches open pull requests, compacts and restarts the backend, then asks a
new question about that dataset and requires one exact approved answer file. It allows the
model to choose direct calls or scripts. Whole-scenario success is primary; retained state and
post-resume fetch counts distinguish actual reuse from a lucky remembered answer. The task
uses the existing synthetic `devhub` catalog and requires no new server behavior.

Run with `--tasks mcp-session-reuse --mcp-tool-exposure on_demand --mcp-results structured
--effort medium`, comparing codemode `off`, the pre-state build with `python`, and the state
candidate with `python`. Use identical task/catalog fingerprints and provider/model settings.
[The pilot report](reports/2026-11-17-hy548.md) records outcomes, usage, reproducibility and limits.

### Output-recovery capability pilot

`codemode-output-recovery` explicitly requests a report once, then retrieves a row outside
its preview using the saved reference. This tests an instructed capability, not spontaneous
adoption or comparative efficiency. Run with `--tasks codemode-output-recovery --codemode python
--effort medium`. [The pilot report](reports/2026-11-17-output-recovery.md) retains all GPT/Claude
outcomes, including exact-approval mismatches and an ID-copying error.

### Unified-discovery pilot (HY-550)

`unified-tool-discovery` explicitly asks for local and MCP schema discovery before an
objective inventory lookup. Use `--tasks unified-tool-discovery --codemode python
--mcp-tool-exposure on_demand --mcp-results structured --effort medium`.
[The report](reports/2026-11-17-hy550.md) separates this capability probe from fresh
off/current/candidate comparisons. Ordinary tasks retained their correctness but used legacy
discovery and incurred additional schema cost; this is not an efficiency win.

### Complete-workflow contract checks (HY-552)

The deterministic layer now exercises real file and shell tools through codemode,
with a scripted provider and controlled MCP approvals. Run:

```bash
uv run pytest tests/coding/test_codemode_workflows.py \
  tests/coding/test_codemode_execution.py tests/coding/test_codemode_approvals.py \
  tests/coding/test_overflow_retry.py tests/docs/test_mcp_guide.py --durations=10
```

Acceptance is exact behavior: inspect → calculate → edit → write → shell verification;
read → decide → approve or deny a direct/proxied MCP action; serialized mutations;
protected-path and selection enforcement; and unchanged read-only subagents. A failed
script must retain completed external effects while discarding script-state writes.
Overflow recovery must not replay a script after a mutation. Cancellation must join
foreground process cleanup; explicit managed starts must remain session-owned until
stopped or the session shuts down. Parent progress must retain monotonic counters
across sequential and overlapping children, with per-child audit records intact.
Both user and caller cancellation must persist completed and interrupted child
records while discarding staged script state. The two new workflow test files ran
26 cases in 6.33 seconds locally on 2026-11-17; this is incremental test cost, not
a production latency measurement.

These are offline capability and safety checks, not evidence of model adoption,
token savings, latency improvements, or parity with Pi. No live model comparison
was run for this slice. Presentation modes and default rollout decisions still need
their separate controlled comparisons. Process tests need normal OS process access;
a sandbox that blocks `ps` cannot verify process-tree cleanup.


## Presentation rollout gate

Presentation remains opt-in; the default is `direct_and_codemode`. Deterministic tests compare
both presentations using real scripts and the same tools, including deferred guidance, fallback,
and request-schema accounting. They establish behavior, not model adoption or efficiency.

For a live comparison, hold commit, tasks, model, effort, MCP exposure, result format, and repetition
count fixed; change only `--codemode-presentation`. Use separate result folders and explicit budgets:

```bash
uv run python -m evals.tool_use run --models openai::gpt-6.1-sol --tags orchestration \
  --codemode python --codemode-presentation direct_and_codemode --reps 3 \
  --budget-usd 5 --results /tmp/wisp-presentation-direct
uv run python -m evals.tool_use run --models openai::gpt-6.1-sol --tags orchestration \
  --codemode python --codemode-presentation codemode_only --reps 3 \
  --budget-usd 5 --results /tmp/wisp-presentation-only
uv run python -m evals.tool_use compare /tmp/wisp-presentation-direct /tmp/wisp-presentation-only
```

Compare success and error rates first, then complete-run tokens, latency, tool calls, script
failures, and cost. Include local mutation/recovery and MCP tasks before proposing a new default.
Image delivery and subagent delegation are unavailable in codemode-only, so their tasks must not be
counted as equivalent capabilities. No live-model results are claimed for this presentation change.
