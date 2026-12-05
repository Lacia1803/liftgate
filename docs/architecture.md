# Architecture

Liftgate sits between coding harnesses and model providers. Clients send
OpenAI Responses or Anthropic Messages requests; Liftgate normalizes them once,
routes each turn to a provider — Google Antigravity through the official
`agy acp` CLI, a stateful CLI agent (`codex app-server`, `grok`), or a
stateless platform HTTP API (OpenAI, Anthropic, Gemini, or a compatible
endpoint) — reshapes the context for that provider, and streams the answer back
in the format the client asked for. Contributor rules for this design are in
[AGENTS.md](../AGENTS.md); the user-facing view is the
[providers guide](providers.md).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../assets/readme/how-it-works-dark.svg">
  <img src="../assets/readme/how-it-works-light.svg" width="100%" alt="Clients send stateless HTTP to Liftgate, which translates, reuses warm sessions, streams events back, and talks JSON-RPC over stdio to one agy acp process per session; only agy holds the credentials for Google Antigravity.">
</picture>

## Why ACP

Many proxies scrape local OAuth tokens, patch closed binaries or spoof private
headers. Those break easily, can leak credentials and may violate the terms of
service. Liftgate does none of that:

- It talks to Antigravity only through `agy acp`, the JSON-RPC 2.0 over stdio
  interface the CLI ships for editors and IDEs.
- Login (`agy acp --login`), token refresh, quota and upstream TLS stay inside
  the `agy` process. Liftgate never reads credentials.
- No binary patching, no injected certificates, no private endpoints.

## The request path

### Route

Each request first resolves its provider: an explicit `/p/<spec>` base URL or
`x-liftgate-provider` header wins, then the provider the caller's session is
pinned to (session ids, thread ids, `previous_response_id`, or a first-exchange
anchor, kept in `session-affinity.json` for 7 days), then the active provider.
The optimization policy resolves the same way (`@<mode>` in the route, the
`x-liftgate-optimization` header, a per-provider default, then the global
policy). Disabled providers are rejected; a provider is never swapped for
another on failure. Provider profiles live in `providers.json`, keys in the
`0600` `credentials.json` vault or environment variables, all owned by
`liftgate-provider-registry`. The resolver also reports which rule matched
(`ProviderRouteSource`); task telemetry carries it as `route`, so the
dashboard's Routing view explains each decision instead of inferring it.

Two provider families then diverge:

- **Stateful sessions** (`agy acp`, `codex app-server`, `grok agent stdio`)
  keep one supervised child per session and forward only the new turn
  (below).
- **Stateless HTTP APIs** (`/v1/responses`, `/v1/messages`,
  `streamGenerateContent`) receive the full conversation each step. Liftgate
  restores `previous_response_id` history, replays Gemini thought signatures and
  Anthropic signed thinking on tool continuations, aligns Anthropic
  `cache_control` breakpoints, and answers gateway-local tool calls (tool
  search, `web_fetch`) as automatic 0-RTT continuation steps on the same client
  stream. Plain `http://` endpoints use a pure-Rust HTTP/1.1 client; `https://`
  goes through a supervised `curl` that reads its config, including the key,
  from stdin. Upstream bodies, chunks and SSE frames are size-bounded, and a
  stream that ends without its terminal event is an error, never a truncated
  success.

Every request records a three-stage summary — raw harness input, gateway
optimization, final upstream wire — for the dashboard's full-context captures.

### Translate

