# Repository Guidelines

Rules for changing this repository. Design background: [docs/architecture.md](docs/architecture.md).

## Rust standard (mandatory)

Read [`docs/2026-11-09-RUST.md`](docs/2026-11-09-RUST.md) before touching any Rust code; every Rust change must follow it. Two rules come up most:

- **Crates first.** Put a new subsystem, coordinator, adapter or TUI screen in its own workspace crate instead of a `mod` in an existing one (`liftgate-core`, `liftgate-server`, `liftgate`). Fall back to a `mod` only when the code is too trivial to justify a crate. This keeps `rustc` pipelining, parallel builds and incremental compiles fast.
- **Never introduce** `unwrap()`/`expect()` on fallible paths, raw slice indexing in long-running server code, `#[async_trait]`, bare `#[allow]`, unbounded external buffers, or non-cancel-safe `tokio::select!` arms.

## Legitimacy & security boundary

- Talk to Antigravity **only** through the official `agy acp --process-per-session --dangerously-skip-permissions` JSON-RPC 2.0 interface over `stdio`, plus the official read-only `agy -p /usage --output-format json` for plan quota (answered locally by the CLI, no model turn).
- Reach every other provider only through its public API with a key the user supplies, or through its official CLI server (`codex app-server`, `grok agent stdio`) under that CLI's own login.
- Keys come from an environment variable or the owner-only `0600` `credentials.json` vault, which only `liftgate-provider-registry` reads and writes. They never go on `argv` (the `curl` transport reads its config from `stdin`) and are never returned by any API or log.
- **Never** reverse-engineer closed binaries, inspect internal credential stores, or bypass authentication gates.

## Architecture

Workspace settings: `resolver = "3"`, `edition = "2024"`, `rust-version = "1.100.0"`. Dependencies point one way, from consumers to their dependencies:

