# Repository Guidelines

Rules for changing this repository.

## Mandatory Rust Engineering Standard

> **REQUIRED READING BEFORE TOUCHING ANY RUST CODE:**
> Every Rust change in this workspace **must** strictly follow [**`docs/2026-11-09-RUST.md`**](docs/2026-11-09-RUST.md).
> **Crates-First Architecture Rule:** Always prioritize extracting new subsystems, coordinators, adapters, or TUI screens into dedicated workspace crates over stuffing `mod` modules into existing crates (`liftgate-core`, `liftgate-server`, `liftgate`); fall back to an internal `mod` only when the code is genuinely too trivial to justify a crate, maximizing `rustc` pipelining, parallel builds, and incremental compile speed.
> Do not introduce `unwrap()`/`expect()` on fallible paths, raw slice indexing in long-running server code, `#[async_trait]`, bare `#[allow]`, unbounded external buffers, or non-cancel-safe `tokio::select!` arms.

## Legitimacy & Security Boundary

- Communicate with Antigravity **exclusively** through the official `agy acp --process-per-session --dangerously-skip-permissions` JSON-RPC 2.0 interface over `stdio`, plus the official read-only `agy -p /usage --output-format json` command for plan quota (answered locally by the CLI, no model turn).
- Reach every other provider only through its public API with a key the user supplies (environment variable or the owner-only `0600` `credentials.json` vault, read/written solely by `liftgate-provider-registry`) or through its official CLI server (`codex app-server`, `grok agent stdio`) using that CLI's own login. Keys never go on `argv` (the `curl` transport reads its config from `stdin`) and are never returned by any API or log.
- **Never** reverse-engineer closed binaries, inspect internal credential stores, or bypass authentication gates.

## Architecture

- One-way workspace dependency graph (`resolver = "3"`, `edition = "2024"`, `rust-version = "1.100.0"`):
  - `liftgate` (CLI/TUI binaries `liftgate`/`lg`) → `{liftgate-auto-update-tui, liftgate-core}`. `liftgate-auto-update-tui` owns the standalone Ratatui Auto-Update Manager UI.
  - `liftgate-core` owns the shared control plane (daemon lifecycle, embedded UI, `lg provider` engine, config sync, terminal/desktop harness launchers, `agy`/proxy management, doctor & self-upgrade) → `{liftgate-auto-update, liftgate-harness, liftgate-server}`.
  - `liftgate-auto-update` owns the zero-session-gated idle fleet scheduler, `auto-update-state.json` ledger and supervised harness updaters (no HTTP/server/TUI dependencies) → `liftgate-harness`.
  - `liftgate-harness` owns synchronous per-harness adapters (`claude/`, `codex/`, `opencode/`, `omp/`), structure-preserving YAML/TOML/JSON editors, displaced-config ledgers and executable/shim discovery (no async runtime, HTTP or server dependencies).
  - `liftgate-server` owns HTTP/SSE ingress, provider-aware turn runners (`provider_runtime.rs`: stateless HTTP 0-RTT loop and stateful dialect dispatch), ACP transport, session pool, provider-hosted web activity (no local URL fetch/search) and telemetry → `{liftgate-provider-registry, liftgate-provider-http, liftgate-provider-quota, liftgate-provider-stateful, liftgate-tool-virtualizer}`.
  - `liftgate-provider-registry` owns `providers.json`, the `0600` credential vault, request routing (`/p/<spec>` → session pin → active provider), session-affinity and continuation / thinking-signature stores, typed `ProviderRegistryError` and atomic state writes (no async runtime or HTTP).
  - `liftgate-provider-http` owns the dual-mode HTTP/SSE transport (`TcpStream` + `curl --config -` over `stdin`) and streaming codecs for OpenAI `/v1/responses`, Anthropic `/v1/messages` (`cache_control` breakpoint alignment) and Gemini `streamGenerateContent` → `liftgate-provider-stateful` (process supervision).
  - `liftgate-provider-stateful` owns cross-platform process-tree supervision (`job.rs`), `StdioRpcPeer`, the stateful session pool and the `codex-app-server` / `grok-acp` dialects.
  - `liftgate-provider-quota` owns plan-quota reads for stateful providers: zero-sized `QuotaSource` implementations (`agy -p /usage --output-format json`, `codex app-server` `account/read` + `account/rateLimits/read`, `grok agent stdio` `_x.ai/billing`) behind the one-byte `QuotaDriver`, bounded supervised one-shot / JSON-RPC probes, pure parsers and the single-flight `QuotaCache` → `liftgate-provider-stateful`.
  - `liftgate-tool-virtualizer` owns the zero-cost `HarnessToolProfile` 3-tier tool virtualizer (`AcpLoopbackMcp` & unprefixed `NativeApiTools` modes, slack-slot backfill, 0-RTT search & preflight; no async runtime, HTTP or I/O).
  - Everything above → `liftgate-types` (pure protocol, wire, `ProviderCapabilities`, `OptimizationPolicy`, route specs & config types; no async runtime, HTTP or I/O) → `liftgate-codemode-js` (zero-dependency Code Mode JS template-literal healer & bare-V8 `btoa`/`atob` polyfill injector).