Each request is normalized into one ACP `session/prompt`: instructions,
multi-turn history, images and the client's tool definitions. OpenAI
`instructions` / `developer` / `system` items and Anthropic `system` prompts go
into the prompt as `<developer_instructions>` blocks rather than ACP's
system-prompt extension, which avoids upstream `429`s on large harness prompts
and keeps session hashes stable. Billing headers (`cch=...`) are stripped from prompts, while volatile
reminders (timestamps, token budgets, context-window counters) are preserved for
the model and normalized only during session hashing. Tool outputs scrub ANSI
escape sequences and carriage-return progress-bar overwrites on the wire while
persisting raw unmodified bytes on spill, and schema-aware argument coercion
unwraps JSON-stringified `array` / `object` tool fields and `null` envelopes.
Multimodal images inside both user turns and tool outputs (`view_image`, `Read`)
become native ACP image blocks by default (`vision_offload = false`), and can
optionally offload to a zero-history `-low`-effort ephemeral ACP sub-session on
warm `>=300k`-token coding sessions when `vision_offload` is enabled.

### Inference-only sessions

Each ACP session runs in its own `agy acp --process-per-session --include-default-customizations=false`
process, inside an isolated empty directory, with `mcpServers: []`, non-interactive
git/updater environment isolation (`GIT_TERMINAL_PROMPT=0`, `GIT_PAGER=cat`,
`AGY_FAST_AUTO_UPDATE=off`, `NO_UPDATE_NOTIFIER=1`), and explicit bridge rules
prohibiting internal host or plugin MCP tools (`call_mcp_tool`, `mcp_*`). `agy`
therefore has nothing to edit or execute: it only reasons. Tool calls go back to the
client, so Codex or Claude Code keeps running file edits and shell commands
under its own permissions. Liftgate itself serves `web_search` and an
SSRF-safe `web_fetch` that refuses private, loopback and link-local addresses.

### Session reuse

HTTP clients resend the whole conversation every turn. Liftgate hashes the
normalized message prefix and looks it up in `SessionPool`, a bounded LRU of
warm ACP sessions (`--max-idle-sessions`, default 64, with KV-cache warmth
telemetry across `<60s` hot / `1–5m` warm / `>=5m` cold tiers and a 45-minute
idle worker reaper). On a hit it sends only
the new turn or tool results (plus an incremental `<client_tools_update>` if
tools changed, or `session/set_model` if effort/model changed). Local `/compact`
summarization turns match the warm coding session via a dialogue hash and retire
it cleanly afterward.

Liftgate sends exactly one ACP prompt per client step, with a `176,000`-byte
text budget below Antigravity's `191,579`-byte single-turn `session/prompt`
truncation boundary and zero synthetic replay turns. Whenever any payload
(tool output, pasted log, tool call arguments, developer/system instructions,
client tool schemas, cold-history turns, or `web_fetch` page) requires
truncation or omission, `SpillStore` atomically writes 100% of the lossless
original content to a content-addressed file under `~/.liftgate/spills/`
before applying water-filling Head+Tail line truncation (~55% head, ~45% tail,
plus inline extraction of buried compiler/test failure diagnostics from omitted
middle sections on tool outputs)
and embeds the exact local file path and omitted line range in the notice,
while leaving smaller sibling tool results untouched and keeping the canonical
`SessionPool` prefix hash intact for subsequent warm turns.

When a genuine context-window overflow occurs, Liftgate returns the
standard reactive-compaction wire format expected by each client (`code:
"context_length_exceeded"` / `param: "input"` on OpenAI `/v1/responses` and
`prompt is too long: N tokens > M maximum` on Anthropic `/v1/messages`, across
both HTTP `400` and SSE failure frames).

