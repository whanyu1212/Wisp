---
title: Providers & auth
description: Configure OpenAI Codex OAuth, API keys, DeepSeek, xAI, Anthropic, Google, and custom OpenAI-compatible endpoints.
route: guide/providers.html
section: using
order: 3
layout: docs
listed: true
searchable: true
---

# Providers & auth

| Provider | Credentials |
|---|---|
| `openai-codex` *(default)* | ChatGPT Plus/Pro via device-code OAuth — TUI `/connect` |
| `openai` | Stored API key or `OPENAI_API_KEY` |
| `xai` | Stored API key or `XAI_API_KEY` |
| `deepseek` | Stored API key or `DEEPSEEK_API_KEY` |
| Custom OpenAI-compatible name | Stored API key, `<PROVIDER_NAME>_API_KEY`, or fallback `OPENAI_COMPATIBLE_API_KEY`; endpoint configured in user settings or `WISP_OPENAI_COMPATIBLE_CONFIG` |
| `anthropic` | Stored API key or `ANTHROPIC_API_KEY` |
| `google` | Stored API key, `GOOGLE_API_KEY`, or `GEMINI_API_KEY` |
| `fake` | None — deterministic offline provider for tests and smoke runs |

```bash
wisp -p "hello" --provider anthropic --model claude-sonnet-5
wisp -p "explain this repository" --provider xai --model grok-4.6
wisp -p "review this change" --provider deepseek --model deepseek-v4-pro
```

If a request fails or is cancelled before a reply, you can send another prompt in the same
session. Wisp keeps both prompts in the transcript but sends consecutive prompts as one user
message, so endpoints that require alternating roles can continue.

## DeepSeek Chat Completions

The built-in `deepseek` provider uses DeepSeek's OpenAI-format Chat Completions API at
`https://api.deepseek.com`. Set `DEEPSEEK_API_KEY` or store a key with `/connect deepseek`.
Wisp enables thinking mode, streams reasoning separately from final text, and preserves DeepSeek's
native `reasoning_content` inside provider-local continuation state so thinking-mode tool rounds can
be continued correctly. Context caching is automatic on DeepSeek's service.

The model catalog lists `deepseek-v4-pro` and `deepseek-v4-flash`, each with `low`, `high`, and
`max` effort. DeepSeek's peak/off-peak prices are not currently estimated because Wisp's catalog
does not yet represent time-of-day rates.

## xAI Responses API

The built-in `xai` provider uses xAI's stateful Responses API at `https://api.x.ai/v1`, not the
legacy Chat Completions endpoint. Set `XAI_API_KEY` or store a key with `/connect xai`. Wisp streams
text and summarized reasoning, supports parallel client-defined function tools, and continues tool
rounds with xAI response IDs.