- `liftgate` → `liftgate-tui`: the thin `[[bin]]` entrypoints `liftgate` and `lg`.
- `liftgate-tui` → `liftgate-core`, `liftgate-auto-update-tui`: the shared CLI command dispatcher, interactive Ratatui cockpit, and live `lg top` view (compiled once as an `rlib` instead of duplicated across both binaries).
- `liftgate-auto-update-tui` → `liftgate-auto-update`: the standalone Ratatui Auto-Update Manager UI.
- `liftgate-core` → `liftgate-cli-args`, `liftgate-server`, `liftgate-harness`, `liftgate-auto-update`: the shared control plane (daemon lifecycle, embedded UI, `lg provider` engine, config sync, terminal/desktop harness launchers, `agy`/proxy management, doctor, self-upgrade).
- `liftgate-cli-args` → `liftgate-session-aliases`, `liftgate-config-defaults` for the shared CLI grammar, native harness argument forwarding, help and shell completions.
- `liftgate-auto-update` → `liftgate-harness`: zero-session-gated fleet update sweeps (the gateway's scheduler decides when they run), the `auto-update-state.json` ledger and supervised harness updaters. No HTTP, server or TUI dependencies.
- `liftgate-harness`: synchronous per-harness adapters (`claude/`, `codex/`, `opencode/`, `omp/`, `pi/`, `dsh/`), structure-preserving YAML/TOML/JSON editors, displaced-config ledgers and executable/shim discovery. No async runtime, HTTP or server dependencies.
- `liftgate-server` → the provider, catalog and telemetry crates below: HTTP/SSE ingress, provider-aware turn runners (`provider_runtime.rs`: stateless HTTP 0-RTT loop and stateful dialect dispatch), ACP transport, the session pool, provider-hosted web activity (no local URL fetch/search) and telemetry.
  - `liftgate-agy-instances`: per-instance `agy acp` backend pool (`AgyBackendPool`, `ManagedAgyBackend`), revisioned backend caching, cancel-safe pending-spawn invalidation fencing, and supervised backend lifecycle.
  - `liftgate-provider-instances`: shared instance defaults, scoped Antigravity arguments and managed directory helpers for the CLI, registry and server. No HTTP or async runtime.
  - `liftgate-scheduler` → `liftgate-timing-wheel`: recurring policies (the `scheduler.json` shape), jitter, FIFO dispatch, run tokens and the bounded event history shown on the Scheduler dashboard. No async runtime, HTTP or I/O.
  - `liftgate-task-runner` → `liftgate-scheduler`: runs admitted jobs as Tokio tasks, one async closure per job group.
  - `liftgate-timing-wheel`: dependency-free hierarchical timer index, reference-counted `ReferenceWheel` and one-shot `TimingWheel`.
  - `liftgate-provider-registry`: `providers.json`, the credential vault, request routing, session-affinity and continuation / thinking-signature stores, typed `ProviderRegistryError` and atomic state writes. No async runtime or HTTP.
  - `liftgate-desktop-catalog`: shared Claude Desktop picker, profile generation and session slot bindings for the launcher and HTTP server.
  - `liftgate-acp-banners`: stream filtering and upstream error classification used by the direct and MCP turn runners.
  - `liftgate-grounding-redirect` → `liftgate-http-transport`: allowlisted non-following `HEAD` `Location` unwrapper for Google Search `vertexaisearch.cloud.google.com/grounding-api-redirect/` tokens (never fetching target sites).
  - `liftgate-http-transport` → `liftgate-process-group`: bounded HTTP/SSE over `TcpStream` or supervised `curl --config -`.
  - `liftgate-provider-http` → `liftgate-http-transport`, `liftgate-provider-stateful`: streaming codecs for OpenAI `/v1/responses`, Anthropic `/v1/messages` (`cache_control` breakpoint alignment) and Gemini `streamGenerateContent`.
  - `liftgate-provider-quota` → `liftgate-provider-stateful`: plan-quota reads for stateful providers. Zero-sized `QuotaSource` implementations (`agy -p /usage --output-format json`, `codex app-server` `account/read` + `account/rateLimits/read`, `grok agent stdio` `_x.ai/billing`) behind the one-byte `QuotaDriver`, bounded supervised one-shot / JSON-RPC probes, pure parsers and the single-flight `QuotaCache`.
  - `liftgate-provider-stateful`: the `liftgate-process-group` supervision API, `StdioRpcPeer`, the stateful session pool and the `codex-app-server` / `grok-acp` dialects.
  - `liftgate-tool-virtualizer`: the zero-cost `HarnessToolProfile` 3-tier tool virtualizer (`AcpLoopbackMcp` and unprefixed `NativeApiTools` modes, slack-slot backfill, 0-RTT search and preflight). No async runtime, HTTP or I/O.
  - `liftgate-tool-failures`: tool-output failure classification (`SubprocessError`, `SandboxRejected`), stable diagnostic categories, and the bounded owner-only `tool-failures.jsonl` ledger. No async runtime or HTTP.
  - `liftgate-usage-ledger`: per-model quarter-hour token usage ledger (`usage-ledger.json`) and historical USD price book (`model-pricing.json`). No async runtime or HTTP.
  - `liftgate-context-capture`: bounded full-context and failed-turn payload store (`context-captures/`). No async runtime or HTTP.
  - `liftgate-media-retention`: the outbound multimodal retention pass (`OptimizationPolicy::media_retention`, default on). Only the 10 most recent media parts are forwarded; older ones become a text note on the outbound copy only, never on hashed or stored history. No async runtime, HTTP or I/O.
- `liftgate-config-defaults` shares the default settings and limit bounds between the CLI and gateway configuration validation.
- `liftgate-session-aliases` translates session shortcuts into native harness arguments for both the CLI parser and harness adapters.
- `liftgate-executable-path` provides executable checks, PATH discovery and Antigravity binary lookup to core, server and harness adapters.
- `liftgate-proxy-env` owns outbound proxy variable names and NO_PROXY merging for the server, launchers and HTTP transport.
- `liftgate-display-format` formats metrics and timestamps for both terminal interfaces.
- `liftgate-transfer-progress` owns the progress snapshots, transfer rate and ETA used by the installers and TUI. It has no async runtime or I/O.
- `liftgate-types` → `liftgate-tool-parser`, `liftgate-prompt-compact`, `liftgate-codemode-js`: pure protocol, wire, `ProviderCapabilities`, `OptimizationPolicy`, route spec and config types. No async runtime, HTTP or I/O.
- `liftgate-tool-parser` → `liftgate-codemode-js`, `liftgate-v4a`: streaming `<agy_tool_call>` parser. Native tools and streamed calls share V4A validation, conversion and repair. No async runtime, HTTP or I/O.
- `liftgate-prompt-compact` → `liftgate-ts-sdk-compact`: structural prompt and XML catalog compaction, with a standalone TypeScript SDK compactor.
- `liftgate-codemode-js`: the zero-dependency Code Mode JS template-literal healer and bare-V8 `btoa`/`atob` polyfill injector.

Outside the Rust workspace:

- `web/` is the real-time observability dashboard (TypeScript, Bun, Vite, React 19, Tailwind CSS v4, Radix Dialog). Release builds embed `web/dist` via `crates/liftgate-core/build.rs`, and `liftgate` serves it at `/`.
- `run-gateway.{ps1,cmd,sh}` build `web/dist` (when Bun is present) and `liftgate` (`--release --locked`), then start the gateway.

Child supervision (`crates/liftgate-process-group/src/lib.rs`, re-exported by the stateful provider and server): a Win32 Job Object (`KILL_ON_JOB_CLOSE`) on Windows; `process_group(0)` + `killpg` on Unix, plus `prctl(PR_SET_PDEATHSIG, SIGTERM)` on Linux; all backed by a chained panic hook. Every stateful provider child (`agy`, `codex app-server`, `grok`) runs in the isolated empty session directory (`GatewayRuntimeConfig::isolated_session_cwd`), never in the gateway's working directory.

## Invariants

### Prompts and session reuse

- OpenAI `/v1/responses` `instructions` and `developer`/`system` items, and Anthropic `/v1/messages` `system` prompts, normalize into `<developer_instructions>` blocks in `messages`, never into `_meta.antigravity.systemPrompt.append`. This avoids upstream `429` rejections on large harness prompts and keeps `SessionPool` prefix hashes deterministic across turns.
- `session_key::strip_billing_noise` strips billing/telemetry noise (`x-anthropic-billing-header`, `cch=...`, `<fast_mode_info>`) from forwarded prompts. Legitimate harness context signals (`<current_time_reminder>`, `<timestamp>`, `<budget:token_budget>`, `<context_window>`, `<rollout_budget>`) stay in forwarded prompts and are normalized only for prefix hashing, in `session_key::strip_unstable_harness_noise`.
- Warm sessions sync incrementally: client tool list changes as `<client_tools_update>`, mid-session model/effort switches as `session/set_model`. A `/compact` summarization turn matches its warm session via `compaction_lookup` before the pre-compaction session is retired.
- Session titles use the TUI-selected title model (default `gemini-4-hydrogen-low`). Other auxiliary requests use the fast model selector, which skips Gemini 3.8 Flash. Both run in ephemeral sessions and never evict or mutate cached primary sessions.
- `detect_harness_by_tools` needs harness-specific evidence: the lowercase `read`/`write`/`edit`/`bash` set counts as OpenCode only with OpenCode's `filePath`/`oldString` schema or an OpenCode-only tool, as Pi with Pi's `edit.edits[].oldText` schema or `codemode`, and as DeepSeek Harness (`dsh`) with DSH's `file_path`/`old_string` schema plus DSH companion tools (`todo_write`, `subagent`, `run_code`, …). Bare 4-tool snake_case or unknown harnesses keep their prompts.

### Routing and failures

- Provider routing order is fixed: explicit `/p/<spec>` route or `x-liftgate-provider` header → the provider the caller session is pinned to (`session-affinity.json`) → `active_provider`. Changing the active provider or optimization policy must never move a running session.
- Disabled providers are rejected, and the active provider cannot be disabled. A `providers.json` / `credentials.json` that fails to parse is reported, never overwritten with defaults.
- Never silently fail over across models **or providers** on upstream `429` / capacity errors: abort stalled upstream retries immediately and return `429` (`rate_limit_error`) on the requested model.
- Native HTTP providers keep the state their stateless APIs need: `previous_response_id` history, Gemini thought signatures, Anthropic signed thinking and custom-tool output item types. A stream that ends without a terminal event is a protocol error, and every upstream buffer (chunks, SSE frames, curl output) is bounded.
- Stateful usage is attributed per HTTP turn (Grok per-call `response_completed`, Codex cumulative-total deltas), never by keeping only the last update.

### Codex and `/v1/responses`

- A context overflow (`GatewayError::context_overflow_tokens`) on a Codex caller's `/v1/responses` sampling turn (`originator` `codex*` / `Codex …`) completes as `status: "completed"`, `end_turn: false`, with usage above the model's window, so Codex compacts mid-turn and samples again (`codex_rollover.rs`). Compaction requests, the first request after a Codex compaction summary, an identical resend of a rolled-over request (bounded `RolloverLedger` in `SessionPool`) and non-Codex clients keep the `context_length_exceeded` / `prompt is too long` error.
- `/v1/responses` closes an assistant message as `phase: "commentary"` when a tool call, provider-hosted web search/fetch or reasoning step follows it; a turn's remaining text is one `final_answer`. Only interactive Codex UIs (`originator` `codex-tui` / `codex_tui` / `codex_vscode` / `codex_desktop` / `Codex …`, no `x-openai-subagent`) with tools declared also close a sentence-ended message after a 450 ms idle pause, which restores their "Working" indicator. Web activity a provider reports as metadata after the answer (Gemini grounding / URL Context, `TurnEvent::AnswerComplete`) never closes it as commentary.
- `codex app-server` dynamic tools: caller tools named `mcp`/`mcp__*`, invalid identifiers, or a Codex built-in (`apply_patch`, `update_plan`, …, which Codex would silently prefer) are exposed under reversible `lg_*` aliases. The app-server's own permissions/environment/skills context stays disabled, because the caller harness owns the workspace.

### Launchers

- Launchers select providers with uppercase `-P/--provider <id>[@optimized|passthrough]` plus `--opt`; lowercase `-p` always belongs to the harness (Codex `--profile`, Claude Code / Oh My Pi / Pi `--print`, OpenCode `--prompt`, DSH profile app flags). `--opt` alone routes as `/p/@<mode>`, so it never guesses a (possibly remote) gateway's active provider.
- Built-in CLI/GUI launchers (`lg cx`, `lg cc`, `lg oc`, `lg omp`, `lg pi`, `lg dsh`, `lg cxa`, `lg cd`, in `crates/liftgate-core/src/harness/` and `desktop.rs`) scope gateway credentials, the `/p/<spec>` provider route and live model catalogs to the launched child session only, and restore caller state cleanly on exit. Never mutate `~/.codex/config.toml`, `~/.config/opencode/opencode.json`, `~/.omp/agent/`, `~/.pi/agent/`, `~/.dsh/` or global `OPENAI_*` variables unless `lg config` is explicitly invoked.

### Dashboard and quota endpoints

- Provider-mutating dashboard endpoints (`/api/telemetry/providers/*`, active provider, optimization) and the quota endpoint keep the same-origin guard (`dashboard_origin_ok`):
  - A present `Origin` must be the gateway's own authority (exactly `http://<host>:<port>` on a keyless gateway; loopback pages may call a loopback gateway). Without `Origin`, `Sec-Fetch-Site: cross-site` is rejected.
  - A keyless gateway serves browsers only on loopback or IP-literal hosts and answers quota only on such hosts. On a non-loopback one, a quota request without `Origin` must be `Sec-Fetch-Site: same-origin`/`none` or carry `X-Liftgate-Client`.
  - Quota responses are `Cache-Control: no-store`, dashboard files are served with `frame-ancestors 'self'` / `X-Frame-Options: SAMEORIGIN`, and API keys are write-only over HTTP.
- Plan quota (`GET /api/telemetry/quota`) is read only through each stateful CLI's official interface, started exactly like that provider's turn child (program, arguments, environment, proxy, isolated session directory) under the CLI's own login:
  - API-key logins (env or stored auth, or an inherited key such as `XAI_API_KEY`) answer `unsupported` without spawning anything. Failures carry only gateway-known facts (program, exit status, JSON-RPC method and code), never CLI output.
  - Every read is bounded: one 30 s deadline covering the queue, the `PATH` lookup (off the async workers) and the CLI round trip; 1 MiB of stdout; stderr discarded; process group killed on drop.
  - Reads run on a `QuotaCache` task: single-flight per probe, one CLI per provider at a time, 60 s TTL (15 s for transient failures), forced refreshes at most once per 5 s. Every caller gives up at its own deadline.
  - Each probe keeps its own newest answer. A transient failure keeps that probe's last good answer; a lasting failure, or any failure after Codex `account/read` answered (it has no stable workspace id), replaces it. A provider removed from `providers.json` loses its answers and reads at once.
  - `snapshot.blocked` comes only from an explicit provider verdict, never from silence.

## Verification

CI gates live in `.github/workflows/syntax-check.yml`. Run every check relevant to your change before committing:

- **Rust** (formatting, lints, tests, docs):
  ```bash
  cargo fmt --all -- --check
  cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
  cargo test --workspace --all-features --locked
  RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
  ```
- **Platform-gated Rust** (`job.rs`, `platform.rs`, `desktop.rs`): when editing OS-specific blocks, also cross-check `--target x86_64-unknown-linux-gnu`, `--target x86_64-apple-darwin` and `--target x86_64-pc-windows-msvc`.
- **Web dashboard** (`web/`):
  ```bash
  cd web && bun install --frozen-lockfile && bun test && bun run build
  ```
- **Installers and release scripts** (`scripts/`, `packaging/`, release workflows, either README):
  ```bash
  sh -n scripts/install.sh
  python3 -m unittest discover -s scripts/release -p 'test_*.py' -v
  ```

## Commits, PRs & releases

- Keep commits short and imperative. Never commit secrets, local proxy URLs or runtime state (`.agy-runtime/`, `.claude/`, `claude-carbon.settings.json`).
- Keep `version` as the first key under `[workspace.package]` in `Cargo.toml` (`.github/workflows/release.yml` reads it on `vX.Y.Z` tags), and record user-visible changes in `CHANGELOG.md`.
