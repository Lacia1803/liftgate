# API

Liftgate answers the OpenAI Responses and Anthropic Messages APIs on one
address (default `http://127.0.0.1:8787`). Every `/v1/...` route also answers
without the `/v1` prefix, and every client route also answers under
`/p/<spec>/...` to pin a provider (see [Providers](#providers)).

| Route | Purpose |
| --- | --- |
| `POST /v1/responses` | OpenAI Responses, streamed (SSE) or not |
| `GET /v1/responses/{id}` | a completed response, kept in memory (last 256 by default) |
| `POST /v1/messages` | Anthropic Messages, streamed (SSE) or not |
| `POST /v1/messages/count_tokens` | Anthropic token count (a local estimate) |
| `GET /v1/models`, `GET /v1/models/{id}` | the models your Antigravity account can use |
| `GET /v1/codex-models?default_model=<id>` | the same models as a Codex `model_catalog_json` |
| `GET /claude-desktop/v1/models`, `POST /claude-desktop/v1/messages` | Claude Desktop 3P gateway namespace (encodes ACP models into Claude-safe `claude-*-lg--<id>` route IDs and unwraps them automatically) |
| `GET /healthz` | liveness |
| `GET /api/telemetry/snapshot`, `GET /api/telemetry/events` | dashboard data (snapshot and SSE stream) |
| `GET /api/telemetry/low-cache-hits`, `GET /api/telemetry/low-cache-hits/{task_id}` | persisted low-cache-hit audit records and full captured request payloads |
| `POST /api/telemetry/low-cache-hits/clear`, `POST /api/telemetry/cache-config` | clear low-cache records or update retention cap, threshold, and payload capture live |
| `POST /api/telemetry/vision-offload` | live toggle for optional `>=300k` ephemeral vision sub-session offload (`false` by default) |
| `POST /api/telemetry/mcp-tool-bridge` | live toggle for the hybrid loopback MCP tool bridge |
| `POST /api/telemetry/sessions/{id}/close` | close an idle or MCP-suspended pooled session |
| `GET /api/telemetry/tool-calls[?since=<revision>]`, `GET /api/telemetry/tool-calls/{call_id}` | per-call tool I/O from a bounded in-memory ring buffer (route, status, timing, sizes, wire vs. forwarded arguments, output blocks); `since` returns only records changed after that revision |
| `GET /api/telemetry/sessions/{id}/tool-catalog` | how a pooled MCP session's client tools were virtualized: tier per tool, client vs. wire definitions, wire tools, bridge rules, and the latest context composition |
| `GET /api/telemetry/context-captures`, `GET /api/telemetry/context-captures/{task_id}` | opt-in full-context captures (index, newest first) and one captured turn |
| `GET /api/telemetry/usage[?from=<ms>&to=<ms>]`, `POST /api/telemetry/usage/reset` | per-model token usage (uncached input, cached input, cache write, output) and its USD cost, costliest first: everything since the last reset, or only `[from, to)` when both bounds (unix ms) are given; reset starts counting again |
| `GET /api/telemetry/usage/series?bounds=<t0,t1,…>` | usage per interval between consecutive bounds (2 to 400 strictly ascending unix-ms instants): calls, tokens, cost, cache savings, and unpriced calls. Usage is kept in quarter-hour buckets counted toward the interval their start falls in, so passing local midnights yields local days in any time zone; `history_from_unix_ms` says where bucketed history starts |
| `GET /api/telemetry/quota[?provider=<id>][&refresh=1]` | remaining plan quota of every enabled stateful provider (or only `provider`), read through its official CLI: `agy -p /usage --output-format json`, `codex app-server` `account/read` + `account/rateLimits/read`, `grok agent stdio` `_x.ai/billing`. Each entry has a `snapshot` (plan, credits, groups of meters with `remaining` in `0..1`, `window_mins`, `resets_at_unix_ms` and `status` `active` / `exhausted` / `paused`, plus `blocked: true` when the provider says plan usage is refused right now, whatever the meters show: Codex `ordinaryUsageAllowed: false` or a reached spend control) or an `error` with a stable `kind` (`not_installed`, `signed_out`, `unsupported`, `timeout`, `upstream`, `malformed`). Both at once mean the newest read failed for a passing reason (`timeout`, `upstream`) and `snapshot` is the last good answer of the same login. `fetched_at_unix_ms` is when the read behind `snapshot` started. `launch_revision` is that of the profile the entry was read with (see `GET /api/telemetry/providers`). Answers are cached for 60 s (transient failures for 15 s); `refresh=1` takes only an answer whose read started less than 5 s ago, so it reads again at most once per 5 s per provider, and a provider never runs two quota CLIs at once. An empty `provider` is `400`. API-key logins answer `unsupported` without starting the CLI. Error messages carry only what the gateway knows (program, exit status, JSON-RPC method and code), never CLI output. Browser requests must come from the dashboard origin (on a keyless gateway exactly `http://<host>:<port>`, unless page and gateway are both on loopback), and a keyless gateway answers only requests addressed to a loopback or IP-literal host; on a non-loopback address, a request without `Origin` must also be `Sec-Fetch-Site: same-origin` or send `X-Liftgate-Client` (any value; the dashboard does) (`403 cross_origin_rejected` otherwise). Every response on the path, errors, `405` and `OPTIONS` included, is `Cache-Control: no-store` |
| `GET /api/telemetry/pricing`, `POST /api/telemetry/pricing` | per-1M-token prices of every model family (shipped defaults, scheduled changes, custom prices, and the catalog models each covers); post `{"key", "price": {"input", "cached_input", "cache_write", "output"}}` to set a custom price or `"price": null` to restore the default |
| `POST /api/telemetry/context-capture`, `POST /api/telemetry/context-captures/clear` | toggle full-context capture and set its quota (`{"enabled", "max_records", "max_total_mib"}`), or delete every capture |
| `GET /api/telemetry/providers` | every provider with readiness (`ready` / `missing_credentials` / `disabled`), driver, default models, credential source (never the key) and `launch_revision` (an opaque value that changes when the provider's driver, command, arguments, credential source, endpoint or effective proxy changes), plus the active provider and optimization policy |
| `POST /api/telemetry/providers/active` | `{"provider_id"}`: default provider for new sessions (rejects unknown or disabled providers; running sessions keep theirs) |
| `POST /api/telemetry/providers/test` | `{"provider_id"}`: live probe; `200` with `latency_ms`, `models_discovered`, `endpoint` or `binary`, or `502` with a stable `kind` (`missing_credentials`, `authentication_failed`, `unreachable`, `binary_not_found`, …) and `error` |
| `POST /api/telemetry/optimization` | `{"mode": "optimized" \| "passthrough"}` or `{"policy": {…}}`: global optimization policy |
| `GET /api/telemetry/providers/{id}`, `GET /api/telemetry/provider-templates` | one provider's editable profile, `has_stored_key` and live model catalog (never the key); default profiles per driver |
| `POST /api/telemetry/providers/upsert`, `POST /api/telemetry/providers/remove`, `POST /api/telemetry/providers/enabled` | create or replace a provider (`{"profile", "api_key"?, "create"?}`; `api_key` is write-only, `""` deletes it), delete a custom / reset a built-in provider, enable or disable one. Browser requests must be same-origin |
| `POST /api/admin/providers/reload` | re-read `providers.json` / `credentials.json` after an out-of-process edit (`lg provider` calls it) |
| `POST /api/admin/shutdown` | graceful shutdown for managed background daemons (requires `x-liftgate-shutdown-token`) |

## Providers

Requests run on the provider chosen in this order: an explicit route, the
provider the caller's session is pinned to, then the active provider
([guide](providers.md)).

| Selector | Example | Effect |
| --- | --- | --- |
| Route prefix | `POST /p/openai/v1/responses` | provider `openai` with its default optimization |
| Route prefix with mode | `POST /p/anthropic@passthrough/v1/messages` | provider and optimization preset |
| Mode only | `POST /p/@passthrough/v1/responses` | pinned or active provider, `passthrough` |
| Header | `x-liftgate-provider: gemini` | same as a route prefix |
| Header | `x-liftgate-optimization: passthrough` | overrides any route mode |

An unknown provider or malformed spec returns `404`; a disabled provider
`400` (`provider_disabled`). Upstream `429`s are returned as `429` on the
requested model; Liftgate never retries on another provider or model.
`/p/<spec>/v1/models` and `/p/<spec>/v1/codex-models` list that provider's
models.

## Authentication

Started without `--api-key`, Liftgate checks nothing; bind it to loopback (the
default). With `--api-key <key>`, send `Authorization: Bearer <key>` or
`x-api-key: <key>`; the telemetry routes also accept `?api_key=<key>`.

## OpenAI Responses

Base URL `http://127.0.0.1:8787/v1`.

```python
from openai import OpenAI

client = OpenAI(base_url="http://127.0.0.1:8787/v1", api_key="local-agy")
reply = client.responses.create(model="gemini-4-carbon-high", input="Hello")
print(reply.output_text)
```

- Tools: `function`, `custom` and `namespace` tools, plus Codex `local_shell`
  and `apply_patch`; the client runs them and sends the results back.
- Built in: `web_search`, and server-side page fetching for the `open_page`
  action.
- Reasoning: the model's thoughts stream as reasoning summary events. When a
  client asks for `reasoning.encrypted_content`, it gets a fixed placeholder;
  the thoughts themselves are only in the summary.
- `instructions` and `developer` / `system` items become
  `<developer_instructions>` blocks in the prompt
  ([why](architecture.md#translate)).

## Anthropic Messages

Base URL `http://127.0.0.1:8787` (the SDK adds `/v1/messages`).

```python
import anthropic

client = anthropic.Anthropic(base_url="http://127.0.0.1:8787", api_key="local-agy")
reply = client.messages.create(
    model="gemini-4-carbon-high",
    max_tokens=1024,
    messages=[{"role": "user", "content": "Hello"}],
)
print(reply.content[0].text)
```

- Extended thinking, parallel `tool_use` / `tool_result` and image input.
- Built in: `web_search_20250305` and `web_fetch_20250910`; fetches refuse
  private and loopback addresses.
- Claude Code titles use the configured title model. Classifiers and recaps use
  the fast model selector ([model routing](architecture.md#model-routing)).

## Models

Use any ID from `GET /v1/models`, such as `gemini-4-carbon-high` or
`gemini-3.8-flash-low`. An unknown or generic name (for example a client's
built-in default) maps to `--default-model`. The catalog reports a
500,000-token context window (`auto_compact_token_limit = 425,000`) for
`gemini-*` models, 200,000 / 170,000 for Claude models, and 128,000 / 110,000
for `gpt-oss*` models.
