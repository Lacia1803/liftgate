# Changelog

All notable changes to this project will be documented in this file.

## [Unreleased]

## [0.3.19] - 2026-12-05

### Added

- Scheduler dashboard (`#/scheduler`): quota warming, idle-session cleanup and auto-update share one timing wheel, with next deadlines, outcomes and the last 128 events. Wheel settings, group defaults and per-job overrides persist in `scheduler.json`; jobs can be paused, resumed and edited inline, except that session cleanup, which frees the idle sessions upgrades wait for, stays on and runs at least hourly. A 3D column view shows each level as a strip of slots with jobs standing on them, traces the slots a job has moved through and replays recorded moves.
- Scheduler failures say why. Quota reads keep the gateway's own error message, upgrade sweeps keep each failed target's note, and a crashed job says so. The dashboard shows the reason on the job row, in its panel and beside the wheel, and the activity log can show failures only.
- The gateway reads eligible CLI plan quotas at startup and then every five minutes plus a random 0–30 seconds, even with no dashboard open. Visible quota panels read the shared cache every 30 seconds without starting a CLI. Set `LIFTGATE_QUOTA_WARMUP=0` to disable background reads.
- The Providers dashboard lists every instance with its brand mark, endpoint, recent clients and live requests. A row opens a panel for sign-in, launch command and SDK URL, settings, quota and the default switch, also reachable at `#/providers/<id>`. **Add provider** opens a catalog of local CLIs, which can be added more than once, and API providers. A same-origin loopback dashboard can open the official Antigravity login terminal for standard profiles.
- The Routing dashboard draws clients, the gateway and every instance, wired the way recent requests went, and says which rule chose each request. Task telemetry reports that rule as `route` (`path`, `header`, `session_pin` or `default`).

### Changed

- Auto-update runs on the scheduler. It inherits the fleet interval (normally 30 minutes) plus 0–30 seconds, retries about a minute after finding the gateway busy, and still requires zero active sessions before every target. Events show each target's result and why a sweep was deferred.
- New dashboard instances start from driver defaults. Explicit CLI clones no longer inherit Antigravity state-directory flags.
- Liftgate has a new mark: a gate whose lintel lifts, drawn in the dashboard's own colours, with a dark variant. It replaces the old icons in the README, docs, diagrams, dashboard, favicon and packaged PNG/ICO files.

### Fixed

- Provider changes from the dashboard and `lg provider` start from the files on disk, so an edit saved by the other one meanwhile is kept. A `providers.json` or `credentials.json` that no longer parses is reported and never overwritten, a failed write leaves the running gateway unchanged, and the default provider can no longer be disabled through an edit.
- Automatic instance IDs and dashboard suggestions skip retained login directories, and a stale dashboard create can no longer overwrite an existing instance or its key.
- On-demand quota panels refresh after completed turns and quota resets, show the age of the last reading and offer a manual refresh. A link to a deleted instance no longer opens another provider's controls.
- Codex key-based profiles keep their authentication mode in the suggested login command.

## [0.3.18] - 2026-12-04

### Fixed

- Root capture options such as `--capture-full-context true` can precede a launcher while keeping native flags such as `cx -p` intact. Piping `lg completions` into a reader that closes early now exits cleanly.

### Changed

- The CLI grammar, native session aliases, executable discovery, proxy environment rules, metric formatting and download progress can be used independently of the gateway. Existing public module paths remain available.
- Codex App reopens its saved Liftgate home across launches. Use `--ephemeral` for a disposable window. Claude Desktop (`lg cd` or `lg ccd`) keeps conversations created on its first 3P launch.
- The dashboard lists launcher data directories and commands to reopen surviving Codex App profiles. Loopback dashboards also show recently indexed Codex conversation titles. Routing and context optimization now have separate sidebar entries.

## [0.3.17] - 2026-12-04

### Fixed

- Background gateways remain manageable when a terminal disconnects during startup. Concurrent `lg start` calls wait for the same instance, and `lg status` shows its PID while it initializes.

## [0.3.16] - 2026-12-04

### Fixed