Native HTTP continuation stores response state on xAI's servers. xAI documents a 30-day retention
period for stored responses; Wisp explicitly enables storage to preserve reasoning and tool state
across continued requests. xAI's hosted web search is available through the
[web search setting](#web-search). Stateless/ZDR continuation over xAI's WebSocket transport and
xAI-hosted X, code-execution, file-search, and MCP tools are not currently enabled by Wisp.

## OpenAI-compatible endpoints

OpenAI-compatible Chat Completions endpoints can be configured in the user settings file or with
the `WISP_OPENAI_COMPATIBLE_CONFIG` environment variable. Project settings cannot redirect requests
carrying your credentials. For example, OpenRouter in `~/.wisp/settings.json`:

```json
{
  "provider": "openrouter",
  "model": "anthropic/claude-sonnet-4",
  "openai_compatible": {
    "provider_name": "openrouter",
    "base_url": "https://openrouter.ai/api/v1",
    "default_model": "anthropic/claude-sonnet-4"
  }
}
```

For an environment-only deployment, set the same inner object as JSON. It overrides the
`openai_compatible` object from the user settings file:

```bash
export WISP_OPENAI_COMPATIBLE_CONFIG='{"provider_name":"openrouter","base_url":"https://openrouter.ai/api/v1","default_model":"anthropic/claude-sonnet-4"}'
```

An explicit `OpenAICompatibleSettings` value supplied directly in `WispConfig` has precedence over the
environment variable, which in turn has precedence over user settings.

Set `OPENROUTER_API_KEY`, use the optional `OPENAI_COMPATIBLE_API_KEY` fallback, or enter the key
with `/connect openrouter`. Provider names must start with a lowercase letter. Hyphens become
underscores in environment variables — `local-openai` uses `LOCAL_OPENAI_API_KEY`.

Local servers that do not require authentication can use a loopback HTTP endpoint with
`"requires_api_key": false`:

```json
{
  "provider": "local-openai",
  "openai_compatible": {
    "provider_name": "local-openai",
    "base_url": "http://localhost:11434/v1",
    "default_model": "qwen3-coder",
    "requires_api_key": false
  }
}
```

For a private certificate authority, set `"ca_bundle"` to an existing absolute PEM bundle path
inside `openai_compatible`. This provider-level setting overrides the default trust bundle for that
endpoint. Python HTTP clients also honor `SSL_CERT_FILE` process-wide.

Compatibility targets streaming `/chat/completions`, including client-defined function tools.
Explicit model IDs pass through unchanged; add a user-only `~/.wisp/catalog.toml` overlay when
model-picker metadata, context limits, effort tiers, or pricing are desired. The catalog provider
`name` must equal `provider_name`; list models in `models` and provider-native effort strings under
`[providers.effort_levels]`. Optionally name the level a model uses when no effort is set under
`[providers.default_effort]`; the TUI shows it until you choose a level, and shows `default` for a
model that has effort levels but no listed default. List models that accept images in
`image_input_models`; Wisp sends images only to listed models and refuses new ones for others.

For [automatic session titles](./sessions.md#automatic-session-titles), add `title_model`
beside `default_model` in the provider's catalog entry. It must be one of that provider's
`models`. Wisp uses `gpt-6-luna` on OpenAI and OpenAI Codex, `claude-haiku-5-5` on Anthropic,
`gemini-3.5-flash-lite` on Google and `deepseek-flash` on DeepSeek. An overlay replaces
the whole provider entry. Omitting `title_model` disables generation for that provider.

## Web search

Several providers can search the web on their own servers. Wisp offers that search to the model
when you turn it on; it is off by default. Add

```json
{ "web_search": true }
```

to `~/.wisp/settings.json`, or set `WISP_WEB_SEARCH=1` for one process. A project's settings file
cannot turn it on.

| Provider | Search tool |
|---|---|
| `anthropic` | Anthropic's web search (`web_search_20250305`), at most 5 searches per reply (one more each time Anthropic pauses a long search, at most 3) |
| `openai` | The Responses API `web_search` tool |
| `openai-codex` | The same `web_search` tool, as the Codex CLI's search option uses |
| `xai` | xAI's `web_search` tool |
| `google`, `deepseek`, OpenAI-compatible endpoints | Not supported yet; the model is told it cannot search |

**Cost.** Providers bill each search on top of tokens, and the pages a search returns count as input
tokens for the rest of the conversation. Wisp's cost estimates price tokens only, so a reply that
searched shows its cost as a lower bound (`cost ≥…`). Check your provider's pricing before turning
search on. An
Anthropic organization administrator can also disable web search, and a model without search support
rejects the request; turn the setting off if that happens.

**Safety.** Search results are untrusted web content. Wisp tells the model to treat them as data, not
instructions, and nothing found through search bypasses a confirmation: an MCP server found this way
is still added only through a [proposal you confirm](mcp.md#asking-wisp-to-set-up-a-server).

Each search is reported as a `WebSearchPerformed` event (`web.search`) with its query and the pages
it returned or opened, and is kept in the session file for audit. Titles and URLs come from the web
and are cut to a bounded length.

## Credential storage

Credentials entered through `/connect` are stored in `WISP_AUTH_FILE` when set, otherwise the
resolved `auth_path` (default `~/.wisp/auth.json`), with private permissions. A trusted project's
`.wisp/settings.json` may override `auth_path`, including with a relative path inside the working
tree, so inspect that file before connecting and never commit the selected auth file. An explicit
`WISP_AUTH_FILE` takes precedence.

Updates are serialized across cooperating Wisp processes and atomically publish a synchronized,
uniquely staged replacement; unsafe symlink, hard-link, ownership, or permission state is rejected
rather than read.

Precedence: explicit provider constructor keys, then environment variables, then stored keys.

Secrets entered in the panel are masked and never enter prompt history, transcripts, RPC events, or
session JSONL.

## Switching providers and models

In the TUI, `/model` with no arguments lists every catalog model grouped by provider. If a model id
belongs to only one registered provider, `/model <id>` switches providers to match; otherwise use
`/provider <name>` first.

## Model catalog

The packaged catalog lists current text-generation models that Wisp's streaming, client-tool
adapters can use. Catalog entries are **advisory, not access control** — model access varies by
account and region, and explicitly configured unknown models still pass through to the provider.

Context windows and compaction limits are provider-scoped: the direct `openai` API and the
`openai-codex` subscription can expose the same model id with different limits. Wisp uses the
earlier of the provider-recommended compaction limit and the configured reserve; provider metadata
can make the reserve more conservative but never weaken a larger user reserve.

Pricing is optional, effective-dated, and provider-scoped, and is used only to estimate new request
costs. Add account-specific models or negotiated rates in the user-only `~/.wisp/catalog.toml`
overlay — Wisp never reads a project-local catalog.

## Retry behavior

Wisp retries only requests that fail **before** the provider starts streaming, using bounded
exponential backoff with jitter. It honors reasonable `Retry-After` requests, emits retry progress
in JSON/RPC and the TUI, and never replays an already-started response.

OpenAI-family streams succeed only after the provider's native completion event. If a connection
ends first, Wisp reports a failed turn with any partial text and never executes buffered tool calls.
For Wisp-owned `openai-codex` connections, connect and pool waits are limited to 10 seconds, request
writes to 30 seconds, and response-header or between-chunk read inactivity to 300 seconds by default.
This is an **idle timeout**, not a total response deadline: a response can run longer while data
continues arriving. For long-reasoning workloads, opt into 600 seconds with
`WISP_CODEX_READ_TIMEOUT_SECONDS=600` or `"codex_read_timeout_seconds": 600` in your user settings.
The value must be positive and finite; project settings cannot override it. Direct callers can pass
`read_timeout_seconds=600` to `OpenAICodexProvider`. Caller-injected HTTP clients retain their
caller-selected timeout policy, which is also used in timeout diagnostics.

Transport failures report the exception type, timeout phase and configured limit (for timeouts),
attempt number, and current response ID when available. These diagnostics are retained in session
history without including transport exception text, request URLs, or headers. Once a stream starts,
Wisp stops rather than automatically replaying it. Resume the same session to continue; completed
tool results and partial replies are retained. Inspect those results before asking the agent to
repeat work—resuming is not a guarantee that the model will never request the same action again.

Tune with `WISP_RETRY_MAX_RETRIES`, `WISP_RETRY_BASE_DELAY_SECONDS`, and
`WISP_RETRY_MAX_DELAY_SECONDS` — see [Environment variables](../reference/environment.md).