- `web/` is the companion real-time observability dashboard (TypeScript + Bun + Vite + React 19 + Tailwind CSS v4 + Radix Dialog). Release builds embed `web/dist` via `crates/liftgate-core/build.rs` so `liftgate` serves it at `/`.
- Cross-platform child supervision (`crates/liftgate-provider-stateful/src/job.rs`, re-exported in `crates/liftgate-server/src/job.rs`): Win32 Job Object (`KILL_ON_JOB_CLOSE`) on Windows; `process_group(0)` + `killpg` on Unix plus `prctl(PR_SET_PDEATHSIG, SIGTERM)` on Linux, backed by a chained panic hook. Every stateful provider child (`agy`, `codex app-server`, `grok`) runs in the isolated empty session directory (`GatewayRuntimeConfig::isolated_session_cwd`), never the gateway's working directory.

## Protocol & Session Invariants

- OpenAI `/v1/responses` (`instructions` and `developer`/`system` items) and Anthropic `/v1/messages` (`system` prompts) normalize into `<developer_instructions>` blocks in `messages` (never into `_meta.antigravity.systemPrompt.append`), avoiding upstream `429` rejections on large harness prompts while keeping `SessionPool` prefix hashes deterministic across turns.
- Billing/telemetry noise (`x-anthropic-billing-header`, `cch=...`, `<fast_mode_info>`) is stripped via `session_key::strip_billing_noise` when forwarding prompts, whereas legitimate harness context signals (`<current_time_reminder>`, `<timestamp>`, `<budget:token_budget>`, `<context_window>`, `<rollout_budget>`) are preserved in forwarded prompts and normalized only inside `session_key::strip_unstable_harness_noise` for deterministic prefix hashing.
- Client tool list mutations and mid-session model/effort switches sync incrementally on warm sessions (`<client_tools_update>` + `session/set_model`), and `/compact` summarization turns match warm sessions via `compaction_lookup` before retiring the pre-compaction session.
- Never silently fail over across models **or providers** on upstream `429` / capacity errors: abort stalled upstream retries immediately and return `429` (`rate_limit_error`) on the requested model.
- Provider routing order is fixed: explicit `/p/<spec>` route or `x-liftgate-provider` header → the provider the caller session is pinned to (`session-affinity.json`) → `active_provider`. Changing the active provider or optimization policy must never move a running session. Disabled providers are rejected, the active provider cannot be disabled, and a `providers.json` / `credentials.json` that fails to parse is reported, never overwritten with defaults.
- Launchers select providers with uppercase `-P/--provider <id>[@optimized|passthrough]` plus `--opt`; lowercase `-p` always belongs to the harness (Codex `--profile`, Claude Code / Oh My Pi `--print`, OpenCode `--prompt`). `--opt` alone routes as `/p/@<mode>` so it never guesses a (possibly remote) gateway's active provider.
- `codex app-server` dynamic tools: caller tools named `mcp`/`mcp__*`, invalid identifiers, or a Codex built-in (`apply_patch`, `update_plan`, …, which Codex would silently prefer) are exposed under reversible `lg_*` aliases; the app-server's own permissions/environment/skills context stays disabled because the caller harness owns the workspace. Stateful usage is attributed per HTTP turn (Grok per-call `response_completed`, Codex cumulative-total deltas), never by keeping only the last update.
- Provider-mutating dashboard endpoints (`/api/telemetry/providers/*`, active provider, optimization) and the quota endpoint must keep the same-origin guard (`dashboard_origin_ok`: `Origin` checked when present (a loopback page may call a loopback gateway; any other must name the gateway's own authority, and on a keyless gateway be exactly `http://<host>:<port>`), otherwise `Sec-Fetch-Site: cross-site` rejected, and a keyless gateway accepts browser requests only on loopback or IP-literal hosts); a keyless gateway answers quota only on a loopback or IP-literal `Host`, whoever asks, and on a non-loopback one a request without `Origin` must be `Sec-Fetch-Site: same-origin` (or `none`) or carry `X-Liftgate-Client` (the dashboard sends it), which a cross-site or same-site no-CORS `GET` cannot. Every response on the quota path, refusals, `405` and `OPTIONS` included, is `Cache-Control: no-store`, and dashboard files are served with `frame-ancestors 'self'` / `X-Frame-Options: SAMEORIGIN`, so no other page can make the dashboard read quota or change providers for it. API keys are write-only over HTTP.
- Plan quota (`GET /api/telemetry/quota`) is read only through each stateful CLI's own official interface, with the program, arguments, environment and proxy of that provider's turn child, in the isolated session directory and under the CLI's own login; API-key logins (env or stored auth, or an inherited key variable such as `XAI_API_KEY`) answer `unsupported` without spawning anything. The endpoint keeps the same-origin guard on every read, and failures carry only facts the gateway knows (program, exit status, JSON-RPC method and code), never CLI output. Every read is bounded (30 s deadline, 1 MiB total stdout, stderr discarded, process group killed on drop), runs on a cache-owned task, and is single-flight cached (60 s TTL, 15 s for transient failures, forced refreshes at most once per 5 s per provider). A provider runs at most one quota CLI at a time: a read for a changed profile queues behind the running one (its deadline counts the wait, and nothing starts past it), each read answers its own callers, callers join a running or queued read of their own probe, and only the read or cached answer asked for last is kept. Answers age from when their read started its CLI; a forced refresh takes only an answer, or joins only a read, that started less than 5 s ago. A transient failure keeps the same probe's last good answer (`snapshot` next to `error`), except after the CLI named a login it cannot pin to that answer: a Codex read that fails after `account/read` keeps none, since `account/read` has no stable workspace id, and bars that fallback for every read of the probe until one succeeds. Each answer carries the `launch_revision` of the profile it was read with (driver, command, arguments, credential source, endpoint and effective proxy). A provider removed from `providers.json` keeps only its permit while its CLI runs, so one added back under the same id shares no answer, read or fallback bar with it. `snapshot.blocked` comes only from an explicit provider verdict (Codex `ordinaryUsageAllowed: false`, a reached spend control); silence is unknown, never usable.
- Native HTTP providers must keep state the stateless APIs need: `previous_response_id` history, Gemini thought signatures, Anthropic signed thinking, and custom-tool output item types; streams that end without a terminal event are protocol errors, and every upstream buffer (chunks, SSE frames, curl output) is bounded.
- Session titles use the TUI-selected title model (default `gemini-4-hydrogen-low`). Other auxiliary requests use the fast model selector, which skips Gemini 3.8 Flash. Both use ephemeral sessions without evicting or mutating cached primary sessions.
- Server build/run scripts (`run-gateway.ps1`, `run-gateway.cmd`, `run-gateway.sh`) build `web/dist` (when Bun is present) and `liftgate` (`--release --locked`) before starting the gateway. Built-in CLI/GUI harness launchers (`lg cx`, `lg cc`, `lg oc`, `lg omp`, `lg cxa`, `lg cd` in `crates/liftgate-core/src/harness/` & `desktop.rs`) scope gateway credentials, the `/p/<spec>` provider route and live model catalogs exclusively to the launched child session and restore caller state cleanly on exit; never mutate `~/.codex/config.toml`, `~/.config/opencode/opencode.json`, `~/.omp/agent/`, or global `OPENAI_*` variables unless `lg config` is explicitly invoked.

## Verification

CI gates live in `.github/workflows/syntax-check.yml`. Run every check relevant to your change before committing:

- **Rust formatting, lints, tests & docs**:
  ```bash
  cargo fmt --all -- --check
  cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
  cargo test --workspace --all-features --locked
  RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
  ```
- **Platform-gated Rust code** (`job.rs`, `platform.rs`, `desktop.rs`): cross-check targets (`--target x86_64-unknown-linux-gnu`, `--target x86_64-apple-darwin`, `--target x86_64-pc-windows-msvc`) when editing OS-specific blocks.
- **Web dashboard** (`web/`):
  ```bash
  cd web && bun install --frozen-lockfile && bun run build
  ```

## Commits, PRs & Releases

- Keep commits short and imperative; never commit secrets, local proxy URLs, or runtime state (`.agy-runtime/`, `.claude/`, `claude-carbon.settings.json`).
- Keep `version` as the first key under `[workspace.package]` in `Cargo.toml` (read by `.github/workflows/release.yml` on `vX.Y.Z` tags) and record user-visible changes in `CHANGELOG.md`.