- Keep Claude tool-result continuations on the same Antigravity session when Claude Code fills in the built-in Edit tool’s optional `replace_all: false` or replays commentary across a gateway-local tool call as one text block (#58).
- Ignore cumulative ACP usage samples far above the advertised context window, including while waiting for a client tool result. Valid context drops still trigger compaction handling.

## [0.3.15] - 2026-12-04

### Fixed

- Support the default `max_uses: 8` on Claude Code and Claude Desktop’s dedicated WebSearch requests. Ordinary requests, custom caps and fetches retain their provider-specific validation (#54).
- Unwrap Google Search `https://vertexaisearch.cloud.google.com/grounding-api-redirect/` tokens via allowlisted non-following `HEAD` `Location` probes in a dedicated `liftgate-grounding-redirect` crate so `WebSearch` -> `WebFetch` workflows in Claude Code and Claude Desktop receive direct destination URLs in both `web_search_tool_result` and `Sources:` without fetching target pages (#54).
- Gemini verifies required Claude searches against upstream search evidence and includes sources supplied only in grounding metadata. Interleaved reasoning, search events and idle commentary preserve the order of text and split links.
- Recover a transient TLS handshake or proxy tunnel failure once within the turn deadline when curl confirms the provider request has not been transmitted. Preserve OpenAI streamed error codes so rate limits and context overflow reach callers correctly. Forward short caller-supplied prompt cache keys independently of session routing.

## [0.3.14] - 2026-12-04

### Added

- Multi-instance provider management across CLI, server, and dashboard: add or clone multiple independent instances of the same driver (`lg provider add --from <id>`, automatic default IDs and display names, `--data-dir` overrides, `lg provider remove <id> --purge`), sign in per instance (`lg provider login <id> [--cli]` and `lg agy login -P <id>`), and manage grouped instances with an Add Instance action in the web dashboard.
- Extracted the per-instance `agy acp` backend coordinator (`AgyBackendPool`, `ManagedAgyBackend`, invalidation fencing, and state-directory helpers) into the `liftgate-agy-instances` workspace crate, re-exported at `liftgate_server::agy_instances`.

### Changed

- Custom stateful provider profiles (`agy-acp`, `codex-app-server`, `grok-acp`) now default to isolated state directories under `~/.liftgate/providers/<id>/` instead of sharing the built-in CLI login directory. Existing custom stateful profiles created without an explicit `--data-dir` now authenticate independently in their isolated directories (`lg provider login <id>` / `lg provider login <id> --cli`). Built-in provider profiles keep their default CLI directories unless a `data_dir` override is configured.

### Fixed

- Gemini 3 and 4 can resume imported tool histories and conversations after a gateway restart. Liftgate preserves available signatures per provider account, endpoint and model, supplies Gemini’s documented history placeholder for unsigned call batches, and keeps new user prompts separate from tool responses.
- Optimized Gemini requests send up to 16 KiB per tool result. The model can retrieve omitted lines or search the complete output with `read_context_spill` inside the same request. Passthrough keeps full results inline.
- Official OpenAI GPT-6.2 Responses requests keep reusable developer instructions in the cacheable prefix, honor caller cache keys, and report cache writes separately from cache reads and uncached input.
- `lg proxy status` displays the current configuration without writing settings or restarting the gateway. Truncated curl streams report transport failures, and a completed OpenAI response can finish before the connection closes.
- Removing a provider with `--purge` preserves state directories used by other profiles. The built-in Antigravity worker and Codex CLI login honor per-profile proxy overrides. Native tool loops report an explicit error if the upstream exhausts the local continuation limit.

## [0.3.13] - 2026-12-03

### Fixed

- Strip Claude Desktop 6.x's Agent SDK identity banner (`..., running within the Claude Agent SDK.`) across prompt distillation and auxiliary-task classification, compact built-in Claude Desktop Code-tab boilerplate sections (including multi-paragraph `Starting other sessions` and `Task list and wrap-up` essays), and preserve `<preview_tools>`, project memory directory paths, and unfamiliar directives verbatim.

## [0.3.12] - 2026-12-03

### Fixed

- When a warm or tool-resumed `agy acp` session stays silent for 60–90 seconds, Liftgate replays the conversation once on a fresh worker within the original deadline. Fresh workers that stay silent time out after 90–150 seconds. Output and upstream errors already queued at the deadline take precedence over replay.
- Cancelling a multi-step `agy acp` MCP turn clamps cumulative token usage to the active window so warm sessions are not falsely retired as compacted on the next turn, and the background worker bounds each cancel or close operation to 5 seconds.

### Changed

- Parallelize ThinLTO release codegen, trim dev/test dependency debuginfo to workspace line tables, run PR checks with `huacnlee/cargo`, `cargo-nextest` and `lld`/`rust-lld`, and move ARM64/cross release builds onto native ARM runners and zero-`apt-upgrade` toolchains.

## [0.3.11] - 2026-12-02

### Fixed

- V4A verification errors identify the failing hunk when its target path and old lines match unambiguously. Patch guidance now covers repeated code and omitted tool output.
- Codex Desktop and TUI clients using the `codex_desktop` and `codex_tui` originators regain their working indicator during slow tool calls.
- Code Mode repairs broken backticks and empty interpolations in `String.raw` heredocs while preserving raw backslashes, valid interpolations and adjacent expressions.

## [0.3.10] - 2026-12-02

### Changed

- Extracted shared Desktop model selection, HTTP/SSE transport, process supervision, ACP banner filtering, V4A patch handling and TypeScript tool declaration compaction into workspace crates. The existing public entry points remain available.

### Fixed

- `lg cd` writes a Claude Desktop 6.x gateway profile, groups model variants under one Effort selector, and pins picker slots across catalog refreshes. Existing encoded Desktop routes remain supported.
- Claude Desktop title requests use the configured title model. Turning thinking off selects the low model tier when available and preserves the caller's choice on native providers.

## [0.3.9] - 2026-12-02

### Changed

- The READMEs, usage, provider and remote gateway guides (English and Chinese) cover Pi (`lg pi`) and DeepSeek Harness (`lg dsh`): the "Works with" table, launcher notes, `lg doctor` coverage, `-P` examples, `lg remote` launchers, `lg config pi|dsh --global` key storage, and manual remote configs for `~/.pi/agent/` and a DSH Cordis patch.
- DeepSeek Harness (`lg dsh`) and Pi (`lg pi`) match the full prompt and Code Mode optimization stack of Codex, Claude Code, OpenCode, and Oh My Pi: DSH PTC prompts distill prose while losslessly compacting `ToolArgsMap` / `ToolOutputMap` TypeScript declarations, `<system-reminder>` `<available_skills>` catalogs compact on outbound delivery without mutating session hashes, per-step `Time sampled...` clock preambles are normalized for warm `SessionPool` reuse and dashboard previews, DSH session-title requests route to the configured title model, missing hosted `web_search` / `web_fetch` tools auto-inject when undeclared, `run_code` / `bash` backfill required `description` from `toolSummary` and heal fenced or `mcp_lg_`-prefixed TypeScript, and `tool-failures.jsonl` classifies DSH sandbox denials (`[sandbox: file access denied`), `ToolCallError`, and Pi/DSH `edit` mismatches.
- Pi `<skills>` extraction deduplicates nested `<available_skills>` blocks, factors shared parent skill directories (`r0 = ...`), and retains a compact `<docs>` root pointer.
- Extracted five single-responsibility workspace crates (`liftgate-prompt-compact`, `liftgate-tool-parser`, `liftgate-usage-ledger`, `liftgate-context-capture`, and `liftgate-tui`) with compatible re-exports so `liftgate` and `lg` compile the Ratatui TUI once and leaf subsystems pipeline in parallel.

### Fixed

- Google Gemini API (`google_gemini` `:streamGenerateContent`) multi-turn and thinking TTFT hangs: custom tool (`exec`, `apply_patch`) history calls preserve their declared `functionCall.args` schema property (`code` / `patch`) alongside `thoughtSignature` instead of rewriting to `input`, `generationConfig.thinkingConfig` always enables `includeThoughts: true` on Gemini 2.5/3/4 chat models and maps `ReasoningEffort` to `thinkingLevel` (`LOW` / `MEDIUM` / `HIGH`) or `thinkingBudget`, non-`agy` providers strip Antigravity effort/window suffixes (`-low` / `-medium` / `-high` / `-xhigh`, `[1m]`) while forwarding the suffix effort, and `curl` HTTPS SSE uses HTTP/2 ALPN with `Expect:` suppression and TCP keepalive.

## [0.3.8] - 2026-12-02

### Added

- Launch Pi with `lg pi` and DeepSeek Harness with `lg dsh`. The launchers pass the selected gateway route, credentials and model catalog to the child session. The bundled DSH profiles support the PTC `run_code` executor.
- Sync project or global configuration with `lg config pi` and `lg config dsh`. Project files reference keys in the launch environment. Global DSH uninstall restores the managed credential reference and preserves other current entries.
- Pi and DSH appear in the dashboard, `lg doctor` and the opt-in idle update fleet. Liftgate uses their tool signatures to identify the harness and preserve workspace and Plan Mode instructions.
- Failed tool calls are grouped by diagnostic category in the Tool Calls dashboard. The bounded, owner-only ledger survives restarts and is available through `GET /api/telemetry/tool-failures` and `POST /api/telemetry/tool-failures/clear`. The ledger stores metadata and category counts. Existing captures remain available for tool arguments and output.

### Fixed

- Codex Desktop cross-thread delegations, automation heartbeats and other host outputs without a `call_id` reach the model as user messages. Delegations continue to reuse warm sessions.
- V4A conversion avoids repeated anchors from unified diffs. Patch failure diagnostics summarize the caller's hunk and identify files affected by an atomic rollback.
- Code Mode keeps declared `toolSummary` fields on nested tools and removes the MCP-only field where possible. Repair escapes shell-only expansions such as `${var:-default}` while preserving JavaScript interpolations.

## [0.3.7] - 2026-12-01

### Added
- **macOS system proxy detection for `lg proxy system`**: when `HTTPS_PROXY` / `HTTP_PROXY` / `ALL_PROXY` are unset in the shell, `lg proxy system` on macOS now reads `scutil --proxy` (`HTTPSProxy`, `HTTPProxy`, or `SOCKSProxy` via `socks5h://`) so `agy acp` subprocesses pick up the active macOS network proxy without manual URL entry.
- **OpenAI `/v1/responses` `text.format` structured JSON schema forwarding**: requests carrying `text.format` (`json_schema` or `json_object`) now forward an explicit `<developer_instructions>` JSON schema contract on ACP and non-OpenAI backends, matching Anthropic `output_config.format`.
- **README demo GIFs**: `README.md` and `README.zh-CN.md` have a new "See it in action" (实际效果) section with recordings of real sessions: the `lg` command center, `lg cx` / `lg cc` / `lg oc` / `lg omp` each completing a task through the gateway, `lg top`, and the dashboard's Overview, Full context (three-stage trace and lg rewrites), Tool calls and Cache & Usage views. The dashboard clips come in English and Chinese. The files are in `assets/readme/demo/`.

### Changed
- Codex, Claude Code and Desktop, OpenCode, and Oh My Pi receive persona-neutral workspace rules. The maintainer’s five interleaved Carbon High runs averaged 1,797 hidden thought tokens with the new rules versus 2,461 on the previous baseline.
- Codex Desktop preserves UI directives and custom rules while shortening familiar boilerplate. Background title requests can use the configured title model. Claude Code compacts deferred tools, agent descriptions and skills. OpenCode and Oh My Pi retain skill locations when shortening catalogs.
- ACP skips redundant mode changes and pipelines cold-session setup. HTTP and loopback MCP use TCP_NODELAY. Spill reads default to 250 lines, allow 400 and keep the 9,000-byte slice budget.
- **README rewritten around three goals**: `README.md` and `README.zh-CN.md` are shorter and open with a new tagline and a "Why Liftgate" (为什么用 Liftgate) section: subscriptions (Antigravity, Codex, Grok Build) as a safe API, every model at its best in every harness, and full traces that keep the optimizations improving. The provider table lists the three subscription CLIs first, and the quick start keeps the everyday commands (the full reference stays in the usage guide). The READMEs no longer say the gateway runs web search and `web_fetch` itself; web tools have run on the provider since 0.3.2.

### Fixed
- Gateway-local MCP operations now stamp first-token latency. The final step of an MCP cascade estimates its share of cache reads while the usage ledger reconciles to the provider totals.
- Responses continuations honor the current JSON format, and the response echoes the requested format. Unrecognized Anthropic callers retain their system identity instructions.

## [0.3.6] - 2026-12-01

### Added
- **Media retention** (on by default): harnesses resend every screenshot of a conversation on each turn, so long sessions with images kept growing until the gateway answered `413 Payload Too Large` or the model's context overflowed. The gateway now forwards only the 10 most recent images of a conversation and replaces each older one with a one-line note. Only the outbound copy changes: messages, roles, tool calls and tool-result ids keep their order, and session prefix hashes and stored `previous_response_id` history use the full request, so warm sessions keep matching. It applies to every provider (`agy`, native HTTP APIs, `codex app-server`, `grok`). Turn it off with the new **Media retention** switch in the dashboard's context optimization panel, `lg provider opt --media-retention false`, or `passthrough`. The new `liftgate-media-retention` crate classifies media parts with an exhaustive match, so future media kinds (audio, documents) are covered once they are added. Saved policies keep their mode: a saved `passthrough` policy keeps retention off.

### Changed
- The default HTTP request body limit is now `64 MiB` (was `32 MiB`), and the ACP line limit `96 MiB` (was `48 MiB`). A daemon running the old defaults picks up the new ones on restart or upgrade; limits set explicitly with `--max-body-bytes` / `--max-line-bytes` are kept. Reverse proxies in front of a remote gateway should allow `64m` bodies.

## [0.3.5] - 2026-11-30

### Fixed
- **Codex never auto-compacted after an upstream context overflow**: when a provider rejected a prompt as too long (for example `Prompt is too long: 1000001 tokens > 1000000 tokens for the model context window.`), the gateway returned `context_length_exceeded` as it should, but Codex (0.172) treats that error as the end of the turn, and its next pre-turn check reads a zeroed token count, so every later turn overflowed again until the thread was abandoned. For Codex callers (`originator` `codex_*`, `codex-tui` or `Codex …`) the gateway now completes such a turn with `end_turn: false` and a usage that fills the model's context window. Codex then runs its own mid-turn auto-compaction and samples again, as Claude Code already does with `prompt is too long`. This covers overflows reported before the stream opens (native HTTP providers) and during it (`agy`, stateful providers), streaming and not. The real error is still returned for compaction requests (Codex drops its oldest history item and retries those), for the first request after a compaction (compacting again would not shrink it), for an identical resend of a request that already got this answer (Codex with auto-compaction disabled would otherwise retry forever), and for every other client.

## [0.3.4] - 2026-11-30

### Fixed
- **Plain answers labeled `commentary` on `/v1/responses`** (#41): a pause of 450 ms or more after a sentence used to close the open message as `phase: "commentary"` even when no tool call followed. `codex exec` then printed only the text after the pause, and Hermes, finding no `final_answer`, repeated the answer and started an empty follow-up turn. That idle close now applies only to interactive Codex UIs (the TUI, VS Code and the desktop app, detected through Codex's `originator` header, excluding sub-agents), which need it to bring back their "Working" indicator while a tool call is generated. `codex exec`, the SDKs, Hermes and every other client close `commentary` only before a real tool call, web search/fetch or reasoning step, so the rest of the turn's text is one `final_answer`.
- **Gemini grounded answers closed as `commentary`** (#41): with hosted `web_search`, Gemini reports its grounding searches and URL Context page reads as metadata after the answer text, which closed a streamed answer as `commentary`. The answer now stays the turn's `final_answer`, followed by its `web_search_call` items.
- **pi and dsh detected as OpenCode** (#37): any four of `read`/`write`/`edit`/`bash`/`glob`/`grep`, or a `subagent` tool, made the gateway treat the caller as OpenCode and replace pi's and dsh's own system prompts with OpenCode's. These lowercase tool sets now count as OpenCode only with OpenCode's camelCase `filePath`/`oldString` file schema or an OpenCode-only tool (`webfetch`, `todowrite`, string-command `shell`, `question`, …). `skill` and `subagent` no longer count on their own, and a `file_path`/`old_string` or pi `edits` file schema also rules out a Codex match, so pi, dsh and other unknown harnesses keep their prompts.

Thanks to @lacioris for the detailed reports and reproductions (#37, #41).

## [0.3.3] - 2026-11-30

### Added
- **Plan quota for every subscription provider** (#36): the **Usage** view has a 套餐额度 (Plan quota) tab of its own (`#/usage/quota`), separate from usage and cost, showing what is left of each plan window of `agy`, `codex app-server` and `grok`, when it resets, and the plan's credits. Each meter is one aligned line (window, bar, share left, reset); used-up meters turn red, a plan the provider blocks is marked 已受限, and providers without a plan quota (CLI not installed, API-key login) are left out. Providers are read independently, again in the background after turns on them (at most once a minute) and after a window resets; a failed refresh keeps the last answer, marked 刷新失败.
- **`GET /api/telemetry/quota[?provider=<id>][&refresh=1]`** reads quota only through each CLI's official interface and login (`agy -p /usage --output-format json`, `codex app-server` `account/read` + `account/rateLimits/read`, `grok agent stdio` `_x.ai/billing`), starting the CLI exactly as a turn would. Reads are bounded (30 s, 1 MiB stdout, process group killed on drop) and single-flight cached (60 s, transient failures 15 s, forced refreshes at most every 5 s per provider). A transient failure answers with the same login's last good snapshot next to the `error`; failures carry a stable `kind` and never CLI output. API-key logins answer `unsupported` without starting anything.
- `GET /api/telemetry/providers` reports an opaque `launch_revision` per provider, so the dashboard never shows one login's quota under another.
- New `liftgate-provider-quota` crate: zero-sized `QuotaSource` drivers behind a one-byte `QuotaDriver` enum, pure parsers and the cache. Quota wire types live in `liftgate_types::quota`.

Thanks to @Lacia1803 for the idea and the first implementation, reading Antigravity's `/usage` through its official CLI (#35).

### Fixed
- On Windows, a `codex` or `grok` installed with npm starts through its `.cmd` shim instead of the extensionless shell script npm puts next to it.

### Security
- The provider endpoints' same-origin guard, now shared by the quota endpoint, also covers browser requests without `Origin` (`Sec-Fetch-Site: cross-site` is rejected) and DNS rebinding (a keyless gateway refuses browser requests addressed to a DNS name). A keyless gateway accepts a browser `Origin` only when it is exactly `http://<host>:<port>`; put a gateway key on one served through a TLS proxy before writing to it from the dashboard. On a non-loopback keyless gateway, a quota request without `Origin` must be same-origin or send `X-Liftgate-Client`, and quota responses are `Cache-Control: no-store`.
- Dashboard files are served with `Content-Security-Policy: frame-ancestors 'self'` and `X-Frame-Options: SAMEORIGIN`, so another site cannot frame the dashboard.

## [0.3.2] - 2026-11-30

### Fixed
- Hosted-web policy rejections now appear in failed-request telemetry on the requested provider. Malformed request previews stay within their 8 MiB UTF-8 budget even when the input contains invalid bytes.
- The provider editor distinguishes automatic capability detection from an explicit override. Both native web tools and freeform tools can be reset to automatic.
- **Gemini rejected Codex tool declarations** (`400 Invalid value at 'tools[0].function_declarations[N].parameters…enum[0]' (TYPE_STRING), true` under `lg cx`): the Gemini schema sanitizer now keeps only string `enum`s, folds `null` members into `nullable`, turns a string `const` into a one-member enum, and drops boolean/numeric enums.
- **Gemini web search with function tools**: the codec used to drop `googleSearch` on every harness turn that declared function tools, so web search silently disappeared. Gemini 3 and 4 models now send native `googleSearch` next to `functionDeclarations` with `toolConfig.includeServerSideToolInvocations` ("tool context circulation"), and hosted `GOOGLE_SEARCH_*` tool calls are counted as native web searches. Older models (`gemini-2.*`, `gemma-*`) keep their function tools without the built-in search.
- Missing provider-hosted web tools are requested separately for supported harnesses; caller tools are not replaced.
- **Hosted web activity ids**: provider-hosted web search/fetch events get unique per-response call ids (`ws_<resp>_<n>` / `wf_<resp>_<n>`). Empty Grok queries no longer lock in de-duplication, and OpenAI `action.queries` is read when `action.query` is empty. The dashboard labels these calls as provider built-in tools.
- **Harness launchers correct a stale `PWD`**: when `lg` is started by a parent that changed directory without updating `PWD` (for example Python `subprocess.run(cwd=...)`), the child harness now gets `PWD` set to the real working directory. OpenCode reports `$PWD` to the model, so it used to work in the parent's directory.
- **Claude Code bridge rules named tools the session lacks**: Claude Code 2.1.3xx no longer declares `Grep`, `Glob` or `MultiEdit` (it searches through `Bash`), but the Bash-first rules still told the model to call `Read`/`Grep`/`Glob` in parallel and to edit with `MultiEdit`. The rules (native HTTP, Grok ACP and agy paths) now name only the declared tools and, without search tools, put searches inside the `Bash` command.
- **Failed turns that were never captured**: turns rejected before their driver started (unknown or disabled provider, invalid `/p/<spec>` route, unreadable provider state, unknown `previous_response_id`, missing endpoint or API key, unsupported stateful dialect) and turns whose MCP continuation channel closed now appear as failed requests and save their request with the error. Authenticated requests whose body is not valid JSON, has an unexpected shape or does not normalize (no input, unsupported image URL) are saved as received (up to 8 MiB, `raw_request` in the payload, `raw_request_bytes` in the index) and open on a 原始请求 tab with an 未解析 pill. Only requests that fail authentication or whose body cannot be read in full are not saved.
- **OpenCode 1.x Code Mode docs**: the docs said `lg oc` puts OpenCode 1.x built-in file and shell tools inside `execute`. OpenCode 1.x only offers `execute` for MCP tools (and drops it when no MCP server is configured), so its built-in tools stay direct calls and `--full-code-mode` has no effect there; the docs and `--full-code-mode` help now say so.

### Changed
- **Turns with tool errors are saved like failed turns**: a turn that completes while carrying errored or preflight-rejected tool calls is kept with those calls even while full-context capture is off (`tool_error_count` in the capture index), is evicted after clean captures, and shows a 工具出错 pill and note on the 完整上下文 page; the 失败 filter includes it.
- **Claude Code Mode `REPL` contract**: when Claude Code declares `REPL`, the bridge rules (native HTTP, Grok ACP and agy paths) make one `REPL` script the default for multi-step workspace work and keep direct `Read`/`Edit`/`Write`/`Bash` for single steps, images/PDFs/notebooks and checkpointed edits (`claude_repl` in the dashboard). Claude Code currently refuses Code Mode through any gateway, so `lg cc` sessions keep the Bash-first contract.
- **OpenCode and Oh My Pi turns default to their Code Mode orchestrators**: like Codex `exec`, the bridge rules for OpenCode full Code Mode `execute` and Oh My Pi `eval` (native HTTP, `codex app-server` and Grok ACP paths) now name the orchestrator as the default for multi-step workspace work and no longer advertise native parallel tool calls next to it. Claude Code (Bash-first) and catalog-only OpenCode `execute` keep the parallel-call hint.
- **Failed turns are saved by default**: a turn that fails (upstream error, timeout, corrupted tool-call stream, empty reply) now writes its request (messages, client tools, forwarded tools, injected blocks), the error, and the tool calls it emitted or answered to `context-captures/`, even while full-context capture is off. Failures share the capture quota and are evicted after successful captures. The 完整上下文 page adds a "保存失败的请求" switch (`capture_failed_turns` in `settings.json`, `capture_failures` on `POST /api/telemetry/context-capture`), a 失败 filter, an error note and a 工具调用 tab.
- **Provider-only web tools**: removed local URL fetching and DuckDuckGo search. A legacy `gateway_web_search` setting no longer enables gateway network access. Hosted search/fetch events reflect actual upstream activity; unsupported restrictions fail explicitly.
- **Public and harness context windows**: `/v1/models` reports each model's publicly documented window plus `harness_context_window` / `harness_auto_compact_token_limit`. Models with a 1M-class window default to a 500K harness window with auto-compact at 425K; `/v1/codex-models` sends the harness value as `context_window` and the public value as `max_context_window`. Harness launchers (`lg cx`, `lg cc`, `lg omp`, …) use the harness values.
- **Providers view decluttered**: the provider editor is split into 连接 / 模型与上下文 / 高级 tabs (validation jumps to the tab with the error), provider cards show only model, endpoint and credential, and optimization switches and the SDK snippet are collapsed by default.
- **Per-model context table**: the models tab edits both the model's own window / compact limit and the harness default for every catalog model. Empty cells show the built-in default (from the new `default_catalog` in `GET /api/telemetry/providers/{id}`), each row can be reset, and an override equal to the default is dropped.
- **Full-context "请求结构" tab**: each captured turn is split into system/developer prompts (diffable against lg's rewrite), lg-injected blocks (bridge rules, `<web_tools>`, tool aliases, ACP append, tools delta, shown as additions), tool definitions (client declaration vs. the definition lg sent upstream: rewritten, added, folded or forwarded unchanged, each diffable) and messages. Captures now store `forwarded_tools` and `injected_system`; older captures show only the client tool declarations.
- **Code Mode `exec` preferred on Codex harness turns**: when the caller exposes Code Mode `exec`, bridge rules no longer advertise native parallel tool calls (native HTTP, Grok ACP and `codex app-server` rules, and the agy MCP contract) and instead make `exec` the default for any step with two or more commands, reads or checks. Top-level `exec_command` stays available for single commands, PTY sessions (`write_stdin`) and long-running processes.
- **Context window table corrected from provider docs**: OpenAI gpt-6.x / gpt-5.5 / gpt-5.4 at 1,050,000 (gpt-4.1 at 1,047,576, gpt-4o at 128K, o-series at 200K, others at 400K); Claude 4.6+ and Mythos at 1M with 128K output, older Claude at 200K; grok-4.5 at 500K, grok-4.20 at 1M; Gemini carbon/argon output at 32,768. Anthropic model discovery reads `max_input_tokens`.

## [0.3.1] - 2026-11-29

Follow-up from live testing every harness (Codex CLI, Claude Code, Oh My Pi) against real
OpenAI, an Anthropic-compatible gateway (Opus 5.5), `codex app-server` and `grok`.

### Added
- **Manage providers from the dashboard**: add, edit, enable/disable, delete (custom) or reset (built-in) providers, store or clear API keys (write-only, never shown), pick models from the endpoint's live catalog, set proxy, optimization and endpoint capabilities, and "Save & test" — backed by new `GET /api/telemetry/providers/{id}`, `GET /api/telemetry/provider-templates`, and `POST /api/telemetry/providers/{upsert,remove,enabled}`. Provider-changing requests from a browser must be same-origin (loopback or IP host without a gateway key), so a malicious page cannot re-point an endpoint at itself while keeping a stored key.
- **Routes** card in the Providers view: the implicit `default` route shown as a route with members, the groundwork for weighted, quota-aware multi-provider routes (#38).
- **Live model catalogs for HTTP providers**: the gateway discovers each endpoint's models (at startup, after edits, and on every test), so harness model pickers list what the endpoint really serves; OpenAI audio/image/embedding models are filtered out and stale curated ids are dropped.
- **Gateway-hosted web search fallback**: when a harness asks for hosted web search and the provider has none (custom endpoints), the gateway offers a `gateway_web_search` tool answered in 0-RTT from the public web, with standard web-search events and telemetry.
- Per-card usage (calls and cost) in the Providers view.

### Fixed
- **Sessions on HTTP providers no longer look new on every request**: each native conversation gets a stable session id (client session ids, the `previous_response_id` chain, or a first-message anchor) with real turn numbers and reuse flags, instead of one `native:<provider>:<model>` bucket marked cold every turn.
- **Anthropic cache hits were recorded as 0%**: usage is now taken from `message_delta` when present (Anthropic-compatible gateways report provisional prompt counts in `message_start` and the authoritative cache split at the end), fixing hit rates, costs and the usage returned to clients.
- **`codex app-server` refused or mis-routed caller tools**: names it reserves (`mcp__*`) or shadows with built-ins (`apply_patch`, `update_plan`, …) are exposed under reversible `lg_*` aliases, and its own read-only sandbox, environment and skills context is no longer injected (models refused edits the caller's tools would perform).
- **Usage of stateful providers was attributed to the wrong turn**: Grok's per-model-call `response_completed` usage is read from `_x.ai/session_notification`, Codex usage is diffed against cumulative totals (its rate-limit refreshes repeat the previous call's numbers), and whole-prompt totals are only a fallback.
- The built-in `grok-acp` profile uses the `grok` CLI's own login instead of requiring `XAI_API_KEY` (saved profiles with the old default migrate automatically; an exported key still reaches the child).

## [0.3.0] - 2026-11-29

Liftgate grows from "Antigravity behind standard APIs" into a gateway that runs
any harness on any provider (`#33`, `#34`). See the new
[providers guide](docs/providers.md).

### Added
- **Multiple upstream providers**: besides Google Antigravity (`agy acp`), turns can run on the OpenAI Platform (`/v1/responses`), Anthropic Platform (`/v1/messages`), Google Gemini API (`streamGenerateContent`), local `codex app-server` and `grok agent stdio` agents, and any OpenAI-, Anthropic- or Gemini-compatible endpoint (`lg provider add my-vllm --driver openai --endpoint …`). Ingress and upstream protocols are independent, with an isomorphic fast path when they match.
- **Provider routing**: an explicit route (`lg cx -P openai`, a `/p/<id>[@mode]` base URL, or the `x-liftgate-provider` header) wins, then the provider the caller's session started on (session pins survive restarts for 7 days, so changing the default never moves a running session), then the default provider. `@passthrough` / `@optimized` and `x-liftgate-optimization` override the optimization preset per session.
- **`lg provider`** (`pv`, `providers`): `list`, `show`, `add`, `login` (hidden-prompt API key entry that stores to an owner-only `0600` vault and tests the key), `logout`, `use`, `enable`, `disable`, `test [--all]`, `models`, `opt`, and `remove`, all with `--json` and recovery hints. Against a remote gateway (`lg remote`), listing and testing read through the gateway, `use` and `opt` apply remotely, and profile or key edits are refused with a pointer to the gateway host.
- **Launcher flags** `-P/--provider <id>[@mode]` and `--opt <mode>` on `lg cx`, `lg cxa`, `lg cc`, `lg cd`, `lg oc` and `lg omp`, scoped to that one session; the harness's model picker shows that provider's catalog.
- **Optimization modes**: `optimized` (prompt distillation, tool virtualization, Code Mode healing, billing-noise stripping, provider-aware spill) or `passthrough` (forward the harness context verbatim and only observe), plus any custom combination, globally (`lg provider opt`, dashboard, `O` in `lg top`), per provider, or per session.
- **Native provider runtime**: OpenAI / Anthropic / Gemini streaming codecs with gateway-local 0-RTT continuation steps (tool search, `web_fetch`) on one client stream; `previous_response_id` history restored from `continuations.json`; Gemini thought signatures, Anthropic signed thinking and custom-tool output types preserved across tool continuations; Anthropic `cache_control` breakpoints aligned automatically; warm pooled `codex app-server` / `grok` sessions with client tools, images and parked tool calls.
- **Dashboard**: a **Providers** view (routing rules, the default provider with undo, readiness-aware provider cards with connectivity tests and copyable launch commands / SDK base URLs, a full optimization policy editor, and a warning when the default provider cannot serve requests); a provider · mode chip in the top bar; per-provider usage and cost; provider filters and badges across requests, sessions, tool calls and contexts; and a three-stage "raw harness input → gateway optimization → upstream wire" summary on every full-context capture.
- **`lg top`**: default provider and optimization mode in the header, a provider column and per-provider cost, `p` to cycle the default among ready providers, and `O` to toggle `optimized` / `passthrough`.
- Pricing families for the new providers' models, kept separate where official prices differ (e.g. `gemini-2.5-flash-lite`, `o4-mini`).

### Changed
- Provider state moved into a new `liftgate-provider-registry` crate (`providers.json`, the credential vault, routing, session pins and continuation stores) with typed errors and atomic owner-only writes; the gateway wraps it with its stateful session pool and live probes.
- Provider telemetry now carries a `status` (`ready`, `missing_credentials`, `disabled`), and drivers / wire protocols serialize as their canonical slugs (`openai_responses`; the old `open_ai_responses` spelling is still read).
- `POST /api/telemetry/providers/test` returns `502` with a stable `kind` (`missing_credentials`, `authentication_failed`, `unreachable`, `binary_not_found`, …) on failure.
- The active provider cannot be disabled, and a disabled provider cannot become the default.

### Fixed
- Launchers no longer swallow the harness's own `-p` (Codex `--profile`, Claude Code / Oh My Pi `--print`, OpenCode `--prompt`): providers use uppercase `-P`.
- `--opt` without `--provider` no longer reads the local `providers.json` to guess the active provider (wrong for remote gateways); it routes as `/p/@<mode>`.
- A `providers.json` or `credentials.json` that fails to parse is reported instead of being silently replaced with defaults on the next change.
- `lg provider opt` sends the policy in the shape the gateway accepts instead of relying on a reload fallback.

### Security
- `codex app-server` and `grok` children run in the isolated empty session directory used for `agy`, never in the gateway's working directory.
- API keys are only read from environment variables or the `0600` vault, reach `curl` through `stdin` rather than `argv`, and are never returned by the API; upstream chunks, SSE frames and buffered probe responses are size-bounded, and streams that end without a terminal event fail instead of producing truncated answers or half-formed tool calls.

## [0.2.24] - 2026-11-28

### Added
- **Overview full-context & cross-view quick jumps**:
  - Added per-row shortcut buttons in the Overview "Recent requests" table to jump directly to a turn's recorded tool calls (`#/tools/<task_id>`) and captured full context (`#/context/<task_id>`) whenever those records exist.
  - Added a "Quick jump" action bar inside the request detail sheet (`TaskSheet`) linking directly to Full Context, Tool Calls, and Low-Cache Report, and wired `#/context/<task_id>` deep-link opening (with missing-record fallback notices) in `ContextView`.
- **Rich visual rendering for images, inline documents, and web search/fetch calls**:
  - Retained bounded, safe raster-only (`png`/`jpeg`/`gif`/`webp`) base64 previews under dedicated per-image and per-payload budgets across context captures (`2 MiB`/image, `8 MiB`/turn), low-cache captures (`256 KiB`/image, `1 MiB`/turn), and tool-call outputs (`384 KiB`/image) via `data` on `CapturedAcpPromptBlock::Image`, `CapturedFullPart::Image`, and `ToolOutputBlock::Image`.
  - Rendered zoomable image thumbnails with a fullscreen lightbox modal and direct download link across `MessageTimeline`, `PayloadViews`, and `ToolExchange` (falling back cleanly to aspect-ratio frames when pixels are absent or over budget).
  - Added structured/raw view switching (`TextPartView`) for inline XML-tagged document blocks (`<environment_context>`, `<system-reminder>`, `<file>`, etc.) in context text parts, and dedicated visual cards (`WebInputCard` / `WebOutputView`) for web search and web fetch tool calls showing queries, clickable source grids, fetched `<gateway_web_fetch_result>` pages, and raw toggles.

### Fixed
- **Section, file, and nested-call jump buttons in code & terminal outputs**:
  - Fixed `revealRow` in `CodeBlock` measuring `.lg-code-row` (`display: contents`, which always reports `offsetTop === 0` and an empty bounding box) by anchoring scroll calculations to its first laid-out grid cell via `getBoundingClientRect()`, with smooth scrolling inside clipped scrollers and `scrollIntoView` fallback when unclipped.
  - Updated terminal output section chips (`分段` / `Sections`), `PatchBlock` file list buttons, and orchestrator `inScript` nested tool chips to auto-expand collapsed blocks beyond 160 lines, re-scroll reliably on repeated clicks, and cycle through multi-occurrence nested tool call sites.

## [0.2.23] - 2026-11-28

### Added
- **Idle self-update for `lg` (`liftgate`), harness fleet auto-updates, and dedicated Auto-Update Manager TUI**:
  - Added periodic idle self-upgrade support for `lg` & `liftgate` (`lg_auto_update = true` by default in `~/.liftgate/settings.json`, overridable via `--lg-auto-update` / `--no-lg-auto-update` / `LG_AUTO_UPDATE`), verifying GitHub Releases `SHA256SUMS` + `--version` smoke checks and seamlessly respawning the managed background daemon onto the newly installed binary via `__daemon-respawn`.
  - Extended periodic idle auto-update management to all supported coding harnesses (`codex`, `claude`, `opencode`, and `omp` under `harness_auto_update`, all `false` by default) with supervised process-group / Win32 Job Object execution, bounded non-interactive I/O, and Homebrew / npm package-manager fallbacks.
  - Strictly gated both periodic update checks and binary installations on zero active sessions (`evaluate_idle_gate`): background checks pause whenever HTTP turns, ACP prompt streams, active/suspended `SessionPool` leases, open CLI harness wrappers (`lg cx`, `lg cc`, `lg oc`, `lg omp`), or desktop GUI sessions (`lg cxa`, `lg cd`) are active, or while session quiet cooldown is in effect.
  - Added a dedicated interactive **Auto-Update Manager TUI** (`lg auto-update` / `lg au`, Cockpit `[v]`, and `lg top` `[u]`), full non-interactive CLI subcommands (`status`, `on`/`enable`, `off`/`disable`, `interval`, `reset`, `run`), persistent `~/.liftgate/auto-update-state.json` history, and live SSE/Web dashboard fleet status (`auto_update` on `GatewayTelemetrySnapshot`).
  - Extracted the auto-update subsystem into two dedicated workspace crates — `liftgate-auto-update` (zero-session-gated scheduler, `auto-update-state.json` ledger, cached binary probes & supervised harness runners with zero HTTP/server/TUI dependencies) and `liftgate-auto-update-tui` (standalone Ratatui UI compiled once in parallel with `liftgate-server` and `liftgate-core`) — and codified the crate-first over `mod` rule in `docs/2026-11-09-RUST.md` and `AGENTS.md`.

### Fixed
- **Code Mode `mcp_lg_exec` general template-literal backtick healing & bare-V8 `btoa`/`atob` polyfill (`liftgate-codemode-js`)**:
  - Extracted `normalize_code_mode_exec_js` into a zero-dependency `liftgate-codemode-js` crate and extended it beyond V4A patches to repair unescaped inner backticks inside general JS template literals (such as Python heredocs or Rust/Markdown comments containing `` `lg` `` spans that previously failed in V8 with `SyntaxError: Unexpected identifier 'lg'`), while leaving all lexically valid JS programs untouched (`Cow::Borrowed`).
  - Lazily injects a pure-ECMAScript `globalThis.btoa` / `globalThis.atob` polyfill (preserving any first-line `// @exec:` pragma) whenever `btoa` or `atob` is referenced as an identifier in Codex's bare V8 isolate (eliminating `ReferenceError: btoa is not defined`), and added bare-V8 `ReferenceError:` recovery hints in `turn_runner`.

## [0.2.22] - 2026-11-28

### Added
- **Codex `update_plan` checklist & live milestone commentary**:
  - Enabled `tools.update_plan.enabled = true` by default across `lg cx` (`-c` ephemeral flag without mutating `~/.codex/config.toml`), isolated `lg cxa`, and `lg config` (`[tools.update_plan]`, cleanly removed on `lg config` uninstall while preserving explicit `enabled = false` or inline `[tools]` overrides).
  - Extended `McpOrchestratorContract::CodexExec` with `has_update_plan` detection (`update_plan` tool or `code_mode_only` `exec` declaration) so `<api_gateway_bridge_rules>` steers multi-step work into 0-RTT `await tools.update_plan({ explanation, plan })` inside `mcp_lg_exec` (or top-level `mcp_lg_update_plan` on non-`exec` turns, never in `Plan Mode`).
  - Updated `CODEX_DISTILLED_PROMPT`, compacted Default `<collaboration_mode>`, and `CodexExec` bridge rules to pair tool work and phase transitions with concise 1-sentence `commentary` updates (collapsing in Codex TUI once `final_answer` completes), added explicit `default_reasoning_summary = "auto"` on `/v1/codex-models` entries, and tightened `COMMENTARY_IDLE_FLUSH_DELAY` from `800ms` to `450ms`.

## [0.2.21] - 2026-11-28

### Added
- **What lg changed in each captured context**: full-context captures now record every place the gateway rewrote the harness context before forwarding it (`prompt_distilled`, `prompt_dropped`, `tool_result_sanitized`, `tool_result_spilled`, plus an `Unknown` catch-all for forward/rollback compatibility), retaining the harness's original text alongside what went upstream (`rewrites` on `FullContextPayload`, `rewrite_count` on `ContextCaptureRecord`, and effective warm/resumed `distill_harness` propagation). A new "lg rewrites" tab and inline timeline part comparisons show each change as a line diff or side by side with size deltas and cross-links.
- **Before/after diff for spilled tool outputs**: per-call tool telemetry (`ToolCallDetail`) now retains `forwarded_output` and `forwarded_output_bytes` whenever the gateway spills or annotates a client tool result, adding an `Original / Spill diff / Forwarded` switcher (and a "Spilled only" stream filter) to the Tool Calls inspector so operators can inspect exact head/tail boundaries and omitted ranges before and after each spill.
- **Full-context filters**: saved contexts filter by harness, session, and model, plus "rewritten by lg" and "hit rate below threshold" toggles and a search over ids, models, and prompt previews, each option showing its match count. Inside a capture, the timeline filters by role, part kind, and tool (including tool-result continuations whose calls sit in the resident prefix), shows only failed tool results or rewritten messages, and searches part text, tool names, and call ids.

### Fixed
- **Codex `exec` script reliability (`JSON.parse`, template-literal backticks, and nested `apply_patch`)**:
  - Clarified in `CodexExec` `<api_gateway_bridge_rules>` and `mcp_lg_exec`'s input schema that `tools.exec_command(...).output` merges `stdout` + `stderr` and prepends truncation headers past `max_output_tokens` (requiring `2>/dev/null` and single-document JSON before `JSON.parse`), and steered 1-4 file edits to top-level `mcp_lg_apply_patch` rather than `tools.apply_patch` inside `exec` (reserving `Promise.allSettled` for 5+ file patches after reading exact target lines).
  - Added 0-RTT `normalize_code_mode_exec_js` normalization on `mcp_lg_exec` to strip accidental outer markdown code fences and auto-escape unescaped literal backticks inside broken single V4A patch template literals (`` `*** Begin Patch\n...\n*** End Patch` ``) while preserving `${...}` interpolations, regex literals, tagged templates, and valid multi-template patch concatenations, eliminating `SyntaxError: missing ) after argument list` failures.
  - Added targeted recovery hints when `exec` fails with `JSON.parse` `SyntaxError`, JS template-literal `SyntaxError`, or uncaught `apply_patch verification failed:` rejections.

## [0.2.20] - 2026-11-28

### Fixed
- **Codex CLI & Codex App TTFT, live `Working` status indicator, and system-prompt compaction**:
  - `lg cx` and isolated `lg cxa` now disable ChatGPT cloud connectors and remote plugin sync (`features.apps = false`, `features.remote_plugin = false`, `features.recommended_plugins = false`) unless explicitly overridden via `-c`, eliminating ~2.0s of pre-request `chatgpt.com` blocking HTTP round-trips and ~670 KB of unused ChatGPT connector tool schemas per request.
  - Fixed Codex TUI's `Working` status indicator disappearing during tool-call argument generation and multi-step turns: OpenAI `/v1/responses` `message` items now carry explicit `phase` metadata (`"commentary"` vs `"final_answer"`), finalize mid-turn commentary immediately across ACP `tool_call` / `tool_call_update`, 0-RTT MCP calls, subsequent reasoning sub-steps, and an 800ms sentence-boundary idle flush while upstream models buffer large tool JSON payloads, and preserve warm `SessionPool` prefix hashes across multi-message assistant turns.
  - Updated `CODEX_DISTILLED_PROMPT` and `CodexExec` `<api_gateway_bridge_rules>` to invoke tools directly without routine pre-tool preamble chatter so Codex's live reasoning shimmer stays continuously active.
  - Hardened `transform_tag_blocks`, `extract_all_tag_inners`, and fenced-code skipping in `harness_prompt` to ignore backtick-quoted tag literals (such as `` `<collaboration_mode>...</collaboration_mode>` ``) without swallowing outer `<INSTRUCTIONS>` tags when `AGENTS.md` contains an unclosed code fence, and filtered non-executable ChatGPT cloud/bundled plugin skill roots out of compacted `<skills_instructions>`.

## [0.2.19] - 2026-11-28

### Added
- **Hosted `find_in_page` and native ACP `fetch` tool mapping**:
  - `mcp_lg_gateway_web_fetch` and XML `__gateway_web_fetch` accept an optional `pattern` filter to scan the full untruncated webpage before bounding to the 48 KB excerpt budget (while still persisting the full lossless webpage to `spills/` when oversized), emitting OpenAI Responses `web_search_call` items with `action.type = "find_in_page"` (`url` + `pattern`) alongside `open_page` and `search`.
  - Native ACP `fetch`-kind tool notifications (`kind: "fetch"` / `web_fetch` / `fetch_url` / `read_url_content` / `open_page`) now map into Liftgate's hosted `WebFetchStart` / `WebFetchComplete` pipeline across OpenAI `/v1/responses`, Anthropic `/v1/messages`, and live telemetry (`native_web_fetches`), including terminal `failed` / `cancelled` error outcomes (`status: "failed"` / `web_fetch_tool_error`).
  - Warm MCP sessions started without `web_search` / `web_fetch` automatically upgrade with lossless history preservation when a later turn enables hosted web fetching.
- **Harness on every request**: each recent and in-flight request records the harness it came from (`harness_profile` on `TaskSnapshot`: Codex, Claude Code, OpenCode, Oh My Pi, or generic), and the overview's recent-requests table, the running-request cards, and the request detail sheet show it.
- **Recent-request filters**: the overview's recent requests filter by harness, session, model, and protocol, plus "problems only" (failed, cancelled, or with failed / rejected tool calls) and "hit rate below threshold" toggles. Every option shows how many requests it would match, clicking a row's harness or session filters to it (click again to clear), and one button clears all filters.
- **Recent-request search and scope summary**: a search box matches task / session ids, models, and prompt, output, or error previews; while filters are active a strip summarizes the matching requests (count and sessions, problems, token-weighted hit rate, TTFT p50 / p90, total cost), the cache-trend chart plots only the matching requests, and the filter survives switching views and reloads within the tab.

### Fixed
- **ACP `session/update` `RawValue` deserialization**: replaced `#[serde(tag = "sessionUpdate")]` internal-tag buffering on `SessionUpdatePayload` with a two-step `RawValue` slice deserializer so `tool_call`, `tool_call_update`, and `error` notifications carrying non-null `args`, `rawInput`, or `error` payloads decode losslessly instead of failing `serde`'s `Content` buffer and dropping native `search_web` (`web_search_call` / `server_tool_use`) events.
- **Hosted web tool streaming & telemetry**: OpenAI `/v1/responses` SSE now emits the complete 5-frame lifecycle (`added` -> `in_progress` -> `searching` -> `completed` -> `done`) and closes incomplete or failed searches/fetches with `status: "failed"`; Anthropic `/v1/messages` gates `web_fetch` server blocks symmetrically via `emit_web_fetch` and pairs incomplete fetches with `web_fetch_tool_error`; gateway-local MCP tools (`gateway_web_fetch`, `read_context_spill`, `search_client_tools`) no longer flip `TaskPhase` to `calling_client_tool`.

## [0.2.18] - 2026-11-28

### Added
- **Per-request pricing and per-model usage**:
  - Every completed request is priced in USD from its model's API price, and its uncached input, cached input, cache write, and output tokens (thinking included in output) are added to a per-model usage ledger persisted in `usage-ledger.json` across restarts.
  - The ledger keeps exact all-time totals plus quarter-hour history (up to 50,000 buckets, about 520 days of one model in constant use), so usage can be totalled for any day or range in the viewer's own time zone: every UTC offset in use is a whole number of quarter hours, so local midnights always fall on a bucket boundary.
  - Defaults ship for every catalog family at the providers' published standard API prices, checked 2026-11-27: Gemini 4 Neon / Carbon / Argon / Hydrogen and Gemini 3.8 Flash (Gemini API), Claude Opus 5.5 and Sonnet 5.5 (Claude API), and GPT-OSS 120B (Vertex AI). Announced price changes (Gemini 4 Carbon and Argon on 2026-12-01, Gemini 3.8 Flash on 2027-01-01) take effect at their date without re-pricing earlier usage.
  - Any model's price can be overridden from the dashboard; custom prices persist in `model-pricing.json` and re-price all recorded usage. Models without a default show as unpriced until given one.
  - New `GET /api/telemetry/usage[?from=&to=]`, `GET /api/telemetry/usage/series?bounds=`, `POST /api/telemetry/usage/reset`, `GET /api/telemetry/pricing`, and `POST /api/telemetry/pricing`; the snapshot gains `usage` totals and every recent request a `cost_usd`.
- **Usage & cost view (`#/usage`)**: total cost, calls, tokens, the share of input served from cache with an estimate of what caching saved, the token mix, a per-model breakdown with totals and cost share, and the price list with scheduled changes and an editor. The overview shows today's cost next to the running total, the recent-requests table a cost column, and the models view each model's price.
- **Usage by day**: the usage view switches between today, yesterday, the last 7 or 30 days, any single day, and everything recorded, with every figure, the token mix, and the per-model table following the choice. A daily chart of the last 30 days (14 on phones) plots cost, tokens, calls, or cache hits per local day; hovering shows a day's figures, clicking selects it, and the arrows page back through history. Periods are linkable (`#/usage/today`, `#/usage/7d`, `#/usage/2026-11-25`).
- **Bilingual dashboard**: every view is available in Chinese and English, following the system language until switched from the top bar.

### Changed
- **Latency and failure cues in the dashboard**: recent requests show TTFT, and TTFT, request duration, and tool-call duration carry a traffic-light dot (green fast, blue normal, amber slow, red very slow) whose tooltip names the band. Requests and tool calls that failed, were rejected, or are still waiting get coloured stripes and pills, the overview's request rows show failed or rejected tool calls per request, and the tool-call navigation badge turns into a red failure count when calls fail.

## [0.2.17] - 2026-11-28

### Changed
- **Tool-signature-driven harness system prompt distillation**:
  - Added strict tool-fingerprint harness identification (`detect_harness_by_tools` in `liftgate-types::harness_prompt`) that identifies OpenAI Codex, Claude Code, OpenCode, and Oh My Pi (`omp`) exclusively from distinctive harness-owned tool definitions, JSON schemas, or multi-tool companion tuples — never from version-volatile system prompt prose or ambiguous single generic tool names (`shell`, `execute`, `Bash`, `Agent`) — while leaving generic SDK callers, zero-tool chats, auxiliary sub-requests (including Auto Mode safety classifiers with tools attached), and `/compact` summarization turns untouched.
  - Replaced multi-kilobyte raw built-in CLI system prompts (`15–45 KB`) on `/v1/responses` and `/v1/messages` (as well as `/v1/messages/count_tokens` and `/v1/codex-models` `base_instructions`) with compact ACP-aligned harness contracts (`< 600B`) that eliminate conflicting persona/tool tutorials while deterministically preserving workspace environment metadata (`<env>`, `<environment_context>`, `gitStatus:`), live runtime context signals (`<current_time_reminder>`, `<timestamp>`, `<budget:token_budget>`, `<context_window>`, `<rollout_budget>`), project/user rules (`AGENTS.md`, `CLAUDE.md`, `<project-context>`, `Instructions from:`, `--append-system-prompt`, specialized subagent roles), `<permissions instructions>`, Plan Mode contracts, and compact `SKILL.md` path indexes across stateful, stateless, `tool_choice: none`, mode-switch, and `/compact` turns.

## [0.2.16] - 2026-11-28

### Added
- **Per-call tool I/O telemetry (#21)**:
  - Every tool call the gateway sees is recorded in a bounded in-memory ring buffer (`2,000` calls, `128 KiB` per stored field, ids / tool names / model ids capped at `256` bytes, `64 MiB` total, oldest evicted first): suspended MCP round-trips and XML calls, `mcp_lg_ns__*` hub and `mcp_lg_call_client_tool` dispatcher unwrapping (wire vs. forwarded arguments), gateway-local 0-RTT `search_client_tools` / `read_context_spill` replies, preflight and disabled-tool rejections, and `gateway_web_fetch`.
  - Each record carries harness profile, orchestration mode, session, turn and step, route, status, duration, input/output bytes with token estimates, CodeMode orchestrator flag and script language, V4A auto-repair (reported by the virtualizer, so hub and dispatcher envelopes never look like repairs), terminal-control sanitization, spill, and image blocks with probed PNG / GIF / JPEG / WebP dimensions. Results are matched by call id whether they come back through the parked MCP reply or in the next request; CodeMode results that report `Script failed` count as script exceptions even when the harness leaves `is_error` unset.
  - New `GET /api/telemetry/tool-calls[?since=<revision>]` (incremental polling) and `GET /api/telemetry/tool-calls/{call_id}`; the snapshot gains `tool_call_telemetry`, whose per-process `store_id` lets clients detect a restarted gateway.
- **Session tool catalog (#21)**: `GET /api/telemetry/sessions/{id}/tool-catalog` explains how a pooled MCP session's client tools were virtualized — the tier of every tool (orchestrator, direct, folded into the orchestrator, hub action, slack backfill, search-index only), client vs. wire description and schema, wire tools with folded actions, the `<api_gateway_bridge_rules>` and orchestrator contract sent at `session/new`, and the context composition of the latest turn.
- **Opt-in full-context capture (#21)**: `--capture-full-context` (`AGY_CAPTURE_FULL_CONTEXT`, `capture_full_context` in `settings.json`, live toggle in the dashboard; off by default) writes each turn's message history (resident prefix vs. delta), reasoning, `session/prompt` blocks and output to `~/.liftgate/context-captures/`, bounded by `--max-context-captures` (`200`) and `--max-context-capture-mib` (`512`). Turns that suspend on an MCP tool call are captured even before upstream usage arrives, and reasoning or output beyond the `1 MiB` per-field cap is flagged as truncated. Payloads are written off the async workers with at most two writes pending; turns that complete while the disk is behind are skipped and counted (`skipped_records`) instead of being queued in memory, and clearing or switching capture off discards writes still in flight. New `GET /api/telemetry/context-captures[/{task_id}]`, `POST /api/telemetry/context-capture` and `POST /api/telemetry/context-captures/clear`; the snapshot gains `context_capture`.

### Changed
- **Redesigned web dashboard (`web/`)**:
  - Rewrote the single-file dashboard into a hash-routed console (`#/overview`, `#/tools`, `#/catalog`, `#/context`, `#/cache`, `#/sessions`, `#/models`, `#/diagnostics`) with light / dark themes that follow the system until toggled, a collapsible sidebar that becomes a drawer on phones, and tables that drop secondary columns on small screens.
  - `#/tools` shows a per-harness scoreboard, an I/O skyline (one column per call, output above and input below on one scale), a keyboard-navigable (`J` / `K`) call stream grouped by turn, and an inspector that draws each call's route and renders its payload by kind: highlighted CodeMode scripts with jump-to nested `tools.*` calls, V4A / unified patches as diffs with a file index, and harness result envelopes (`Script completed`, exit codes) as status pills over a terminal view.
  - `#/catalog` and `#/context` visualize the session tool catalog and full-context captures; gateways without these endpoints get an explanatory placeholder.
  - `vite dev` accepts `?demo` to run every view against a synthetic backend (excluded from production builds). Removed unused shadcn-era dependencies.

## [0.2.15] - 2026-11-27

### Added
- **Elastic I/O Orchestration Contracts (`CodexExec` & `ClaudeBashFirst`) & Calibrated `agy acp 1.5.18` Budgets**:
  - Added `McpOrchestratorContract::CodexExec` (`CodexToolProfile`) and `McpOrchestratorContract::ClaudeBashFirst` (`ClaudeCodeToolProfile` when `REPL` is absent) alongside `OpenCodeExecute` and `OmpPolyglotEval`, replacing obsolete "emit parallel `mcp_lg_*` calls" and "single-file `apply_patch` only" bridge prompts with calibrated sequential-aware compound I/O rules (`<= 8 KB` filtered `exec` / `execute` / `eval` / `Bash` reads, `store(key, raw)` / `load(key)`, `1–4` file atomic `mcp_lg_apply_patch` coalescing, `5+` isolated `tools.apply_patch` inside `exec`, and permission-gated bulk file streaming).
  - Calibrated `VirtualizerBudget` (`MAX_NATIVE_MCP_TOOLS = 40`, `max_eager_wire_bytes = 34 KiB`, `direct_passthrough_max_tools = 36`, `direct_passthrough_max_non_orchestrator_bytes = 28 KiB` / `30 KiB` for `omp`, `max_direct_core_tools = 16..18`) and raised `MAX_SYSTEM_APPEND_BYTES` to `48,000` (`compact_caller_system` threshold `24,000`) against `agy acp 1.5.18`'s empirical `~55–58 KiB` serialized `tools/list` Eager byte ceiling (`lazy: 0` silent drop, with the legacy `50`-tool count cap lifted) and verified `160.3 KB` lossless `systemPrompt.append` capacity, enabling `1:1` Direct Eager Passthrough for 21–36 tool sessions with zero `ns__*` hub wrapping.
- **Elastic I/O & Per-Session MCP Virtualization Telemetry Across API, Web Dashboard, CLI & TUI**:
  - Extended `/api/telemetry/snapshot` (`GatewayTelemetrySnapshot.elastic_io`, `SessionSummary.mcp`, `TaskSnapshot.{zero_rtt_mcp_ops,spilled_tool_results}`) and `SpillStore` to track `1:1` passthrough vs `ns__*` hub-virtualized sessions, compound orchestrator share, multi-file `apply_patch` coalescing, `< 9.6 KB` inline tool-result fit rate, lossless spill file counts/bytes, and `0-RTT` gateway-local searches, spill reads, and preflight self-heals.
  - Updated the embedded React observability dashboard (`web/`), `lg status`, and `lg top` with a real-time Elastic I/O & `agy acp 1.5.18` telemetry card, per-task `0-RTT` / `Spill` badges, and per-session harness profile, orchestrator mode, `1:1` passthrough vs `Hub×N`, and `Eager / Wire` budget utilization columns.

## [0.2.14] - 2026-11-27

### Added
- **Remote Endpoint Mode (`lg remote`, `--remote <endpoint>`, `AGY_REMOTE`)**:
  - Added `lg remote [<host:port>|local|status]` (alias `lg endpoint`, `--api-key`, `--clear-key`, `--no-verify`, `--json`) persisting `target_mode`, `remote_endpoint`, and `remote_api_key` in `~/.liftgate/settings.json` (honoring ambient `AGY_GATEWAY_API_KEY` / `LIFTGATE_API_KEY` during verification without leaking env secrets to disk), plus one-off `--remote <endpoint>` overrides across `lg cx`, `lg cxa`, `lg cc`, `lg cd`, `lg oc`, `lg omp`, `lg config`, `lg status`, `lg models`, `lg ui`, `lg doctor`, `lg logs --acp`, and `lg top` without spawning a local daemon or requiring a local `agy` binary.
  - Upgraded `GatewayClient` onto `GatewayEndpoint` supporting IPv4, bracketed IPv6 (`[fd00::1]:8787`), port shorthands, and DNS/Tailscale hostnames (`devbox.lan:8787`), and automatically merged the active gateway endpoint host into `NO_PROXY` / `no_proxy` across all CLI and desktop GUI harness launchers (`merge_endpoint_no_proxy`).
- **Zero-RTT `mcp_lg_read_context_spill` gateway tool & lossless `< 9.6 KB` MCP output spilling**:
  - Mounted `mcp_lg_read_context_spill` (`path`, `start_line`, `byte_offset`, `max_lines`, `query`) on `LoopbackMcpServer` when `SpillStore` is active and capped inline MCP `tools/call` text replies at `9,600` bytes (strictly below `agy acp`'s internal `~10 KiB` middle-truncation cliff) so oversized file reads and command outputs (including `> 16 MiB` logs and overlong single-line minified `.json` payloads) are persisted 100% losslessly in `~/.liftgate/spills/` and inspectable in `0-RTT` across both local sandboxes and `lg remote` clients.

### Fixed
- **Zero truncation of real `ToolCall` / assistant `output` payloads & `apply_patch` reliability**:
  - Exempted `CanonicalRole::Assistant` text and `CanonicalPart::ToolCall` arguments from Stage-4 active prompt waterfill truncation (`prompt_plan.rs`), raised recent-tail archival `max_tool_call_bytes` to `24 KiB` on cold history replays, steered `mcp_lg_apply_patch` to single-file surgical calls (parallelizing multi-file edits), and appended recovery hints on `apply_patch verification failed:` outputs.
- **Oh My Pi (`lg omp`) tool-calling accuracy, warm schema sync & multi-step MCP warm-session preservation**:
  - Rendered compact nested TypeScript parameter types and string union `enum` literals inside `<eval_session_tools>` (`planner.rs`), auto-backfilled required `"i": string` intent parameters from `"toolSummary"` before stripping `"toolSummary"`, enforced `0-RTT` non-nullable required-field preflight on direct bridged function tools (preserving OpenAI-strict nullable optional fields and refreshing direct-tool schema metadata on warm mid-session updates), exposed `codeModeTs` in `mcp_lg_search_client_tools` for `omp` `eval` sessions, and reconciled final multi-step MCP `wire_usage` / `committed_context_used` to single-window context occupancy so cumulative sub-call token sums no longer trigger false-positive ACP compaction session retirements.

## [0.2.13] - 2026-11-27

### Fixed
- **OpenCode (`lg oc` & `lg config opencode`) full Code Mode (`execute`) enabled by default**:
  - Enabled `experimental.full_codemode: true` by default in `merged_opencode_config_into` (`lg config opencode` and `lg oc`, with reversible ledger restoration on `lg config opencode --uninstall`) and automatically injected `OPENCODE_FLAGS=full_codemode` on OpenCode v2 (`OPENCODE_EXPERIMENTAL_CODE_MODE=true` on OpenCode v1.x) unless `--no-code-mode`, `--mcp-code-mode`, or an explicit caller `-full_codemode` / `experimental.full_codemode: false` opt-out is set, fixing OpenCode v2 release builds leaving `read`, `shell`, `edit`, `write`, `glob`, and `grep` outside `execute` by default.
  - Added `McpOrchestratorContract::OpenCodeExecute` on `OpenCodeToolProfile` (`liftgate-types` & `liftgate-tool-virtualizer`) so `<api_gateway_bridge_rules>` steers multi-step file reads, searches, edits, and shell commands into `mcp_lg_execute` (`{"code": "<plain JavaScript>", ...}` calling unprefixed `tools.<path>({ ... })`, `Bun.file`/`Bun.write`/`Bun.Glob`, and `search(...)` rather than `mcp_lg_call_client_tool` / `mcp_lg_search_client_tools`), while preserving full `36 KiB` inline MCP catalog descriptions on OpenCode v1 `execute` tools.
  - Classified OpenCode's hidden `summary` agent (`PROMPT_SUMMARY`) and multi-turn conversation title regeneration prompts as auxiliary tasks so background summaries and re-titling run on ephemeral fast-lane sessions without evicting warm primary coding sessions.

## [0.2.12] - 2026-11-27

### Fixed
- **Oh My Pi (`lg omp`) Code Mode (`eval`) tool elision & `inlineToolDescriptors: "off"`**:
  - Folded subordinate built-in tools (`read`, `bash`, `grep`, `glob`, `find`, `lsp`, `todo`, `web_search`, etc.) into `mcp_lg_eval` (`ToolPlacement::FoldedIntoOrchestrator`) when `omp` Code Mode is active while keeping direct mutation and interactive tools (`edit`, `apply_patch`, `ast_edit`, `write`, `task`, `ask`, `wait`) mounted top-level, appending dehydrated `<eval_session_tools>` `tool.<name>(args)` signatures onto `mcp_lg_eval` (plus fallback Code Mode docs when wire descriptions are empty) and preserving 1:1 direct passthrough under `lg omp --no-code-mode`.
  - Configured `inlineToolDescriptors: "off"` in `lg omp` session overlays and `lg config omp` (`~/.omp/agent/config.yml` and `.omp/config.yml`, with ledger-backed `--uninstall` restoration) so `omp` preserves tool and parameter descriptions on Gemini models instead of stripping them to empty strings under `inlineToolDescriptors: "auto"`, and aligned `<api_gateway_bridge_rules>` to steer workspace reads, searches, and shell commands into `mcp_lg_eval` (`await tool.read(...)` for `[FILENAME#TAG]` hashline anchors before `mcp_lg_edit`).
  - Classified `omp` startup skill routing-hint compression, commit message generation, and background memory extraction prompts as auxiliary tasks so cold-start skill indexing runs on ephemeral fast-lane sessions without polluting primary `SessionPool` cache telemetry.

## [0.2.11] - 2026-11-26

### Changed
- **Native multimodal image passthrough by default & `300k`-token opt-in vision offload**:
  - Disabled ephemeral vision sub-session offload by default (`vision_offload = false`) so incoming `Image` blocks in user turns and loopback MCP tool results (`view_image`, `Read`, `read`) pass natively to `agy acp` while preserving `97.7%–99.6%` upstream prompt cache hit rates without two-stage sub-session latency or lossy text re-encoding.
  - Raised `LONG_CONTEXT_VISION_OFFLOAD_THRESHOLD_TOKENS` from `150,000` to `300,000` tokens when explicitly opted in (`--vision-offload true`, `AGY_VISION_OFFLOAD=true`, `vision_offload` in `~/.liftgate/settings.json`, `POST /api/telemetry/vision-offload`, Web UI, or `v` in `lg top`), and routed opt-in vision sub-sessions to the lowest available reasoning effort tier of the active model family (`ReasoningEffort::Low`) to eliminate extended thinking overhead during visual inspection.

## [0.2.10] - 2026-11-25

### Added
- **First-class Oh My Pi (`omp`) support (`lg omp`, `lg config omp`, `OmpToolProfile`)**:
  - Added `lg omp` (alias `lg oh-my-pi`) zero-side-effect launcher injecting an ephemeral TypeScript `pi.registerProvider("agy", ...)` extension (`openai-responses` over `/v1/responses`, `preferWebsockets: false`, calibrated `500k` Gemini / `200k` Claude context windows, `64k` output tokens, `effort` thinking levels) and `PI_CONFIG_FILES` YAML overlay (`modelRoles`, `--full-code-mode` via `mcp.evalNamespaces: true`, `--no-code-mode` via `PI_PY=0 PI_JS=0`, `--no-bypass` via `tools.approvalMode: always-ask`) without touching `~/.omp/agent/` or `.omp/`, plus `[y] Launch Oh My Pi (omp)` in the interactive `lg` cockpit and `omp` detection in `lg doctor`.
  - Extended `lg config` (`all` and `omp` / `oh-my-pi`) to non-destructively merge and ledger-restore `~/.omp/agent/{models.yml,config.yml}` (`OMP_PROFILE` / `PI_PROFILE`, `PI_CONFIG_DIR`, `PI_CODING_AGENT_DIR`, and `$XDG_CONFIG_HOME/omp` aware, preserving 2-space and 4-space YAML mappings, comments, inline flow maps, and flow `extensions` lists) and project-local `.omp/{config.yml,liftgate-agy-provider.ts}`, restoring any displaced `providers.agy` block and prior `modelRoles` on `--uninstall`.
  - Added zero-cost `OmpToolProfile` (`DetectedHarness::Omp`, `VirtualizerBudget::OMP_AGY_ACP`) preserving standard 16-tool `omp` sessions in 1:1 Direct Eager passthrough alongside polyglot `eval` (`py` + `js` persistent kernels with `<prelude>` / `<browser>` / `<computer>` / `<dsm>` docs and unprefixed `tool.<name>(args)` bridge rules) and `wait`, leaving `hashline` `edit` (`[path#TAG]` + `PUT` in both JSON `{ input }` and custom Lark grammar) untouched while V4A-healing `apply_patch` (`input`) and folding `mcp__<server>_<tool>`, `memory`, `session_state`, and `irc_*` into `mcp_lg_ns__*` hubs, plus auxiliary fast-lane routing for forked `<title-request>`, `tan-name`, `job-widget`, `job-caption`, and `omp` compaction summaries.

### Changed
- **Standalone `liftgate-harness` crate & modularized workspace internals**:
  - Extracted a zero-async, zero-HTTP `liftgate-harness` workspace crate consolidating shared cross-platform CLI/Windows-shim executable discovery, reversible installation ledgers, structure-preserving JSONC/TOML/YAML editors, and per-harness adapters (`claude`, `codex`, `opencode`, `omp`), while splitting `liftgate-core` (`cli/`, `config_sync/`, `harness/`), `liftgate-tool-virtualizer`, and `liftgate-types` (`session_key/`) into focused submodules for parallel compilation.

### Fixed
- Restore an existing OpenCode `provider.agy` on uninstall after config sync, unless it was edited or removed afterward.

## [0.2.9] - 2026-11-23

### Added
- **First-class OpenCode support (`lg opencode` / `lg oc`, `lg config opencode`, `OpenCodeToolProfile`)**:
  - Added `lg opencode` (short alias `lg oc`) zero-side-effect launcher injecting calibrated `OPENCODE_CONFIG_CONTENT` (`provider.agy` over `/v1/messages`, `500k` context / `64k` output limits, `small_model` fast routing, `--full-code-mode` via `OPENCODE_FLAGS=full_codemode`, `--no-code-mode`, and automatic OpenCode v2 `--standalone` private-server isolation without touching `./opencode.json` or `~/.config/opencode/opencode.json`), plus `[o] Launch OpenCode` in the interactive `lg` cockpit and OpenCode CLI detection in `lg doctor`.
  - Extended `lg config` (`all` and `opencode` / `oc`) to non-destructively merge and `--uninstall` Liftgate's `agy` provider across `./opencode.json` and `~/.config/opencode/opencode.json` (`OPENCODE_CONFIG_DIR` / `XDG_CONFIG_HOME` aware) using a schema subset verified clean across both OpenCode v1.x and OpenCode v2.x (`ConfigNormalize`).
  - Added zero-cost `OpenCodeToolProfile` (`DetectedHarness::OpenCode`) in `liftgate-tool-virtualizer` (Tier-0 `@opencode/codemode` `execute` orchestrator, Tier-1 `shell`/`bash`/`read`/`edit`/`write`/`patch`/`grep`/`glob`/`subagent`/`lsp`, Tier-2 `ns__session`/`ns__opencode`/`ns__automation`/`ns__machine`/`ns__todo`/`ns__<mcp_server>` hubs, and slack-slot backfill for `question`/`skill`/`websearch`/`webfetch`), 0-RTT Lark V4A preflight self-healing + duplicate-file coalescing on OpenCode `patch` (`{ patchText }`), and ephemeral fast-lane / warm compaction routing for OpenCode `PROMPT_TITLE`, `PROMPT_SUMMARY`, and session compaction turns.

## [0.2.8] - 2026-11-23

### Added
- **Zero-cost `liftgate-tool-virtualizer` crate & per-harness `HarnessToolProfile` ZST adapters (`CodexToolProfile`, `ClaudeCodeToolProfile`, `GenericToolProfile`)**:
  - Extracted the 3-tier MCP tool virtualization planner, 0-RTT lexical search index, and preflight validator into a standalone zero-I/O crate (`crates/liftgate-tool-virtualizer`), parameterized via compile-time monomorphized `HarnessToolProfile` unit structs and closed-enum static dispatch (`DetectedHarness`).
  - Tailored `CodexToolProfile` (Code Mode `exec`+`wait`, PTY `exec_command`/`write_stdin`, `update_plan`, `mcp__codex_apps__*` stripping, unified top-level & dotted `multi_agent_v1`/`user_input`/`goals`/`mcp_resources` hubs) and `ClaudeCodeToolProfile` (`REPL`+`Bash`/`Read`/`Edit`/`Write`/`Grep`/`Glob`/`Agent`/`LSP` Tier-0/1 direct slots, inline-`enum` hubs for PascalCase `tasks`/`workflow`/`teams`/`schedule`/`mcp_resources` families, `mcp__plugin_<x>_<x>__*` deduplication, and **Slack-Slot Backfill** promoting `AskUserQuestion`/`Skill`/`SlashCommand` into spare Eager slots).
  - Promoted freeform `apply_patch` (`Custom`) to a native Tier-1 Eager MCP tool (`mcp_lg_apply_patch`) with XML fallback coexistence, automatic V4A patch normalization (markdown fence/JSON/CRLF stripping, blank context/add line Lark repair, unified git diff conversion, and duplicate `*** Update File: <path>` hunk coalescing), and 0-RTT line-accurate structural preflight self-healing.
  - **100% Pure Native MCP Mode & Prefix-Cache Determinism**: Eliminated `<agy_tool_call>` XML simulation, `<client_tools>` schema dumps, `IncrementalToolParser` text interception, and random process nonces from all MCP sessions (retaining XML tool simulation exclusively when `--no-mcp-tool-bridge` is explicitly set). Bridged all freeform `Custom` tools (`exec`/`js_repl` -> `{code}`, `apply_patch` -> 1:1 `{patch}`, arbitrary custom grammars -> `{input}`), server-side `mcp_lg_gateway_web_fetch` (`{url}`), and dynamic mid-session tool hot-loading (`0`-tool -> `N`-tool warm turns) natively over MCP without ever restarting `session/prompt` or invalidating upstream KV prefix caches.

### Changed
- **Adaptive MCP tool virtualization (`<= 24` Eager-safe slots), namespace action hubs & 0-RTT gateway-local `search_client_tools` (`docs/mcp-tool-virtualization.md`)**:
  - Adapted loopback MCP tool partitioning (`partition_tools_for_mcp`) to `agy acp`'s 50-tool Eager ceiling (which otherwise evicts the largest tools by `schema_bytes` such as `exec`, `exec_command`, and `spawn_agent` when large connector packs are attached): sessions with `<= 20` tools and `<= 22 KiB` non-orchestrator wire schemas stay 1:1 passthrough, while larger catalogs keep core coding tools (`exec`, `wait`, `REPL`, `exec_command`, `write_stdin`, `Bash`, `Read`, `Edit`, `Write`, `Glob`, `Grep`, `view_image`, etc.) 1:1 direct and collapse connector families into compact `mcp_lg_ns__<namespace>` hubs (`~550 B` each) plus `mcp_lg_call_client_tool`.
  - Added zero-round-trip gateway-local `mcp_lg_search_client_tools` and required-parameter preflight self-healing inside `run_mcp_session_driver`'s `'substep_loop`, resolving lexical/namespace/exact-name schema + Code Mode TypeScript lookups and missing-parameter diagnostics in-memory (`< 0.1 ms`) without ending or polluting client HTTP/SSE turns.
  - Synced mid-session tool mutations into `McpSessionHandle`'s `RwLock` routing table across all stateful (`previous_response_id`), stateless (`prefix_hash` / `/compact`), and `mcp-cont` warm turns (`build_mcp_virtualized_tools_delta_xml_with_spill`), eliminating multi-kilobyte `<client_tools_update>` JSON schema spills.

### Fixed
- **Code Mode child TypeScript footer misclassification (`split_code_mode_ts_declaration`)**:
  - Excluded trailing `exec tool declaration:\n```ts\ndeclare const tools: ...` footers appended by Codex `features.code_mode_host=true` from `is_code_mode_orchestrator_tool` so ordinary nested tools no longer masquerade as `tier = 0` orchestrators or duplicate TypeScript signatures on wire MCP descriptions while keeping extracted signatures queryable via `search_client_tools`.

## [0.2.7] - 2026-11-23

### Added
- **Configurable Hybrid Loopback MCP Tool Bridge + XML Coexistence for high-cache multi-step client tool loops (enabled by default)**:
  - Added `--mcp-tool-bridge <true|false>` / `--no-mcp-tool-bridge` (`AGY_MCP_TOOL_BRIDGE`, persisted as `mcp_tool_bridge: true` in `~/.liftgate/settings.json` and tracked in `DaemonState`), with zero-restart live toggling via `POST /api/telemetry/mcp-tool-bridge`, `b` in `lg top`, and the StaticFlow Web Dashboard (`mcp_tool_bridge_enabled` across `lg st`, `ServeReadyInfo`, and `GatewayTelemetrySnapshot`).
  - Added an authenticated loopback-only (`127.0.0.1:0`) HTTP MCP server (`LoopbackMcpServer` with constant-time 256-bit per-session token verification) paired with a `SessionPool` `Suspended` continuation state machine (`previous_response_id` and stateless `prefix_hash` / `dialogue_hash` lookup, prefix-agnostic `call_` / `toolu_` correlation across OpenAI `/v1/responses` and Anthropic `/v1/messages`, zero-LLM sequential sibling tool-call popping, zero-drift cumulative `PromptTurnResult.usage` reconciliation, and non-destructive `session/cancel` unwind on user `Esc` interrupts, model switches, or `/compact`).
  - Routed Code Mode orchestrators (`exec` with lossless raw-JS unwrapping, `wait`, `REPL`) and up to 64 prioritized JSON `Function` tools over native MCP while coexisting seamlessly in the same session with `<agy_tool_call_{nonce}>` XML fallback for freeform `Custom` tools (such as raw multi-line `apply_patch` diffs), tools past the 64-tool eager cap, and mid-cascade `ToolSearch` `<client_tools_update>` deltas; surfaced `SessionSlotState::Suspended`, `suspended_mcp_sessions`, `mcp_continuations`, and `LowCacheRoutingStrategy::McpSuspendedContinuation` across CLI, TUI, and Web telemetry.

## [0.2.6] - 2026-11-22

### Added
- **Prompt cache hit rate observability, root-cause diagnostics & full low-cache payload inspector (`~/.liftgate/cache-telemetry.json` & `~/.liftgate/low-cache-payloads/`)**:
  - Computes per-turn, per-session, warm-continuation, and cumulative overall prompt cache hit rates (`cachedReadTokens / (inputTokens + cachedReadTokens + cachedWriteTokens)` in integer basis points) across `GatewayTelemetrySnapshot`, `GET /api/telemetry/low-cache-hits`, `GET /api/telemetry/low-cache-hits/{task_id}`, `lg st`, `lg top`, and the Web Dashboard, isolating one-shot background auxiliary requests (`SessionTitleOrTopic`, `AutoModeClassifier`, `AwayRecapOrSuggestion`) into separate `auxiliary_turns` / `auxiliary_prompt_tokens` counters so they never skew primary session hit rates.
  - Atomically persists turns below threshold (`50%` by default, configurable via `--low-cache-threshold-pct` / `AGY_LOW_CACHE_THRESHOLD_PCT` or live `POST /api/telemetry/cache-config`) into a bounded ring buffer (`1,000` records by default via `--max-low-cache-records` / `AGY_MAX_LOW_CACHE_RECORDS`, `0..=50,000`), paired with default-enabled full request payload capture (`--low-cache-capture-payload` / `--no-low-cache-capture-payload` / `AGY_LOW_CACHE_CAPTURE_PAYLOAD`) recording exact routing hashes, session idle age, content byte breakdowns, outbound ACP prompt blocks, tail-prioritized message sequences, and client tool schemas, plus fine-grained `LowCacheDiagnosticCause` classification (`warm_upstream_implicit_miss`, `warm_idle_ttl_expired`, `warm_model_switched`, `warm_large_delta_dilution`, `mid_conversation_cold_rebuild`, `first_turn_cold_start`).
- **Vision modality metadata on `/v1/models` cards**:
  - Advertises `chat.modalities` (`input: ["text", "image"]`, `output: ["text"]`) on `GET /v1/models` and `GET /v1/models/{id}` cards so downstream OpenAI-compatible routers detect multimodal support automatically.

### Changed
- **StaticFlow Warm Editorial Web Dashboard redesign**:
  - Redesigned the embedded React observability workbench (`web/`) to match the StaticFlow (`ackingliu.top`) Warm Parchment & Obsidian design system (zero external font requests, coalesced idle SSE updates, 1px hairline surfaces, collapsible sidebar + mobile drawer, interactive SVG cache trend chart, 4-tab full low-cache request inspector modal, and circular `ViewTransition` theme switch).

### Fixed
- **Warm ACP session preservation across `150k+` deep-thinking streams, steering interrupts & post-tool reasoning sub-steps**:
  - Added 15-second SSE `: keep-alive` heartbeat frames on streaming responses to prevent idle client/socket timeouts during long-context (`150k+` token) deep-thinking pauses.
  - Upgraded mid-stream client cancellations/steering interrupts and post-XML-tool internal ACP reasoning (`AgentThoughtChunk`) short-circuits from destructive `abort_session_nonblocking` teardown to non-destructive `session/cancel` (`cancel_prompt_for_reuse`), paired with `cancelled_turn_lookup`, `alt_post_turn_hash`, and `watch`-backed pending check-in coordination in `SessionPool` so follow-up turns reuse the live warm session instead of cold-rebuilding.
  - Normalized volatile `<current_date>` tags in `strip_unstable_harness_noise` so conversations crossing midnight retain deterministic `SessionPool` prefix hashes.
- **Resilient multi-format `apply_patch` tool parsing & bridge guidance**:
  - Extended `IncrementalToolParser` (streaming and buffered paths) to natively accept unescaped raw multi-line `*** Begin Patch ... *** End Patch` blocks, `apply_patch\n*** Begin Patch` labels, `{"name":"apply_patch"}\n*** Begin Patch` hybrid headers, and nested JSON object wrappers (`patch` / `input` / `diff` / `content`), automatically stripping inner Markdown code fences and normalizing `\r\n` line endings while guiding models in `<api_gateway_bridge_rules>` to emit unescaped multi-line patches directly.

## [0.2.5] - 2026-11-21

### Added
- **Configurable ephemeral vision sub-session offload for `>=150k`-token warm coding sessions (enabled by default)**:
  - When `vision_offload` is enabled (`true` by default, configurable via `--vision-offload <true|false>` / `--no-vision-offload`, `AGY_VISION_OFFLOAD`, `vision_offload` in `~/.liftgate/settings.json`, or live zero-restart toggle via `POST /api/telemetry/vision-offload`, Web Dashboard, and `v` in `lg top`), warm `SessionPool` sessions with `>= 150,000` context tokens inspect incoming `Image` blocks inside a zero-history ephemeral ACP sub-session on the requested model and forward a structured plain-text `<ephemeral_vision_inspection>` report to the primary coding session while keeping `SessionPool` prefix hashes 100% intact across subsequent turns.
- **KV-cache warmth classification, per-turn TTFT telemetry, and stale idle worker reaping**:
  - Added `PromptCacheWarmth` (`active`, `hot` `<60s`, `warm` `1–5m`, `cold` `>=5m`), per-session `last_context_tokens`, per-turn `ttft_ms`, and `vision_offloaded_images` across `/api/telemetry/snapshot`, SSE telemetry events, `lg st`, `lg top`, and the embedded Web dashboard, plus a periodic 45-minute idle `agy acp` worker reaper (`DEFAULT_MAX_IDLE_SESSION_AGE_MS`).
- **Terminal control scrubbing & root-cause diagnostic extraction on tool outputs**:
  - Scrubs ANSI escape sequences (`CSI`, `OSC`, `DCS`), backspace overstrikes, and bare `\r` progress-bar overwrites (preserving `\r\n` / `\r\r\n` ConPTY line endings) when forwarding `ToolResult` payloads to `agy acp`, while keeping 100% raw original content in `~/.liftgate/spills/` and leaving `SessionPool` hashes untouched.
  - Rescues buried compiler, test, and runtime failure diagnostics (`error[E...]`, `Caused by:`, `panicked at`, `FAILED`, etc., filtering structured info-log noise) from omitted middle sections when oversized tool outputs are head+tail truncated.
- **Host-installed Antigravity plugin isolation, parallel read-only batching & schema-aware argument coercion**:
  - Injects `GIT_TERMINAL_PROMPT=0`, `GIT_PAGER=cat`, `AGY_FAST_AUTO_UPDATE=off`, and `NO_UPDATE_NOTIFIER=1` into supervised `agy` subprocesses, prohibits internal host/plugin MCP tools (`call_mcp_tool`, `mcp_*`) in `<api_gateway_bridge_rules>`, guides parallel read-only XML batching in single turns, normalizes `null` function arguments to `{}`, and unwraps JSON-stringified `array` / `object` fields when declared in the client tool's JSON Schema.

### Removed
- **Removed experimental GPUI desktop client (`crates/liftgate-desktop`) and desktop installer workflows**:
  - Removed `liftgate-desktop` (`gpui-kit`), `DesktopUiPrefs`, `.github/workflows/release-ui.yml`, and OS-specific desktop packaging scripts while preserving `liftgate-core` as a clean headless Rust control plane for a future Flutter + Rust desktop client.

## [0.2.4] - 2026-11-19

### Fixed
- Disable Codex CLI's built-in update prompt in Liftgate sessions launched from the CLI or desktop terminal so the installer cannot inherit the session's gateway credentials or proxy settings. Run `codex update` or `lg cx update` from a regular shell to update with its original environment.

## [0.2.3] - 2026-11-19

### Added
- **Lossless local file spill (`~/.liftgate/spills/`) paired with every truncation and omission path**:
  - Added a bounded, atomic, content-addressed `SpillStore` (`256` files / `256 MiB` retention cap, private `0o700`/`0o600` permissions on Unix, deduplicated `<slug>-<sha256_16>.<ext>` filenames) wired into every single-turn truncation, compaction, and archival omission path across `liftgate-types` and `liftgate-server`.
  - Oversized tool outputs, pasted inputs, tool call arguments, `<developer_instructions>`, `<caller_system_instructions>`, `/compact` instructions, Code Mode TypeScript declarations, compacted `<client_tools>` / `<client_tools_update>` JSON catalogs, cold-history omitted turns and archival entries, and `web_fetch` extracted web pages now persist 100% of their original content locally before head+tail truncation and embed the exact local file path (plus omitted line ranges) directly inside the inline omission notice.

### Changed
- **Structured `thiserror` error hierarchy across workspace crates**:
  - Replaced hand-formatted error strings (`format!`, `Result<_, String>`, ad-hoc `io::Error::new`, and error-text substring checks) across `liftgate-types`, `liftgate-server`, `liftgate-core`, `liftgate`, and `liftgate-desktop` with typed `thiserror` enums (`ProxyUrlError`, `ProcessGroupError`, `SessionCwdError`, `RequestBodyError`, `WebFetchError`, `UpgradeInputError`, `TransferError`, `ArchiveError`, `GatewayTransportError`, `DaemonStopError`, `DesktopLaunchError`, `TuiActionError`, and `FormValidationError`) that preserve full `#[source]` chains via `format_error_chain`.

### Removed
- **Removed `--long-context` (`AGY_LONG_CONTEXT`) and multi-chunk Flash seed replay (`hydration`)**:
  - Live black-box verification against `agy acp` v1.5.11 confirmed that upstream enforces a hard post-turn auto-compaction cliff at `524,288` tokens (`50%` of `1,048,576`) on Gemini sessions and a `191,579`-byte single-turn `session/prompt` cutoff. Liftgate now exclusively uses zero-side-effect single-turn `176,000`-byte prompts paired with warm `SessionPool` reuse and `500,000 / 425,000` Gemini context limits.

## [0.2.2] - 2026-11-19

### Added
- **Live upgrade progress bars, transfer speed, and ETA across CLI and Desktop**:
  - Streamed verified HTTPS downloads (`lg upgrade`, `lg agy install`, `lg agy update`, and `liftgate-desktop`) with live `Content-Length` detection via `curl -D` response headers (handling HTTP proxy `CONNECT` tunnels and redirects), sliding-window transfer-rate estimation (`KiB/s` / `MiB/s` / `GiB/s`), and ETA calculation.
  - Added a 6-stage animated terminal progress bar (`TransferProgressDisplay`) on interactive TTYs (honoring `NO_COLOR`, `TERM=dumb`, `--json`, and raw TUI mode) plus final transfer-size and average-speed summaries.
  - Added a shared Warm Editorial progress panel (`transfer_progress_panel`) in `liftgate-desktop` across the System self-upgrade card, AGY lifecycle card, and Environment Doctor quick-install action.

### Changed
- **Gemini 4 Neon optimal routing & effort adaptation**:
  - Confirmed `gemini-4-neon-*` and `gemini-pro-orchestrator-neon` inherit Liftgate's 500k / 425k default context policy (`1M / 850k` under `--long-context`, `80,000`-byte Codex truncation cap, and Claude Desktop `supports1m`/`prefer1m`), matching upstream Antigravity's `1,048,576`-token ACP `usage_update` window.
  - Added `gemini-pro-orchestrator-neon` alias routing, ranked `neon` in `select_fastest_gemini_model` above Argon/Carbon when Hydrogen/Flash are unavailable, honored explicit effort lowering from `-xhigh` models (`xhigh` -> `high`/`medium`/`low`) without letting adaptive thinking accidentally downgrade explicit `-xhigh` selections, mapped `*-xhigh` to native Claude Code `effortLevel: "xhigh"`, aligned `neon-low`/`hydrogen-low` to the `claude-haiku-5-5` capability tier, prioritized Gemini 4 Neon in `/v1/codex-models`, and derived per-model `supported_reasoning_levels` dynamically from the live ACP catalog.

### Fixed
- **Raised `agy` and self-upgrade binary size limits (`1 GiB` for `agy`, `512 MiB` for Liftgate)** so `lg agy install` and `lg agy update` no longer fail with `extracted binary exceeded safety size bound` on larger Antigravity CLI v1.5.11+ builds (whose decompressed Unix binaries exceed 256 MiB and Windows `.exe` approaches 224 MiB), extended payload timeouts to 10 minutes, and refined recovery hints for local archive/extraction failures.

## [0.2.1] - 2026-11-18

### Added
- **One-line CLI installers (`scripts/install.sh` & `scripts/install.ps1`)**:
  - Added a strict POSIX `sh` installer (`curl -fsSL https://raw.githubusercontent.com/acking-you/liftgate/main/scripts/install.sh | sh`) for Linux (`musl` static & `glibc`), macOS (Apple Silicon & Intel, preferring native `aarch64-apple-darwin` even under Rosetta 2), and FreeBSD, plus a PowerShell installer (`irm https://raw.githubusercontent.com/acking-you/liftgate/main/scripts/install.ps1 | iex`) for Windows (`x64`, `ARM64`, and `x86`).
  - Enforces fail-closed `SHA256SUMS` verification, `--version` smoke checks, atomic same-directory staging safe while a background gateway is running, isolation from system-packaged (`dpkg`/`rpm`, including merged-`/usr` `/bin` symlinks) and Inno Setup desktop installs, login + interactive shell `PATH` setup, and `LIFTGATE_VERSION`, `LIFTGATE_BIN_DIR`, `LIFTGATE_NO_MODIFY_PATH`, `LIFTGATE_TARGET`, `LIFTGATE_REPO`, and `LIFTGATE_BASE_URL` overrides.

### Changed
- **500K default Gemini context window across `/v1/responses`, `/v1/messages`, `lg cc`, and `lg cx`**:
  - Raised default `gemini-*` context limits from `280,000 / 245,000` to **`500,000 / 425,000`** tokens across `GET /v1/models` (now including per-model `description` metadata), `GET /v1/codex-models`, Claude Code `modelSettings.autoCompactWindow`, CLI status, and `liftgate-desktop` (retaining `1,000,000 / 850,000` under explicit `--long-context`), and updated `infer_live_long_context` so 500k default gateways are never misclassified as experimental 1M mode.
  - Scaled Codex per-tool output `truncation_policy.limit` to `80,000` bytes on 500k+ models, raised default HTTP request body / ACP line limits to `32 MiB` / `48 MiB` (with pre-body authentication, streaming `413` payload caps, zero-clone message handoff, stateless history elision, and compact `Bytes`-backed response caching in `SessionPool`), doubled lossless cold-session Flash hydration capacity (`MAX_HYDRATION_SEED_CHUNKS = 10`, ~1.73 MB) and bounded cold-history tail retention, counted embedded `tool_result` image blocks in `POST /v1/messages/count_tokens`, unlocked extended >200k context (`supports1m` / `prefer1m`) for 500k Gemini models in Claude Desktop (`lg cd`), added `ANTHROPIC_DEFAULT_FABLE_MODEL` routing, and prevented `modelOverrides` from shadowing distinct selectable models (such as `claude-sonnet-4-6`) in Claude Code's `/model` picker.
- Refreshed `README.md`, `README.zh-CN.md`, and `docs/usage*.md` with one-line CLI install commands, a dedicated **Liftgate Desktop** overview, and direct download links to the latest `vX.Y.Z-ui` desktop installers.

### Fixed
- Warmed the model catalog and recorded `last_auto_updated_from` telemetry atomically before publishing a hot-swapped `LiveAcpClient` generation during idle `agy` auto-updates.

### Removed
- Removed obsolete `start-agy.{ps1,cmd,sh}` wrapper scripts from the repository and release archives (superseded by the single-binary `lg cx`, `lg cc`, `lg cxa`, and `lg cd` launchers).

## [0.2.0] - 2026-11-17

### Added
- **Standalone native GPUI desktop application (`liftgate-desktop`)**:
  - Built on `gpui-kit 0.9` with a Warm Editorial / StaticFlow (`ackingliu.top`) Light & Dark design palette (`#faf9f5` warm paper / `#141413` ink / `#c96442` terracotta accent / `.sf-term` `#111110` terminal panels), defaulting automatically to the current OS appearance (live-tracking system dark/light changes) and OS locale (`中文` / `English`), with one-click overrides persisted in `~/.liftgate/desktop-ui.json`.
  - Runs completely standalone with zero external `liftgate` / `lg` CLI binary dependency via built-in headless `serve`, `__desktop-watch`, and `__desktop-msix-launch` subcommands.
  - Covers 100% of CLI capabilities across six fully bilingual (`中文` / `English`) workspaces: **Overview & Gateway** (`ServeArgs` configuration, managed daemon lifecycle, embedded Web dashboard launcher), **Live Telemetry & Sessions** (auto-reconnecting `/api/telemetry/events` SSE stream with bounded `watch` coalescing, warm `SessionPool` eviction, searchable protocol-filtered turn inspector), **AI Launchers & Config Sync** (zero-side-effect Claude Code & Codex CLI system-terminal launchers with Code Mode toggles, reusable self-contained launcher scripts under `~/.liftgate/launchers/` when copying commands, zero-pollution Codex App & Claude Desktop GUI launchers + session journal restore, and non-destructive `config` dry-run/sync/uninstall), **Models Catalog** (live `/v1/models` explorer, context limits, one-click default & session title model switching, and harness launch), **Antigravity (`agy`) & Proxy** (`agy` SHA-512 install/update/reinstall, `agy acp --login`, idle auto-update toggle, arbitrary `agy` command runner, and proxy configuration + latency probe), and **Logs, Doctor & System** (live `gateway.log` & `agy` stderr viewer, environment doctor with quick-fix actions, `lg` PATH alias installer, shell completions preview, and SHA-256-verified atomic self-upgrade).
  - Bundled `liftgate-desktop` into macOS (Apple Silicon & Intel), Windows (x64 & ARM64), and Linux (`x86_64-unknown-linux-gnu`) release archives and `upgrade` workflows.
- **Dedicated cross-platform Desktop Release pipeline (`vX.Y.Z-ui`)**:
  - Automated `Release Liftgate Desktop` workflow publishing Windows x64 & ARM64 Inno Setup installers (`-setup.exe`) and portable `.zip` bundles, macOS Apple Silicon & Intel `Liftgate.app` `.dmg` disk images and `.zip` bundles (with Mach-O single-arch/dylib portability audit, optional Developer ID signing + notarization + stapling, and read-only mounted DMG verification), Linux x86_64 (`glibc 2.35+`) `.AppImage`, `.deb`, and `.tar.gz` packages, plus `release-manifest.json` (with Ed25519 signature support) and `SHA256SUMS` while keeping `vX.Y.Z` as GitHub's `Latest` release for seamless `lg upgrade` compatibility.

### Changed
- Codex and Claude Code title requests default to `gemini-4-hydrogen-low`. Select a model and press `t` in the Models tab of `lg tui` (or click **Set Title** in `liftgate-desktop`) to change it for subsequent titles. Automatic fast-model selection skips Gemini 3.8 Flash.
- `lg cx` and `lg cc` now allow 30 minutes of stream inactivity by default. Claude Code also waits up to 30 minutes for response headers. The gateway's default per-turn deadline is now 30 minutes.
- Extracted all shared control-plane logic (`agy_manager`, `cli`, `client`, `config_sync`, `daemon`, `desktop`, `error`, `format`, `harness`, `serve`, `state`, `terminal`, `upgrade`, and embedded `web/dist` asset bundling) into a dedicated `liftgate-core` library crate shared by `liftgate`, `lg`, and `liftgate-desktop`.

### Fixed
- **Isolated `CODEX_HOME` and auth routing in `lg codex-app` (`lg cxa`)**:
  - Fixed Windows MSIX activation (`OpenAI.Codex` via `Invoke-CommandInDesktopPackage`) dropping `CODEX_HOME`, `AGY_GATEWAY_API_KEY`, `NO_PROXY`, and `CODEX_CLI_PATH` across the out-of-process `IDesktopAppXActivator` COM boundary by launching through a headless in-container helper (`conhost.exe --headless <liftgate> __desktop-msix-launch` with `-PreventBreakaway`) that records the exact spawned GUI PID and preserves all environment variables without flashing a console window.
  - Stopped copying `~/.codex/auth.json` (user ChatGPT OAuth tokens) into the ephemeral `CODEX_HOME`; `lg cxa` now always synthesizes a dedicated API-key `auth.json` (`0o600`) paired with `cli_auth_credentials_store = "file"`, `forced_login_method = "api"`, `check_for_update_on_startup = false`, `features.{remote_control,in_app_updates,remote_plugin,recommended_plugins} = false`, and inline `requires_openai_auth = false` + `experimental_bearer_token` under `[model_providers.agy]` (stripping conflicting user `profile` / `openai_base_url` / `forced_chatgpt_workspace_id` overrides and host-scoped `[marketplaces.openai-bundled]` entries) so Codex App never signs into the user's ChatGPT account, queries the OS keyring, downloads unauthenticated MSIX runtime updates, or stalls startup on ChatGPT-only remote plugin catalogs.
  - Migrated the persistent isolated `--user-data-dir` profile from `desktop/codex-app` to `desktop/codex-app-isolated` and automatically retired/cleaned up stale v0.1.8 `desktop/codex-app` sessions whose Chromium storage had cached ChatGPT login cookies.
- **Daemon restart safety, CLI `logs --acp` fallback & Windows path quoting**:
  - Preserved all non-form daemon settings (`agy_bin`, `acp_cwd`, `ui_dir`, and `GatewayLimits`) across `liftgate-desktop` and `lg restart`, validating model/mode/limits/`agy` binary resolution and target-port availability before stopping an already-healthy daemon.
  - Preserved literal backslashes inside double-quoted and unquoted Windows paths in `parse_cli_tokens`, eliminated duplicate browser launches on `lg restart --open`, and restored `lg logs --acp` live `agy acp` stderr diagnostics when running `liftgate serve` in the foreground without a managed daemon PID.

## [0.1.8] - 2026-11-16

### Added
- **Full native command & session workflow support in `lg cx` (`liftgate codex`) and `lg cc` (`liftgate claude`)**:
  - **Position-independent Liftgate flag extraction & conflict resolution**: Liftgate options (`-m`/`--model`, `--fast-model`, `--no-bypass`, `--code-mode`, `--code-mode-only`, `--no-code-mode`, `--listen`, `--api-key`, etc.) now hoist cleanly from anywhere before an explicit `--` (e.g. `lg cx resume --last -m gemini-3.8-pro-high`, `lg cc -r <id> -m gemini-3.8-flash-low`, `lg cx review --uncommitted -m gemini-4-carbon-high`). Freed `-w` on `lg cc` for native `claude --worktree`, `--ephemeral` on `lg cx` for native `codex --ephemeral`, `--desktop` on `lg cc -c/-r` for native session handoff, inner child `--` arguments (`lg cx sandbox ... -- ...`), and subcommand `-h`/`--help` (`lg cx resume --help`, `lg cc mcp -h`).
  - **Cross-CLI ergonomic session aliases**: `lg cc resume` / `lg cc resume --last` / `lg cc resume <id>` / `lg cc continue` / `lg cc fork [--last | <id>]` map to Claude Code's `--resume`, `--continue`, and `--fork-session` flags, while `lg cx -r` / `--resume[=<id>]` / `--continue` map to Codex's `resume` / `resume --last` (preserving `-c` for `codex --config`).
  - **Subcommand-aware process dispatch**: local/offline commands (`codex queue`, `archive`, `unarchive`, `delete`, `mcp`, `plugin`, `features`, `sandbox`, `completion`, `app-server daemon`, `-V`; `claude logs`, `attach`, `stop`, `rm`, `agents --json`, `mcp`, `plugin`, `auth`, `auto-mode`, `purge`, `-v`) bypass gateway boot and preserve `argv[1]`, while gateway-backed non-bypass subcommands (`codex agents`, `review`, `doctor`, `debug`, `app-server`; `claude agents`, `respawn`, `doctor`, `ultrareview`) receive scoped gateway configuration without incompatible CLI flags.
- **Cross-platform zero-pollution desktop launchers for Codex App (`lg codex-app` / `lg cxa` / `lg cx --app`) and Claude Desktop (`lg claude-desktop` / `lg cd` / `lg cc --desktop`) across Windows, macOS, and Linux**:
  - **Codex App**: discovers macOS `.app` bundles, Windows standalone & Microsoft Store MSIX packages (`OpenAI.Codex` activated via `Invoke-CommandInDesktopPackage` with package identity), and Linux `.deb` / Flatpak / AppImage installs; synthesizes an isolated physical `CODEX_HOME` (read-only merge of `~/.codex/config.toml` + `auth.json` without touching `~/.codex`) and scoped Electron `--user-data-dir` (with OS-level `lockfile` / `SingletonLock` live-owner detection and `--ephemeral` mode) while keeping `HOME` / `USERPROFILE` / `APPDATA` intact for child developer shells.
  - **Claude Desktop**: routes Chat, Cowork, and embedded Code tabs through a new `/claude-desktop` Third-Party Inference (`deploymentMode: "3p"`) gateway namespace that encodes Antigravity ACP models into reversible Claude-safe route IDs (`claude-{opus|sonnet|haiku}-5-5-lg--<model_id>`); records atomic pre-modification journals (`~/.liftgate/desktop-journals/`) across macOS, Linux (XDG + Flatpak), and Windows (`%APPDATA%`, `%LOCALAPPDATA%`, and MSIX `Packages\Claude_*\LocalCache`), watches GUI exit via a detached reaper (or `--wait`), and surgically restores original configuration while preserving concurrent `mcpServers` / preference edits.
  - Added Codex App & Claude Desktop shortcuts to the interactive `lg` cockpit and readiness rows to `lg doctor`.

### Fixed
- **Real-time incremental XML client tool call streaming (`apply_patch`, `exec`, `tool_use`, `function_call`)**: `IncrementalToolParser` now emits `ToolCallStart` immediately upon recognizing a valid tool header inside `<agy_tool_call_{nonce}>` and streams decoded `ToolCallDelta` slices for raw/freeform custom tools before `</agy_tool_call_{nonce}>` arrives (failing cleanly with `response.failed` / SSE `error` if truncated mid-stream). OpenAI `/v1/responses` SSE immediately finalizes the preceding `AgentMessage`, opens `response.output_item.added` (`status: "in_progress"`), and streams live `response.custom_tool_call_input.delta` chunks (eliminating 50s+ silent buffering on large patches), while Anthropic `/v1/messages` SSE opens `content_block_start(tool_use)` immediately and Liftgate telemetry transitions to `CallingClientTool` in real time.
- **Zero-wait post-tool short-circuiting on internal `agy acp` sub-steps, native tool calls, and inline retry banners**: after capturing a client XML tool call or server-side `web_fetch`, `turn_runner` immediately short-circuits trailing `AgentThoughtChunk` sub-calls, unwanted native ACP `ToolCall` invocations (e.g. `edit_file` in `liftgate-empty-cwd`), transient `503` retry banners, and mid-line `⚠` banners glued directly after `</agy_tool_call_{nonce}>` without a newline (while leaving `⚠` diagnostics inside `<agy_tool_call_{nonce}>` payloads and ordinary assistant prose completely untouched, and failing cleanly if an open streamed tool call is interrupted before its closing tag), eliminating 8–26s post-tool turn hangs while keeping clean tool stops intact for warm `SessionPool` reuse.

### Changed
- Pinned workspace Rust toolchain to `1.100.0` and refreshed Rust and Web dashboard dependencies.

## [0.1.7] - 2026-11-16

### Added
- **End-to-end Code Mode (`exec` + `wait` / `REPL`) adaptation for OpenAI Codex CLI (`0.169+`) and Anthropic Claude Code**:
  - Preserved full multi-kilobyte embedded TypeScript declarations (`declare const tools: { ... }`, `ALL_TOOLS`, `store`/`load`/`yield_control` helpers, and Claude `REPL` Bun sandbox documentation) up to `36 KB` instead of truncating Code Mode orchestrator tool descriptions at `600` characters, seamlessly spilling `> 16 KB` catalogs into Turn 1's `<client_tools_update>` block without breaking `_meta.antigravity.systemPrompt.append` limits or warm `SessionPool` reuse.
  - Updated OpenAI `/v1/responses` SSE & input normalization for Codex `0.169+`: included `call_id` (and optional `namespace`) on `response.custom_tool_call_input.delta` / `done` and `CustomToolCall` items, added full round-trip support for `tool_search` (`tool_search_call` / `tool_search_output`), `additional_tools`, `mcp_tool_call_output`, `input_audio` tool outputs, mid-thread `configuration_update` reasoning-effort switches (including `"ultra"` / `"persistent"`), and recursive Codex Guardian v2 security classifier routing to ephemeral `gemini-*-flash-low` sessions.
  - Hardened `<agy_tool_call_{nonce}>` incremental parsing for multi-line Code Mode JavaScript (`// @exec:` pragmas, regexes, template literals, unescaped inner quotes, bare JS fallback when models follow `exec`'s `"not JSON"` prompt hint literally, and Claude `REPL` `{"code": "..."}` salvage).
  - Extended Anthropic `/v1/messages` and model resolution with `claude-fable-*` family mapping and `container`, `allowed_callers`, `defer_loading`, and `caller` wire fields.
  - Enabled Code Mode by default across `lg codex` (`lg cx`), `lg claude` (`lg cc`), `lg config`, `start-agy.*`, and `GET /v1/codex-models` (`tool_mode: "code_mode"` + `features.code_mode = true` on Codex; `CLAUDE_CODE_EXPERIMENTAL_CODE_MODE=1` on Claude Code), with `--code-mode-only` for strict V8-only Codex orchestration and `--no-code-mode` (`?tool_mode=direct`) to opt out.

## [0.1.6] - 2026-11-15

### Fixed
- **Prevented multi-subcall `cached_read_tokens` inflation from prematurely triggering Codex / Claude Code auto-compaction**: when `agy acp` executes multiple internal `search_web` or retry sub-steps inside a single `session/prompt` RPC (multiplying a ~`100k` cached prefix into `~650k–720k` cumulative billable tokens), `turn_runner` now reconciles client-reported `usage` downward as well as upward against `UsageUpdate` single-window context occupancy (with a per-turn subcall-ceiling fallback when `UsageUpdate` is absent and full occupancy tracking across warm `SessionPool` commits), while preserving cumulative billable token totals in Liftgate telemetry.

## [0.1.5] - 2026-11-15

### Fixed
- **Automatic Head+Tail middle-truncation for oversized tool outputs & single-turn inputs**: replaced the hard `prompt is too long for the ACP single-turn limit` `400` rejection with a `176,000`-byte water-filling Head+Tail line-boundary truncator (`truncate_head_tail_lines` + `render_smart_bounded_active_slice`). Large command/file outputs (`~195 KB+`) now keep ~55% opening lines and ~45% closing lines intact with an explicit `[Gateway truncated ...: omitted M bytes across lines X..=Y ...]` notice, leave small sibling tool results 100% untouched, and preserve warm `SessionPool` prefix-hash hits on subsequent turns without interrupting agentic loops.
- **Standard reactive auto-compaction error wire contracts for OpenAI Codex & Claude Code**: mapped context-window overflows (`HydrationCompacted`, upstream ACP context-length errors, and directive overflows) across both HTTP JSON and SSE (`response.failed` / `event: error`) to OpenAI's `code: "context_length_exceeded"`, `param: "input"`, `"Your input exceeds the context window of this model. Please adjust your input and try again."` and Anthropic's `type: "invalid_request_error"`, `"prompt is too long: {used} tokens > {max} maximum"`, enabling automatic client-side reactive compaction.
- **Bounded tool-schema delta & `web_fetch` continuation payloads**: added progressive 3-tier schema slimming for large `<client_tools_update>` directives (`<= 48 KB`), bounded `/compact` directives, and Head+Tail clamping on oversized server-side `web_fetch` continuations.

## [0.1.4] - 2026-11-15

### Fixed
- Unify harness-agnostic system prompt handling across the canonical engine (`NormalizedTurnRequest::materialize_system_instructions`), OpenAI `/v1/responses`, and Anthropic `/v1/messages` (including `role: "system" | "developer"` message entries): caller system prompts always normalize into `<developer_instructions>` inside `messages` instead of `_meta.antigravity.systemPrompt.append`, eliminating false upstream `429 RESOURCE_EXHAUSTED` rejections across Claude Code, Codex CLI, OpenCode, and third-party harnesses while preserving warm `SessionPool` prefix reuse, `/compact` dialogue matching, and Auto Mode classification.
- Cap `_meta.antigravity.systemPrompt.append` at `16 KB` (`MAX_SYSTEM_APPEND_BYTES`), automatically spilling excess `<client_tools>` schemas (e.g. OpenCode or multi-MCP setups) into Turn 1's `<client_tools_update>` directive, and slim oversized `<developer_instructions>` blocks on single-turn prompts without ever truncating caller user inputs or tool outputs.
- Align `lg cc` ephemeral `effortLevel` with the selected model suffix (`-xhigh`/`-high`/`-thinking` -> `high`, `-medium` -> `medium`, `-low` -> `low`) unless `--effort` or `--model` is passed explicitly, preventing Claude Code's default `medium` effort from silently downgrading `-high` models.
- Clear `HANDLE_FLAG_INHERIT` on parent stdio handles while spawning the Windows background daemon and avoid combining mutually exclusive `DETACHED_PROCESS | CREATE_NO_WINDOW` flags so piped invocations (`lg start | Out-Null`, CI scripts) return immediately without holding parent pipes open.

### Changed
- Propagate live `--long-context` policy across `lg cc`, `lg cx`, `lg cfg`, `lg models`, `lg status`, and `lg top` without promoting legacy gateways, and resolve caller model aliases against the discovered catalog when computing per-model Claude Code `autoCompactWindow` thresholds.
- Resolve `opus`, `sonnet`, and `orchestrator` family aliases dynamically against the newest matching entries in the live ACP catalog (including `claude-opus-4-6-thinking`, `claude-sonnet-4-6`, and `gemini-pro-orchestrator-argon`).
- Preserve user-authored top-level Claude Code `autoCompactWindow` values during `lg cfg` merge and `--uninstall`, removing the `110000` fallback only when Liftgate's managed picker is present.
- Avoid duplicate active-turn rendering in single-turn prompt assembly and add compile-time context-window and chunk-size invariants.

## [0.1.3] - 2026-11-15

### Changed
- Default to one ACP prompt per client step with no Flash hydration or synthetic acknowledgement turns. Oversized cold histories retain bounded, marked archival context; oversized current input or tool updates return an explicit error instead of silently truncating the current request.
- Advertise transport-aware windows and compaction thresholds: Gemini 280k/245k, Claude 200k/170k, GPT-OSS 128k/110k. Codex catalogs now include a maximum window cap, and launchers no longer force every model to 1M. Claude uses per-model auto-compaction settings with conservative handling of shared canonical aliases.
- Make multi-turn Flash hydration and Gemini's advertised 1M/850k window experimental and opt-in via `--long-context[=true|false]`, `AGY_LONG_CONTEXT`, or `settings.json`'s `long_context`. Preserve the selected mode through managed restarts. This does **not** bypass upstream automatic compaction; the v0.1.2 description overstated that capability.

### Fixed
- Return non-retryable context errors when experimental hydration triggers upstream compaction or exceeds the seed-turn capacity, preventing repeated replay and silent loss of middle segments.
- Include cache reads/writes in OpenAI input usage and stop double-counting reasoning output. Report final context occupancy separately from cumulative internal call consumption, retaining pre-compaction occupancy so clients do not miss their compaction threshold.
- Keep warm `/compact` reuse, tool/model synchronization, multimodal forwarding, and direct requested-model quota/capacity errors intact.

## [0.1.2] - 2026-11-15

### Added
- **Lossless multi-chunk Flash context hydration & upstream compaction recovery**:
  - Bypasses upstream `agy acp`'s `191,578`-byte single-turn truncation cliff and ~`300k–320k` post-turn background compaction limit by streaming conversations above `160 KB` (up to `~900 KB` / `~300k–430k` tokens) losslessly across `<= 148 KB` hydration turns on `gemini-*-flash-low` before switching the same ACP session to the requested target model.
  - Monitors ACP `UsageUpdate` frames (`used` vs. `size`) to detect post-turn backend compaction drops (`>= 64k` peak dropping by `> 50%`), delivering the current turn's uncompacted response and retiring the compacted worker afterward so subsequent turns rehydrate cleanly.
  - Launches `agy acp` with `--include-default-customizations=false` by default (unless overridden via `--acp-arg`), stripping ~`4.5k` tokens of Antigravity IDE default skills/subagents/slash-commands per session while keeping built-in `search_web` enabled.
- **Warm `/compact` session reuse & tool/effort-invariant KV cache continuity**:
  - Added pure dialogue-hash matching (`compaction_lookup`) so Codex CLI (`CONTEXT CHECKPOINT COMPACTION`) and Claude Code (`/compact`) summarization turns reuse the already-warm coding ACP session instead of cold-replaying history, then retire the pre-compaction worker cleanly.
  - Decoupled client tool definitions and mid-session model/effort switches from `SessionPool` prefix hashes, syncing tool mutations incrementally via `<client_tools_update>` so Plan/Act mode switches, `ToolSearch`, lazy `mcp__codex_apps__*` connectors, and `/effort` changes never invalidate warm sessions.
- **Multimodal tool results & Codex async user-input capabilities**:
  - Extracted nested `input_image` / base64 `image` payloads inside OpenAI `/v1/responses` `function_call_output` / `custom_tool_call_output` items (`view_image`, Playwright/MCP screenshots) and Anthropic `/v1/messages` `tool_result` blocks into native `AcpPromptBlock::Image` frames instead of serializing raw base64 strings.
  - Advertised `request_user_input_async`, `send_user_message_async`, `send_message_to_user_async`, and `clock` in `experimental_supported_tools` (plus `supports_image_detail_original = true` and `web_search_tool_type = "text_and_image"`) on `GET /v1/codex-models` and generated Codex catalogs.
- **Antigravity CLI (`agy`) lifecycle, login & passthrough commands (`lg agy`)**:
  - `lg agy` (`lg agy status`, `--json`, `--offline`) inspects `agy` installation path, local vs. latest upstream version, Google account login status (via live gateway catalog or official `agy models` probe), active proxy policy, and idle auto-update status.
  - `lg agy install` and `lg agy update` download official platform releases (`windows_amd64`, `windows_arm64`, `darwin_arm64`, `darwin_amd64`, `linux_amd64`, `linux_arm64`, `linux_*_musl`, `android_*`), enforce fail-closed SHA-512 verification against the official Antigravity manifest, extract `antigravity` / `agy` archives in safe Rust, smoke-test `--version`, and register user `PATH` via `agy install --skip-aliases`.
  - `lg agy login` delegates interactive authentication to `agy acp --login` (`--install` auto-installs `agy` first if missing) and restarts any active managed background gateway afterward; `lg agy models`, `lg agy mcp`, `lg agy plugin`, `lg agy changelog`, `lg agy run`, and external subcommand passthrough run official `agy` commands with Liftgate's proxy policy applied.
  - Added `[i] Antigravity CLI (agy)` and `[l] Antigravity Sign-In` quick actions and live `AGY CLI` / `Proxy` / `Idle Auto-Update` status indicators to the `lg` interactive cockpit, `lg status`, `lg doctor`, `lg top`, and the embedded React Web dashboard.
- **Explicit forced `agy` proxy management (`lg proxy` / `lg px`)**:
  - Defaults strictly to **no proxy** (`direct` mode, stripping ambient `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` instead of implicitly inheriting OS registry proxies).
  - Supports shorthand port (`lg proxy 7890` -> `http://127.0.0.1:7890`), `host:port`, `http://`, `https://`, `socks5://`, `socks5h://`, opt-in OS proxy import (`lg proxy system`), connectivity testing (`lg proxy test`), and instant disable (`lg proxy off`), persisting in `~/.liftgate/settings.json` and forcibly injecting the proxy into `agy` on startup (also overridable via `--agy-proxy` / `AGY_PROXY`).
- **Configurable background idle auto-update for `agy` (`lg agy auto-update`)**:
  - Enabled by default (`true`) and toggleable via `lg agy auto-update [on|off|status]` or `--agy-auto-update` / `--no-agy-auto-update` / `AGY_AUTO_UPDATE`.
  - Periodically checks the official Antigravity manifest while the gateway is running, defers updates whenever HTTP turns or ACP streams are active, and hot-swaps `agy` during idle windows with SHA-512 verification, Windows `.exe` lock release, and automatic rollback if the new binary fails ACP handshake.

### Changed
- **Removed silent cross-model `429` failover**: upstream `429 RESOURCE_EXHAUSTED` / `MODEL_CAPACITY_EXHAUSTED` errors now abort in `0ms` and return directly to the caller as HTTP `429` (`rate_limit_error` / `rate_limit_exceeded`) or SSE `response.failed` / `event: error` on the exact requested model without silently downgrading or switching models.

### Fixed
- **Preserved timestamps & token-budget reminders without breaking session prefix hashes**: split billing-header scrubbing (`strip_billing_noise`: strips only `x-anthropic-billing-header`, `cch=...`, and `<fast_mode_info>`) from hash normalization (`strip_unstable_harness_noise`), ensuring `<current_time_reminder>`, `<current_time>`, `<timestamp>`, `<budget:token_budget>`, `<context_window>`, and `<rollout_budget>` reach the model intact while volatile reminder mutations never cause `SessionPool` misses.
- **Eliminated slash-command interception & compaction prompt misordering**: escaped leading `/` characters with `\u{200b}` in outbound ACP text blocks so user `/compact` or `/review` prompts are never intercepted by `agy acp`'s internal slash-command router, and placed Codex compaction `instructions` at the tail of `messages` rather than ahead of the transcript.

## [0.1.1] - 2026-11-15

### Added
- **In-place CLI self-upgrade (`lg upgrade` / `liftgate upgrade`)**:
  - Queries GitHub Releases (`--check` / `-c`, `--version <tag>`, `--force`, `--proxy <url>`, `--json`, `--no-restart`) with automatic redirect fallback when unauthenticated `api.github.com` requests hit HTTP 403/429 rate limits, and passes any `GITHUB_TOKEN` / `GH_TOKEN` via `stdin` rather than command-line arguments.
  - Verifies release archives fail-closed against `SHA256SUMS` (and GitHub's native `sha256:` asset digest), extracts `.tar.gz` / `.zip` bundles in pure safe Rust with per-file size caps, smoke-checks `--version`, atomically updates both `lg` and `liftgate` (with rollback and Windows running-`.exe` backup sweeping), and seamlessly restarts any active managed background gateway daemon.
  - Added `[p] Check & Upgrade CLI` quick action to the bare `lg` interactive command center.

## [0.1.0] - 2026-11-15

### Added
- **Short `lg` CLI alias & ergonomic subcommands**: shipped both `lg` and `liftgate` binaries out of the box, added `lg alias` (`--name`, `--dir`, `--force`, `--uninstall`) for installing custom short aliases onto `PATH`, `lg completions <shell>` for Bash/Zsh/Fish/PowerShell/Elvish tab completion, and short subcommand aliases (`up`, `down`, `r`, `st`, `l`, `web`, `m`, `cc`, `cx`, `cfg`, `doc`).
- **Interactive Terminal UI (`ratatui`) & visual CLI design**:
  - Bare `lg` (in an interactive terminal) opens a quick-action **Command Center** cockpit showing live gateway health, session pool, and single-key launchers.
  - `lg top` (`lg tui` / `lg dash`) launches a 4-tab real-time terminal observability dashboard (*Turns & Inspector*, *Session Pool* with `x` idle eviction, *Models* with `Enter` live default-model switching, and *Live Logs* toggling `agy` stderr vs `gateway.log`).
  - `lg models --pick` (`lg m -i`) provides an interactive live-filtered fuzzy model selector that hot-switches the managed gateway default model.
  - Upgraded `status`, `models`, `doctor` (`--json` supported), `start`/`stop`, `logs`, and error diagnostics with `NO_COLOR`-aware semantic styling, rounded UTF-8 tables (`comfy-table`), non-blocking Braille progress spinners, and actionable recovery hints.
- **Full cross-platform CLI & daemon lifecycle**: `start` / `stop` / `restart` / `status` / `logs` / `ui` / `models` / `doctor` / `config` / `claude` / `codex` / `serve`, keeping `liftgate --listen ...` foreground flags 100% backwards-compatible.
- Embedded the companion React observability dashboard (`web/dist`) directly into `liftgate` at compile time (`crates/liftgate/build.rs`), with an SSE live-telemetry fallback page when built without Bun, optional `--ui-listen` dedicated port binding, and automatic `#api_key` / `#base_url` bootstrap handoff via `liftgate ui`.
- Added `lg claude` (`lg cc`) and `lg codex` (`lg cx`) zero-side-effect launchers that auto-start the background gateway if needed, inject process-scoped environment variables and auto-cleaned ephemeral settings/catalogs (`~/.liftgate/ephemeral/`), forward native arguments directly, and leave project directories, `~/.claude`, `~/.codex`, and the caller shell completely untouched on exit.
- Added `lg config` (`lg cfg`: `all` / `claude` / `codex`, `--global`, `--dir`, `--print`, `--uninstall`) to non-destructively generate, merge, back up (`*.liftgate.bak`), or cleanly remove local/global Claude Code and Codex CLI configurations.
- **17-target multi-platform release pipeline**: automated GitHub Actions builds and `SHA256SUMS` verification across Linux static `musl` (`x86_64`, `aarch64`, `armv7hf`, `i686`, `riscv64gc`), Linux `glibc` (`x86_64`, `aarch64`, `armv7hf`, `riscv64gc`, `powerpc64le`, `s390x`), FreeBSD (`x86_64`), macOS (`aarch64` Apple Silicon & `x86_64` Intel), and Windows MSVC (`x86_64`, `aarch64`, `i686`), plus `cargo-binstall` metadata.
- **Core ACP Gateway**:
  - Cross-platform (`Windows`, `Linux`, `macOS`, `BSD`) Rust API gateway supervising `agy acp --process-per-session --dangerously-skip-permissions` over `stdio` JSON-RPC 2.0.
  - Full OpenAI Responses API (`POST /v1/responses`, `GET /v1/responses/{id}`) with streaming SSE, `function` / `custom` / `namespace` tools, Codex `local_shell` & `apply_patch`, `reasoning.encrypted_content`, native `web_search`, and server-managed `open_page` URL fetching.
  - Full Anthropic Messages API (`POST /v1/messages`, `POST /v1/messages/count_tokens`) with Extended Thinking, parallel `tool_use` / `tool_result`, native `web_search_20250305` + SSRF-safe `web_fetch_20250910`, volatile header stripping (`cch`, `<total_tokens>`), and automatic Flash routing for Auto Mode & auxiliary requests.
  - Unified model discovery (`GET /v1/models`, `GET /v1/models/{model_id}`) and Codex catalog endpoint (`GET /v1/codex-models`), plus bounded LRU `SessionPool` with canonical prefix-hash reuse and `0ms` upstream `429` capacity failover.

### Fixed
- Repaired malformed LLM JSON inside `<agy_tool_call_{nonce}>` blocks (`crates/liftgate-types/src/parser.rs`) so unescaped regex/Windows backslashes (`\.`, `\s`, `\d`, `\users`), raw control characters (`\n`, `\r`, `\t`) inside multi-line `apply_patch` diffs, trailing commas, unescaped inner quotes in freeform `"input"` envelopes, and accidental inline/fenced markdown backtick wrappers are cleanly decoded into structured tool calls instead of leaking raw XML/JSON into assistant text; also coerced mismatched `input`/`arguments` shapes between `function` and `custom` tools across both `/v1/responses` and `/v1/messages`.
- Eliminated mid-session conversation amnesia on cold ACP session replays (`crates/liftgate-types/src/session_key.rs`): bounded `build_acp_prompt_blocks` to `180 KB` (safely below upstream `agy acp`'s ~250 KB tail-truncation cliff) using a 4-tier priority compactor that pins `<developer_instructions>`, every conversational user turn, prior turn-completion summaries, recent working steps, and `### Current Caller Input` while compacting/pruning bulky archival tool outputs.
- Surfaced upstream Antigravity quota exhaustion (`⚠ Individual quota reached...` and quota-related ACP errors) directly to clients as non-retryable Anthropic `400 invalid_request_error` / SSE `event: error` and OpenAI `429 insufficient_quota` / SSE `response.failed` instead of returning blank `end_turn` replies or poisoning pooled sessions.
- Guarded against silent zero-output upstream turns by evicting the affected session and returning an explicit upstream error rather than fabricating an empty assistant message.
- Short-circuited `agy acp` internal `Malformed function call` retries immediately when a valid XML client tool call or `web_fetch` block has already been captured, and tightened `<api_gateway_bridge_rules>` against empty native function calls and post-tool trailing text.
- Fixed Windows `start-agy` / `run-gateway` launchers (`start-agy.ps1`, `start-agy.cmd`, `run-gateway.ps1`, `run-gateway.cmd`): resolved `Resolve-NodeExecutable` PowerShell `(if ...)` command-lookup crash on `-Codex`, preserved direct console TTY handles (`isTTY`) when launching interactive Claude Code / Codex TUIs instead of piping stdout through function return assignments, guarded candidate `Test-Path` probes under `$ErrorActionPreference = "Stop"`, expanded `%VAR%` `PATH` entries, and bypassed system proxies on loopback requests.