Model metadata and generated client settings use empirically verified context
and auto-compact limits: Gemini `500k / 425k`, Claude `200k / 170k`, and GPT-OSS
`128k / 110k`. Codex uses per-model catalog entries, and Claude Code uses
per-model `autoCompactWindow` settings. Canonical Claude aliases shared by
several gateway models take the smallest limit. Upstream `agy acp` enforces an
internal post-turn auto-compaction cliff at `524,288` tokens (`50%` of the
`1,048,576`-token `usage_update` window) on Gemini sessions; keeping the
client window at `500k / 425k` triggers client `/compact` cleanly on the warm
session before upstream compaction wipes context. If `UsageUpdate` still
detects post-turn upstream compaction, Liftgate delivers the current response
and retires the session afterward. See [context configuration](usage.md#context-windows).

### Streaming

ACP `session/update` notifications (`agent_thought_chunk`,
`agent_message_chunk`, tool calls) become OpenAI Responses or Anthropic
Messages SSE events frame by frame. `agy` retry banners are filtered out of the
text.

### Model routing

- **Transparent rate-limit errors (no silent downgrade).** When `agy` reports
  an upstream `429 RESOURCE_EXHAUSTED` or quota error, Liftgate aborts `agy`'s
  retry wait at once and returns HTTP `429` (`rate_limit_error`) / SSE failure
  directly on the exact model you requested, never silently switching models.
- **Background requests.** Titles and topics use `gemini-4-hydrogen-low` by default.
  In `lg tui`, press `3` for Models, highlight a model, and press `t` to use it
  for subsequent titles. Classifiers, web search sub-requests, and away recaps
  use the fast model selector, which skips Gemini 3.8 Flash. All run in short-lived sessions.
- **Defaults.** An unknown or generic model name maps to `--default-model`.

## Process supervision

Liftgate owns every child it starts: `agy acp`, `codex app-server`, `grok`,
and the `curl` transport. On Windows they run in a Job Object with
`KILL_ON_JOB_CLOSE`; on Unix in their own process group, killed with `killpg`,
plus `PR_SET_PDEATHSIG` on Linux. A panic hook cleans up too, so closing or
crashing the gateway never leaves children behind. Stateful agents run in the
same isolated empty directory as `agy` sessions, never in the gateway's own
working directory.

## Workspace

| Path | Owns |
| --- | --- |
| `crates/liftgate-codemode-js` | zero-dependency Code Mode JavaScript healer (template literals, V4A patches) and the bare-V8 `btoa`/`atob` polyfill |
| `crates/liftgate-prompt-compact` | structural prompt and XML skills/docs catalog compaction |
| `crates/liftgate-ts-sdk-compact` | lossless TypeScript tool declaration compaction |
| `crates/liftgate-v4a` | validation and repair shared by native and streamed patch tools |
| `crates/liftgate-desktop-catalog` | immutable Claude Desktop slot plans, picker metadata and gateway profile generation |
| `crates/liftgate-acp-banners` | streaming ACP banner classification for direct and suspended turns |
| `crates/liftgate-process-group` | shared child-process supervision on Unix and Windows |
| `crates/liftgate-http-transport` | bounded HTTP and SSE transport shared by the native provider codecs |
| `crates/liftgate-tool-parser` | streaming `<agy_tool_call>` parser and V4A `apply_patch` validator, unified-diff converter and repairer |
| `crates/liftgate-types` | protocol, wire, provider and config types (`ProviderCapabilities`, `OptimizationPolicy`, route specs): no async runtime, HTTP or I/O |
| `crates/liftgate-tool-virtualizer` | zero-cost, trait-driven (`HarnessToolProfile`) 3-tier tool virtualizer for loopback MCP (`mcp_lg_*`) and native API tools, slack-slot backfill, 0-RTT search index and preflight validator: no async runtime, HTTP or I/O |
| `crates/liftgate-tool-failures` | tool-output failure classification, stable diagnostic categories, and bounded owner-only `tool-failures.jsonl` ledger |
| `crates/liftgate-usage-ledger` | per-model quarter-hour token usage ledger (`usage-ledger.json`) and historical USD price book (`model-pricing.json`) |
| `crates/liftgate-context-capture` | bounded full-context and failed-turn payload store (`context-captures/`) |
| `crates/liftgate-media-retention` | outbound multimodal retention pass keeping the 10 most recent media parts without mutating stored/hashed history |
| `crates/liftgate-provider-instances` | Shared instance defaults, managed state paths and official Antigravity argument policy. No registry, terminal, HTTP or async dependencies. |
| `crates/liftgate-agy-instances` | Revisioned, cancel-safe lifecycle pool for AGY backends. |
| `crates/liftgate-provider-registry` | `providers.json`, the `0600` credential vault, request routing, session pins and continuation / thinking-signature stores, with typed errors and atomic writes: no async runtime or HTTP |
| `crates/liftgate-provider-stateful` | cross-platform process-tree supervision (`job.rs`), `StdioRpcPeer`, the stateful session pool and the `codex app-server` / `grok` ACP dialects |
| `crates/liftgate-timing-wheel` | Dependency-free hierarchical index, generic reference wheel and one-shot callbacks. |
| `crates/liftgate-task-runner` | Async group callbacks and supervised Tokio workers. |
| `crates/liftgate-scheduler` | Recurring policies, FIFO dispatch, run tokens and bounded history over the timer index. |
| `crates/liftgate-provider-quota` | plan quota of stateful providers through their official CLIs (`agy -p /usage`, `codex app-server` `account/rateLimits/read`, `grok` `_x.ai/billing`): zero-sized `QuotaSource` drivers dispatched by a one-byte enum, bounded supervised probes, pure parsers and a single-flight TTL cache |
| `crates/liftgate-provider-http` | dual-mode HTTP/SSE transport and streaming codecs for OpenAI Responses, Anthropic Messages and Gemini |
| `crates/liftgate-harness` | synchronous per-harness client adapters (`claude`, `codex`, `opencode`, `omp`, `pi`, `dsh`), structure-preserving YAML/TOML/JSON editors, displaced-config ledger, invocation classifiers, and executable & Windows shim discovery: no async runtime, HTTP or server dependencies |
| `crates/liftgate-auto-update` | zero-session-gated update sweeps, `auto-update-state.json` ledger and supervised harness updaters |
| `crates/liftgate-auto-update-tui` | the Ratatui Auto-Update Manager screen |
| `crates/liftgate-server` | HTTP/SSE routes, provider-aware turn runners (`provider_runtime.rs`), ACP transport, `SessionPool`, `web_fetch`, telemetry (tool I/O ring buffer, session tool catalog, full-context capture, per-provider usage) |
| `crates/liftgate-config-defaults` | gateway defaults and bounds shared by CLI flags and configuration validation |
| `crates/liftgate-session-aliases` | native resume, continue and fork argument rewriting shared by the CLI parser and harness adapters |
| `crates/liftgate-executable-path` | cross-platform executable detection, PATH expansion, canonicalization and Antigravity discovery |
| `crates/liftgate-proxy-env` | outbound proxy variable names and NO_PROXY merging for loopback and gateway endpoints |
| `crates/liftgate-display-format` | terminal formatting for sizes, durations, token counts, timestamps and progress bars |
| `crates/liftgate-transfer-progress` | installation progress snapshots, sampled download rates and ETA |
| `crates/liftgate-cli-args` | command-line grammar for `lg` and `liftgate`, harness argument forwarding, help and shell completions |
| `crates/liftgate-core` | shared control plane: daemon lifecycle, embedded `web/dist`, gateway client, `lg provider`, `agy` & proxy manager, zero-side-effect CLI/GUI launchers, terminal spawner, non-destructive `config` sync, verified self-upgrade |
| `crates/liftgate-tui` | shared CLI command dispatcher, interactive `ratatui` cockpit TUI, and live `lg top` view |
| `crates/liftgate` | thin `[[bin]]` entrypoints `liftgate` and `lg` delegating to `liftgate-tui` |
| `web/` | the dashboard (Bun, Vite, React 19, Tailwind CSS v4, Radix Dialog), embedded into release builds via `crates/liftgate-core/build.rs` |
| `run-gateway.{sh,ps1,cmd}` | build and run the gateway |

Dependencies point one way:

```text
liftgate                   -> liftgate-tui -> liftgate-core, liftgate-auto-update-tui
liftgate-auto-update-tui   -> liftgate-auto-update
liftgate-core              -> liftgate-cli-args, liftgate-server, liftgate-harness, liftgate-auto-update
liftgate-tui               -> liftgate-cli-args
liftgate-cli-args          -> liftgate-session-aliases, liftgate-config-defaults
liftgate-types             -> liftgate-config-defaults
liftgate-harness           -> liftgate-session-aliases
liftgate-core, liftgate-server, liftgate-harness -> liftgate-executable-path, liftgate-proxy-env
liftgate-http-transport    -> liftgate-proxy-env
liftgate-core, liftgate-tui, liftgate-auto-update-tui -> liftgate-display-format
liftgate-core, liftgate-tui -> liftgate-transfer-progress
liftgate-auto-update       -> liftgate-harness
liftgate-server            -> liftgate-provider-registry, liftgate-provider-http,
                              liftgate-provider-quota, liftgate-task-runner, liftgate-scheduler, liftgate-provider-stateful,
                              liftgate-tool-virtualizer, liftgate-tool-failures,
                              liftgate-usage-ledger, liftgate-context-capture,
                              liftgate-media-retention
liftgate-provider-http     -> liftgate-http-transport, liftgate-provider-stateful
liftgate-http-transport, liftgate-provider-stateful -> liftgate-process-group
liftgate-core, liftgate-server -> liftgate-desktop-catalog -> liftgate-types
liftgate-server -> liftgate-acp-banners
liftgate-tool-parser -> liftgate-v4a
liftgate-prompt-compact -> liftgate-ts-sdk-compact
liftgate-provider-quota    -> liftgate-provider-stateful (process supervision, JSON-RPC)
liftgate-types             -> liftgate-tool-parser,
                              liftgate-prompt-compact, liftgate-codemode-js
```

Leaf crates compile in parallel; heavy dependencies (`axum`, `clap`,
`ratatui`, process supervision) stay in the crates that need them.

## Recurring gateway work

Quota warming, idle-session cleanup and fleet auto-updates share one
hierarchical timing wheel owned by the gateway. The
[design notes](timing-wheel-design.md) (Chinese) walk through ownership, the
call chain and a worked example; [benchmarks](timing-wheel-benchmarks.md)
list costs and limits.

- `liftgate-timing-wheel`: `TimerIndex` links dense `u32` IDs into buckets by
  absolute tick; the level is the highest bit in which deadline and cursor
  differ, and a jump visits each ring at most once. `ReferenceWheel<T>` holds
  one `Arc<T>` per placement, as in
  [netpoll-cpp](https://github.com/acking-you/netpoll-cpp/blob/master/netpoll/net/inner/timing_wheel.h):
  placing an object again clones its `Arc`, cascades move only the index, and
  the object lives until its last placement expires. `TimingWheel` runs a
  one-shot callback on that final release; cancelling or dropping the wheel
  disarms it.
- `liftgate-scheduler`: recurring policies on top of the reference wheel. Each
  job keeps one `Arc` that every placement clones, so renewal does not
  allocate. An expired placement is dropped outside the scheduler lock, queues
  one run (missed periods coalesce) and places the next one with fresh jitter.
  The scheduler also owns the FIFO queue, the worker limit, run tokens that
  fence results of replaced jobs, busy retries and the last 128 events.
- `liftgate-task-runner`: binds each job group to an async closure and runs it
  on Tokio. A panicking worker still returns its slot.
- `liftgate-server` (`scheduler.rs`): the gateway clock, `scheduler.json` and
  the job list, rebuilt every five seconds from eligible provider profiles.
  Only profiles that run the gateway's own executable with default arguments
  are warmed unattended, and the launch revision is checked again before each
  read. Edits are validated and saved before they take effect. The control
  plane supplies the auto-update sweep: the wheel inherits the fleet interval,
  and a busy sweep replaces the next deadline with a jittered retry. Upgrades
  still require zero active sessions.

The Scheduler page draws each level from the physical `[level, slot]` address of each
job and the `from`/`to` addresses recorded with cascades and expirations.
