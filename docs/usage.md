# Usage guide

English · [中文](usage.zh-CN.md)

Run Liftgate, then point Codex CLI, Claude Code, OpenCode, Oh My Pi, Pi,
DeepSeek Harness or any OpenAI / Anthropic client at it. Every address below
assumes the default `http://127.0.0.1:8787`; to run the gateway on another
machine and connect local `cx`, `omp`, `pi`, `dsh`, `cc`, or `oc` clients
(either via `lg remote` or copy-paste manual configs), see the
[Remote gateway guide](remote.md).

## Before you start

- **Liftgate (`lg` / `liftgate`)**, installed in one command:
  ```bash
  # macOS / Linux / FreeBSD
  curl -fsSL https://raw.githubusercontent.com/acking-you/liftgate/main/scripts/install.sh | sh
  ```
  ```powershell
  # Windows (PowerShell)
  irm https://raw.githubusercontent.com/acking-you/liftgate/main/scripts/install.ps1 | iex
  ```
  You can also install via `cargo binstall liftgate`, download an archive from
  [GitHub Releases](https://github.com/acking-you/liftgate/releases/latest),
  or build from source with **Rust 1.100.0**:
  ```bash
  cargo install --path crates/liftgate --locked
  ```
  When **Bun** is installed at build time, `build.rs` compiles `web/` and embeds
  the production React dashboard directly into the single `liftgate` binary (no
  external `web/dist` folder needed at runtime). Without Bun, every API still
  works and `/` serves a lightweight built-in SSE telemetry page.
- **Antigravity CLI (`agy`)**: if `agy` is not on your machine yet, run
  `lg agy install` to download and SHA-512-verify the official platform binary,
  then run `lg agy login` once to sign in (`agy acp --login`). Liftgate finds
  `agy` on `PATH`, in standard install locations, or in `~/.liftgate/settings.json`
  (override with `--agy-bin <path>` or `AGY_BIN`).

## Manage the gateway service (`lg` / `liftgate` CLI)

Every archive and `cargo install` ships both `liftgate` and its short alias
`lg` (you can also install custom aliases via `liftgate alias --name <cmd>`).
Manage the background gateway, live TUI, and embedded Web UI from any directory
(state and logs live in `~/.liftgate`, configurable via `--state-dir` or
`LIFTGATE_HOME`):

```bash
lg                              # open interactive command center (on a TTY)
lg agy                          # inspect agy binary, version, login status, proxy & auto-update
lg agy install                  # download, SHA-512-verify & install official agy CLI
lg agy login                    # interactive Google login via official `agy acp --login`
lg proxy 7890                   # force outbound proxy into agy (`lg proxy off` restores direct default)
lg remote 10.0.0.8:8787         # target a remote Liftgate gateway (`--api-key`, `lg remote local` resets)
lg top                          # full-screen live TUI dashboard (aliases: tui, dash, monitor)
lg up                           # start background gateway + embedded Web UI (full: start)
lg up --open                    # start and open http://127.0.0.1:8787/ in your browser
lg st                           # live health, PID, session pool, tokens & active turns (full: status, --json)
lg l -n 100 -f                  # tail & follow ~/.liftgate/gateway.log (full: logs, --acp includes agy stderr)
lg web                          # open the browser dashboard (full: ui, --print prints URL)
lg m -i                         # interactively filter & switch default model (full: models --pick)
lg doc                          # check agy, claude, codex, opencode, omp, pi, dsh, proxy, embedded UI & auth readiness (full: doctor)
lg r                            # restart preserving (or overriding) settings (full: restart)
lg down                         # gracefully stop the background service and ACP process tree (full: stop)
lg upgrade                      # check GitHub Releases (`-c` / `--check`) and self-upgrade `lg` + `liftgate` (aliases: update, self-update)
lg alias --name lg              # install or remove (`--uninstall`) short executable alias on PATH
lg completions zsh              # generate shell completions (bash, zsh, fish, powershell, elvish)
liftgate serve                  # run in the foreground
```

In `lg tui`, press `3` to open Models, select a model, and press `t` to save it for future titles (default `gemini-4-hydrogen-low`), or press `b` / `v` to live-toggle the Hybrid MCP Tool Bridge and `>=300k` vision offload.

## Antigravity CLI (`lg agy`) & Proxy Management (`lg proxy`)

Liftgate manages the official `agy` CLI lifecycle, outbound proxy injection,
and background idle updates directly from `lg`:

```bash
# 1. Inspect agy presence, version, upstream release, login state, proxy & auto-update
lg agy                                  # or `lg agy --json`, `lg agy status --offline`

# 2. Install or manually update agy across Windows, macOS, Linux (glibc/musl) & Android
lg agy install                          # SHA-512 verified from official Antigravity manifest
lg agy update                           # check & update agy now (restarts running daemon)

# 3. Configure forced proxy for agy (DEFAULT: no proxy / direct connection)
lg proxy                                # show current proxy policy (alias: `lg px`)
lg proxy 7890                           # shorthand -> http://127.0.0.1:7890
lg proxy socks5h://127.0.0.1:1080       # HTTP, HTTPS, SOCKS5 and SOCKS5H supported
lg proxy system                         # import OS / environment proxy once
lg proxy test                           # test connectivity to official Antigravity manifest
lg proxy off                            # clear forced proxy (back to default direct mode)

# 4. Toggle background idle auto-update of agy (DEFAULT: enabled)
lg agy auto-update                      # show current policy & last auto-update telemetry
lg agy auto-update off                  # disable background idle auto-update
lg agy auto-update on                   # re-enable background idle auto-update

# 5. Delegate official agy operations (with forced proxy applied automatically)
lg agy login                            # runs `agy acp --login` (--install installs agy first if missing)
lg agy models                           # runs `agy models`
lg agy mcp -- --help                    # forwards to `agy mcp ...` (any subcommand works)
```

- **Default direct mode**: out of the box, Liftgate strips ambient
  `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` variables and does **not** inject
  any OS proxy into `agy`. Only when you configure a proxy via `lg proxy`
  (persisted in `~/.liftgate/settings.json`) or `--agy-proxy` / `AGY_PROXY`
  does Liftgate forcibly inject `HTTP_PROXY`, `HTTPS_PROXY`, and `ALL_PROXY`
  (with loopback `127.0.0.1,localhost,::1` kept in `NO_PROXY`).
- **Safe idle auto-update**: while the gateway is running and
  `agy_auto_update` is enabled (`true` by default), Liftgate periodically
  checks the official Antigravity manifest. When a newer version is available,
  it waits until **zero** HTTP turns or ACP streams are active, drains pooled
  idle sessions, verifies the SHA-512 digest, hot-swaps the `agy` binary
  (rolling back automatically if the new binary fails ACP handshake), and
  resumes serving without dropping configuration.

## Zero-side-effect launch (`lg cx` / `lg cc` / `lg oc` / `lg omp` / `lg pi` / `lg dsh` / `lg cxa` / `lg cd`)

Run Codex CLI, Claude Code, **OpenCode**, **Oh My Pi (`omp`)**, **Pi (`pi`)**, **DeepSeek Harness (`dsh`)**, **Codex App**, or **Claude Desktop**
across Windows, macOS, and Linux without polluting project files,
`~/.claude/settings.json`, `~/.codex/config.toml`,
`~/.config/opencode/opencode.json`, `~/.omp/agent/`, `~/.pi/agent/`, `~/.dsh/`, native desktop profiles, or your caller shell:

```bash
cd /path/to/your/project
liftgate codex                              # interactive Codex CLI with Code Mode (`exec` + `wait`) enabled by default
liftgate codex --code-mode-only             # strict Code Mode (`exec` + `wait` JavaScript orchestration only)
liftgate codex --no-code-mode               # disable Code Mode (`tool_mode = "direct"`) for this session
liftgate claude                             # interactive Claude Code (`CLAUDE_CODE_EXPERIMENTAL_CODE_MODE=1` by default)
liftgate opencode                           # interactive OpenCode TUI (alias: `lg oc`; `@opencode/codemode` active by default)
liftgate opencode --full-code-mode          # enable OpenCode full Code Mode (`OPENCODE_FLAGS=full_codemode`)
liftgate opencode --no-code-mode            # expose all OpenCode MCP & namespace tools directly (virtualized by Liftgate)
liftgate omp                                # interactive Oh My Pi TUI (alias: `lg oh-my-pi`; polyglot `eval` + `tools.commands`)
liftgate omp --full-code-mode               # mount MCP servers directly into `eval` globals (`mcp.evalNamespaces: true`)
liftgate omp --no-code-mode                 # disable `eval` (`PI_PY=0 PI_JS=0`) and run direct tool calls
liftgate pi                                 # interactive Pi TUI (alias: `lg pi-agent`; QuickJS `codemode` enabled via `--tools +codemode`)
liftgate pi --no-code-mode                  # disable Pi `codemode` and run direct tool calls
liftgate dsh                                # DeepSeek Harness `web` profile with PTC TypeScript `run_code` enabled
liftgate dsh headless -p "run cargo test"   # non-interactive DeepSeek Harness `headless` profile
liftgate dsh --no-code-mode                 # keep DeepSeek Harness native tool registry instead of PTC `run_code`
liftgate codex exec "run cargo test"        # native flags & subcommands forward directly
liftgate claude --model gemini-4-hydrogen-low -p "summarize recent commits"
liftgate opencode run "run cargo test"      # non-interactive OpenCode prompt (`lg oc run -c "..."`)
liftgate omp -p "run cargo test"            # non-interactive Oh My Pi print prompt

# Native session browsing, resumption, forking, worktrees & background agents
lg cx resume                                # interactive Codex session picker (`--all` across projects; alias: `lg cx -r`)
lg cx resume --last -m gemini-3.8-pro-high  # continue latest session & switch model (Liftgate flags work in any position)
lg cx fork --last                           # fork most recent Codex session into a new thread
lg cx agents                                # open Codex Agent Command Center (`archive`, `unarchive`, `delete`, `queue` also work)
lg cx review --uncommitted                  # run a non-interactive Codex code review via Liftgate
lg cc -r                                    # interactive Claude session picker (alias: `lg cc resume`; `Ctrl+A` shows all projects)
lg cc -c                                    # continue most recent Claude session (aliases: `lg cc continue`, `lg cc resume --last`)
lg cc fork --last                           # fork most recent Claude session (`--continue --fork-session`)
lg cc -w feat-auth                          # start Claude Code in an isolated git worktree
lg cc --bg "refactor parser"                # background session (`lg cc agents`, `attach`, `logs`, `stop`, `rm` all work)
lg oc -c                                    # continue most recent OpenCode session (aliases: `lg oc continue`, `lg oc resume`)
lg oc -s ses_42                             # continue or create a specific OpenCode session (alias: `lg oc resume ses_42`)
lg oc models                                # list configured providers and live Antigravity models
lg oc session list                          # list project sessions (`delete`, `export`, `import`, `web`, `serve`, `acp`)
lg omp -c                                   # continue most recent Oh My Pi session (aliases: `lg omp continue`, `lg omp resume --last`)
lg omp -r                                   # interactive Oh My Pi session picker (alias: `lg omp resume`; `lg omp resume <ID>`)
lg omp --fork <ID>                          # fork an existing Oh My Pi session into a new branch
lg omp models agy                           # list live Antigravity models (`commit`, `session`, `acp` also work)
lg pi -c                                    # continue most recent Pi session (aliases: `lg pi continue`, `lg pi resume --last`)
lg pi resume <ID>                           # open a specific Pi session (`--session <ID>`; bare `lg pi resume` opens picker)
lg pi --list-models                         # list models registered on Liftgate's ephemeral `agy` provider

# Desktop GUI apps (Windows MSIX/Squirrel/standalone, macOS .app bundles, Linux .deb/Flatpak/AppImage)
lg codex-app                                # alias: `lg cxa` or `lg cx --app` (isolated CODEX_HOME + --user-data-dir)
lg codex-app --ephemeral                    # discard both Codex history and Electron data when the window closes
lg claude-desktop                           # alias: `lg cd` or `lg cc --desktop` (scoped 3P profile, auto-restored on exit)
lg claude-desktop --restart-app             # gracefully restart a running Claude Desktop instance into Liftgate
lg claude-desktop --restore                 # manually replay rollback journals if needed
```

- If the background gateway is not running yet, `liftgate codex`,
  `liftgate claude`, `liftgate opencode`, `liftgate omp`, `liftgate pi`,
  `liftgate dsh`, and the desktop launchers start it automatically.
- **OpenCode (`lg oc` / `lg opencode`)** injects an in-memory
  `OPENCODE_CONFIG_CONTENT` overlay (non-destructively preserving any caller
  `OPENCODE_CONFIG_CONTENT` keys) without touching `./opencode.json` or
  `~/.config/opencode/opencode.json`, and automatically passes `--standalone` on
  OpenCode v2 (`>= 2.0.0`) so a private server reads the session's gateway
  routing instead of attaching to an older background daemon.
- **Oh My Pi (`lg omp` / `lg oh-my-pi`)** writes an ephemeral TypeScript
  provider extension (`pi.registerProvider("agy", ...)`) and YAML overlay under
  `~/.liftgate/ephemeral/` loaded via `PI_CONFIG_FILES` (inheriting any existing
  user/project `extensions`), keeping `~/.omp/agent/{models.yml,config.yml}` and
  `.omp/` 100% untouched and cleaning up both ephemeral files on exit.
- **Pi (`lg pi` / `lg pi-agent`)** writes an ephemeral TypeScript provider
  extension under `~/.liftgate/ephemeral/`, loads it with `-e`, and passes the
  gateway key only as `LIFTGATE_PI_API_KEY` in the child environment, keeping
  `~/.pi/agent/` and `.pi/` untouched.
- **DeepSeek Harness (`lg dsh` / `lg deepseek-harness`)** writes an ephemeral
  Cordis overlay under `~/.liftgate/ephemeral/` and passes it as
  `--patch <overlay.yml>` ahead of the profile's own arguments, with the
  gateway key only in `LIFTGATE_DSH_API_KEY`, keeping `$DSH_HOME` (`~/.dsh/`)
  and `.dsh/` untouched.
- Scoped environment variables and temporary settings/catalog files (under
  `~/.liftgate/ephemeral/`) apply **only** to the spawned child process and are
  deleted immediately when the CLI exits.
- **Codex App (`lg cxa`)** reuses `desktop/sessions/codex-app-default/codex-home` under the Liftgate state directory, keeping threads, archives and workspace history across launches. Each launch regenerates its gateway configuration (merging
  `~/.codex/config.toml` read-only with `cli_auth_credentials_store = "file"`,
  `forced_login_method = "api"`, and a dedicated API-key `auth.json` so ChatGPT
  OAuth tokens never leak, without ever modifying `~/.codex`) and passes
  `--user-data-dir` under `~/.liftgate/desktop/codex-app-isolated` (activating
  MSIX packages on Windows via headless in-container `Invoke-CommandInDesktopPackage`
  so `CODEX_HOME` survives the COM boundary while preserving `HOME` /
  `USERPROFILE` / `APPDATA` for child `git`, `cargo`, and `ssh` shells).
- The dashboard’s **Launcher data** page lists data directories on the gateway host. When opened on the loopback gateway’s own origin, the dashboard also shows recent titles from the Codex CLI and Codex App indexes. Use `lg cxa --history-profile <ID>` to reopen a surviving older home in place. Older homes already deleted on exit cannot be recovered by Liftgate.
- **Claude Desktop (`lg cd` or `lg ccd`)** snapshots existing `Claude` / `Claude-3p` state
  into an atomic rollback journal (`~/.liftgate/desktop-journals/`), activates a
  scoped Third-Party Inference (`deploymentMode: "3p"`) profile pointed at
  `/claude-desktop` (including Windows MSIX `LocalCache` and Linux Flatpak
  paths), watches the GUI process in the background, and surgically restores the
  original `deploymentMode` and profile library when Claude Desktop closes
  while keeping conversations and preferences written to the 3P data directory.
- By default both launch in autonomous mode (`--dangerously-bypass-approvals-and-sandbox`
  for Codex, `--dangerously-skip-permissions` for Claude Code); pass
  `--no-bypass` (or explicit permission/sandbox flags) to keep standard prompts.
- Native subcommands and flags work without needing `--`: local inspection/utility
  commands (`lg cx queue|archive|delete|mcp|plugin|features|-V`, `lg cx resume --help`,
  `lg cc logs|attach|stop|rm|mcp|plugin|purge|-v`, `lg cc agents --json`) run
  directly without booting the gateway, while Liftgate flags (`-m`, `--no-bypass`,
  `--no-code-mode`, `--code-mode-only`, etc.) can appear before or after native
  arguments. Pass `--` (`lg cx -- --help`, `lg cc -- --help`) whenever you want
  verbatim raw argument forwarding.

## Providers (`lg provider`, `-P`)

Every launcher runs on the default provider unless you pick one for that
session with `-P/--provider <id>[@optimized|passthrough]` (and optionally
`--opt <mode>`). Lowercase `-p` always passes through to the harness.

```bash
lg provider                      # providers, readiness, the default (★)
lg provider login openai         # store a key (hidden prompt) and test it
lg cx -P openai                  # this Codex session on OpenAI
lg cc -P anthropic@passthrough   # Claude Code on Anthropic, context verbatim
lg oc --opt passthrough          # default provider, no gateway rewriting
lg provider use anthropic        # default for new sessions
```

SDKs pin a provider with a `/p/<id>` base URL (`http://127.0.0.1:8787/p/openai/v1`).
The full guide — built-in providers, custom endpoints, credentials, routing and
optimization modes — is [Providers](providers.md).

## Context windows

Use `lg cx` or `lg cc` to load the running gateway's context policy. Liftgate
uses warm ACP sessions, single-turn `session/prompt` calls, and client-side
compaction with zero background replay turns:

| Model family | Declared window | Auto-compact threshold |
| --- | --- | --- |
| Gemini | 500,000 | 425,000 |
| Claude | 200,000 | 170,000 |
| GPT-OSS | 128,000 | 110,000 |

Upstream `agy acp` enforces an internal post-turn auto-compaction threshold at
`524,288` tokens (`50%` of the `1,048,576`-token `usage_update` window) on
Gemini sessions; advertising `500,000 / 425,000` leaves safe output headroom so
client `/compact` runs on the warm session before upstream compaction fires.
Codex reads the policy per model from its catalog. Claude Code uses
`modelSettings.autoCompactWindow` (requires v2.1.288 or later); when several
gateway models share a canonical Claude name, the smaller threshold wins.
That can compact sooner than the table. See the official
[Claude context settings](https://code.claude.com/docs/en/model-config#context-window-and-auto-compaction).

Every ACP `session/prompt` has a `176,000`-byte text budget (safely below
Antigravity's `191,579`-byte single-turn truncation boundary). When an active turn or tool
result exceeds that single-turn budget, Liftgate automatically middle-truncates
only the oversized block(s) on clean line boundaries (preserving ~55% of the
beginning and ~45% of the end), atomically saves 100% of the lossless original
payload to `~/.liftgate/spills/`, and cites the exact local file path and
omitted line range in the marker so client agents can read any needed middle
lines on demand—while keeping smaller sibling tool results untouched and
preserving warm `SessionPool` reuse on subsequent turns. Cold replays, compacted
tool catalogs, and oversized `web_fetch` pages follow the same lossless spill
policy, and genuine context-window overflows emit standard
auto-compactable errors (`context_length_exceeded` for Codex and `prompt is too
long: N tokens > M maximum` for Claude Code). Client `/compact` reuses a
matching warm session before retiring it.

## Hybrid MCP Tool Bridge

By default (`--mcp-tool-bridge`, `AGY_MCP_TOOL_BRIDGE=true`, or
`mcp_tool_bridge: true` in `~/.liftgate/settings.json`), Liftgate runs an
authenticated loopback-only (`127.0.0.1`) HTTP MCP server with a per-session
256-bit token and mounts caller tools onto each `agy acp` session within an
Eager-safe budget (`<= 24` MCP slots) so `agy acp`'s 50-tool Eager ceiling never
evicts large coding tools (`exec`, `exec_command`, `Bash`):

- **Single-prompt native suspension**: when the model invokes a bridged client
  tool, Liftgate parks the live `session/prompt` turn on the loopback MCP
  call, immediately streams standard OpenAI `function_call` / `custom_tool_call`
  or Anthropic `tool_use` items to the client, and resumes the parked MCP
  channel as soon as the next HTTP request supplies matching tool results
  (whether via stateful `previous_response_id` or stateless `input` / `messages`
  arrays)—keeping multi-step tool cascades inside one `session/prompt` turn for
  consistent ~93%+ prompt KV cache hits without replica-sharding misses.
- **Adaptive namespace hubs & 0-RTT `search_client_tools`**: small sessions
  (`<= 20` tools and `<= 22 KiB` wire schemas) expose every tool 1:1. When large
  connector packs are attached (e.g. 128+ tools across GitHub, TUI, and
  multi-agent plugins), core coding tools (`exec`, `wait`, `REPL`,
  `exec_command`, `write_stdin`, `Bash`, `Read`, `Edit`, `Write`, `Grep`, `Glob`)
  stay 1:1 while connector families collapse into `mcp_lg_ns__<namespace>` hubs
  paired with `mcp_lg_call_client_tool` and gateway-local
  `mcp_lg_search_client_tools` (resolved in-memory in `< 0.1 ms` with zero
  client round-trips and automatic required-parameter preflight self-healing;
  see [MCP tool virtualization](mcp-tool-virtualization.md)).
- **Seamless XML coexistence & clean unwind**: freeform `Custom` tools (such as
  raw multi-line `apply_patch` diffs) coexist seamlessly on the
  `<agy_tool_call_...>` XML channel in the same session, while mid-session
  `ToolSearch` / connector additions sync into the live in-memory MCP routing
  table without multi-kilobyte XML schema dumps. User `Esc` interrupts,
  new user messages without tool results, mid-session model switches, and
  `/compact` unwind suspended turns non-destructively via `session/cancel` so
  the warm session stays reusable.
- **Live toggle**: pass `--no-mcp-tool-bridge` (`AGY_MCP_TOOL_BRIDGE=false`) at
  startup, press `b` in `lg top`, click **MCP 原生工具挂起桥接** in the Web
  Dashboard, or `POST /api/telemetry/mcp-tool-bridge` to switch between Hybrid
  MCP Suspension and XML-only mode at runtime with zero restart.

## Configure local or global client files (`liftgate config`)

If you prefer running bare `claude`, `codex`, `opencode`, `omp`, `pi`, or `dsh`
directly, let
`liftgate config` (alias `liftgate setup` / `lg cfg`) generate or
non-destructively merge the live model catalog and provider config for you:

```bash
liftgate config                     # write .claude/settings.local.json + .codex + opencode.json + .omp + .pi + .dsh
liftgate config claude --global     # merge into ~/.claude/settings.json
liftgate config codex --global      # merge [model_providers.agy] + catalog into ~/.codex/
liftgate config opencode --global   # merge provider.agy into ~/.config/opencode/opencode.json (alias: `oc`)
liftgate config omp --global        # merge providers.agy + modelRoles into ~/.omp/agent/{models.yml,config.yml}
liftgate config pi --global         # merge providers.agy + defaultProvider into ~/.pi/agent/{models.json,settings.json}
liftgate config dsh --global        # merge llm-pi-ai-liftgate into ~/.dsh/cordis.patch.yml + 0600 ~/.dsh/.credentials.yaml
liftgate config --print             # preview generated config without writing files
liftgate config --uninstall         # remove only Liftgate-managed keys (--global for ~/)
```

Existing unrelated user settings (`mcpServers`, `hooks`, `[mcp_servers.*]`,
`[projects.*]`, custom `env` entries) are preserved, and a one-time
`*.liftgate.bak` backup is created before updating an existing file.

## Source-checkout scripts

`run-gateway` builds `web/dist` when Bun is present and the bundle is missing,
builds `liftgate` with `cargo build --release --locked`, then starts it.

```bash
./run-gateway.sh                  # foreground, Ctrl+C to stop
./run-gateway.sh --daemon         # background; PID and logs in .agy-runtime/
./run-gateway.sh --stop           # stop the background gateway
./run-gateway.sh --listen 127.0.0.1:8787 --default-model gemini-4-carbon-high --api-key local-agy
```

```powershell
.\run-gateway.cmd                 # CMD or PowerShell
.\run-gateway.cmd -Daemon
.\run-gateway.cmd -Stop
```

| Script option | Effect |
| --- | --- |
| `--daemon` · `-Daemon` | run in the background and wait for `/healthz` |
| `--stop` · `-Stop` | stop the background gateway |
| `--skip-build` · `-SkipBuild` | start the existing release binary without building |
| `--rebuild-web` · `-RebuildWeb` | rebuild `web/dist` even when it exists |
| `-h` · `--help` | show script help |

Any other argument goes to `liftgate` unchanged ([flags](#flags-and-environment)).
Check it is up with `curl http://127.0.0.1:8787/healthz`, and list your models
with `curl http://127.0.0.1:8787/v1/models`.

## Codex CLI

Prefer `lg cx` for automatic configuration. For manual setup, **1. export the
model catalog** so `/model` has the correct per-model window and compaction policy:

```bash
mkdir -p ~/.codex
curl -fsS "http://127.0.0.1:8787/v1/codex-models?default_model=gemini-4-carbon-high" -o ~/.codex/agy-models.json
```

```powershell
New-Item -ItemType Directory -Force -Path "$HOME\.codex" | Out-Null
Invoke-WebRequest "http://127.0.0.1:8787/v1/codex-models?default_model=gemini-4-carbon-high" -OutFile "$HOME\.codex\agy-models.json"
```

**2. Add the provider** to `~/.codex/config.toml`:

```toml
model = "gemini-4-carbon-high"
model_provider = "agy"
# Absolute path from step 1; on Windows use forward slashes, e.g. "C:/Users/you/.codex/agy-models.json"
model_catalog_json = "/Users/you/.codex/agy-models.json"
web_search = "live"

[model_providers.agy]
name = "Liftgate"
base_url = "http://127.0.0.1:8787/v1"
wire_api = "responses"
# If the gateway runs with --api-key <key>, uncomment and export AGY_GATEWAY_API_KEY=<key>:
# env_key = "AGY_GATEWAY_API_KEY"
```

**3. Run `codex`.** Behind an HTTP proxy, keep loopback off it first:
`export NO_PROXY="127.0.0.1,localhost,::1"`.

Remove old blanket `model_context_window` / `model_auto_compact_token_limit`
overrides when migrating an existing setup, or rerun `lg config codex --global`
to update the managed keys. The new catalog's `max_context_window` also caps
old global overrides in current Codex versions; older clients may not honor
that cap, so clearing stale overrides is still recommended. Keep the exported
catalog synchronized with the gateway's current mode.

**Code Mode (`exec` + `wait`)**: Liftgate supports Codex Code Mode end-to-end
(preserving the full generated `declare const tools` TypeScript declarations
inside `exec`, spilling large MCP catalogs past the 16 KB `systemPrompt.append`
cap without truncation, streaming `response.custom_tool_call_input.delta` with
`call_id`, handling yielded cells via `wait`, and routing recursive Guardian
security reviews to fast Flash ephemerally). Launch with `lg cx --code-mode`
(hybrid) or `lg cx --code-mode-only` (strict), or pass `-c features.code_mode=true`
(and optional `?tool_mode=code_mode` when exporting `/v1/codex-models`).

## Claude Code

Prefer `lg cc` for model-specific settings. This manual example uses a
conservative 110k auto-compact window for every model. Set the variables for one shell:

```bash
export ANTHROPIC_BASE_URL="http://127.0.0.1:8787"
export ANTHROPIC_AUTH_TOKEN="local-agy"
export ANTHROPIC_MODEL="gemini-4-carbon-high"
export ANTHROPIC_SMALL_FAST_MODEL="gemini-4-hydrogen-low"
export CLAUDE_CODE_AUTO_COMPACT_WINDOW="110000"
export NO_PROXY="127.0.0.1,localhost,::1"
claude
```

```powershell
$env:ANTHROPIC_BASE_URL = "http://127.0.0.1:8787"
$env:ANTHROPIC_AUTH_TOKEN = "local-agy"
$env:ANTHROPIC_MODEL = "gemini-4-carbon-high"
$env:ANTHROPIC_SMALL_FAST_MODEL = "gemini-4-hydrogen-low"
$env:CLAUDE_CODE_AUTO_COMPACT_WINDOW = "110000"
$env:NO_PROXY = "127.0.0.1,localhost,::1"
claude
```

Or keep them in `~/.claude/settings.json` (or a project's
`.claude/settings.local.json`):

```json
{
  "model": "gemini-4-carbon-high",
  "env": {
    "ANTHROPIC_BASE_URL": "http://127.0.0.1:8787",
    "ANTHROPIC_AUTH_TOKEN": "local-agy",
    "ANTHROPIC_MODEL": "gemini-4-carbon-high",
    "ANTHROPIC_SMALL_FAST_MODEL": "gemini-4-hydrogen-low",
    "CLAUDE_CODE_AUTO_COMPACT_WINDOW": "110000",
    "NO_PROXY": "127.0.0.1,localhost,::1"
  }
}
```

Without `--api-key`, any non-empty `ANTHROPIC_AUTH_TOKEN` passes Claude Code's
local check; with `--api-key <key>`, set it to `<key>`.

> **Note on Claude Code Mode (`REPL`)**: Liftgate's `/v1/messages` adapter
> supports `REPL` sandbox schemas, `claude-fable-*` family resolution,
> `container` / `allowed_callers` / `caller` fields, and Auto Mode code-review
> classifiers, and when a turn declares `REPL` its bridge rules make one `REPL`
> script the default for multi-step workspace work (`claude_repl` in the
> dashboard). Upstream Claude Code Mode is experimental and off by default
> (`CLAUDE_CODE_EXPERIMENTAL_CODE_MODE=1`, `v2.1.323+`), runs only in an
> interactive terminal `claude` session with Opus 5.5, Sonnet 5.5, Haiku 5.5 or
> Fable 5.2, and "can't be used through a gateway": with `ANTHROPIC_BASE_URL`
> set, Claude Code starts with "it isn't offered yet through a gateway or proxy"
> ([official docs](https://code.claude.com/docs/en/code-mode)). `lg cc`
> sessions therefore send `Bash`/`Read`/`Edit` and get the Bash-first contract
> (`claude_bash_first`); the `REPL` contract applies once Claude Code offers
> Code Mode through gateways.

## OpenCode

Prefer `lg oc` (`liftgate opencode`) for zero-side-effect automatic setup across
both OpenCode v1.x and OpenCode v2.x (`v2.3+`), or run
`lg config opencode --global` to sync `~/.config/opencode/opencode.json`
(respects `OPENCODE_CONFIG_DIR` and `XDG_CONFIG_HOME`).

For manual setup, add the `agy` provider to `~/.config/opencode/opencode.json`
(or `./opencode.json` in your project):

```json
{
  "$schema": "https://opencode.ai/config.json",
  "model": "agy/gemini-4-carbon-high",
  "small_model": "agy/gemini-4-hydrogen-low",
  "experimental": {
    "full_codemode": true
  },
  "provider": {
    "agy": {
      "npm": "@ai-sdk/anthropic",
      "name": "Antigravity (Liftgate)",
      "options": {
        "baseURL": "http://127.0.0.1:8787/v1",
        "apiKey": "local-agy",
        "timeout": 1800000
      },
      "models": {
        "gemini-4-carbon-high": {
          "name": "Gemini 4 Carbon (High)",
          "tool_call": true,
          "limit": { "context": 500000, "output": 64000 },
          "modalities": { "input": ["text", "image"], "output": ["text"] }
        },
        "gemini-4-hydrogen-low": {
          "name": "Gemini 4 Hydrogen (Low)",
          "tool_call": true,
          "limit": { "context": 500000, "output": 64000 },
          "modalities": { "input": ["text", "image"], "output": ["text"] }
        }
      }
    }
  }
}
```

- **Code Mode (`@opencode/codemode`)**: `lg oc` and `lg config opencode` enable
  OpenCode v2 full Code Mode (`experimental.full_codemode: true` /
  `OPENCODE_FLAGS=full_codemode`, and `OPENCODE_EXPERIMENTAL_CODE_MODE=true` on
  OpenCode v1.x) by default so built-in file/shell/edit tools, `Bun.file` /
  `Bun.write` / `Bun.Glob`, and MCP/namespace tools compose inside `execute`;
  pass `lg oc --mcp-code-mode` to keep built-in file/shell tools direct while
  retaining `execute` for MCP/namespace tools, or `lg oc --no-code-mode` to
  expose all tools directly (virtualized within `<= 24` Eager slots by
  Liftgate's `OpenCodeToolProfile`). OpenCode 1.x has no full Code Mode:
  `OPENCODE_EXPERIMENTAL_CODE_MODE=true` only adds `execute` for MCP tools
  (OpenCode drops it when no MCP server is configured), so built-in tools stay
  direct calls there and `--full-code-mode` has no effect.
- **Calibrated compaction & fast lanes**: `limit.context = 500000` aligns
  OpenCode's default `15%` buffer directly with `425,000` tokens (safely below
  `agy acp`'s `524,288` internal ceiling), while OpenCode's `patch`
  (`{ "patchText": "..." }`) receives 0-RTT Lark V4A preflight self-healing and
  session titles / summaries route to ephemeral Flash sessions.

## Oh My Pi (`omp`)

Prefer `lg omp` (`liftgate omp`, alias `lg oh-my-pi`) for zero-side-effect
automatic setup, or run `lg config omp --global` to sync
`~/.omp/agent/models.yml` + `~/.omp/agent/config.yml` (honoring `OMP_PROFILE` /
`PI_PROFILE`, `PI_CONFIG_DIR`, `PI_CODING_AGENT_DIR`, and `$XDG_DATA_HOME/omp`).
Running `lg config omp` inside a project writes `.omp/liftgate-agy-provider.ts`
and merges `.omp/config.yml` without touching global `~/.omp/agent` files.

For manual global setup, add `providers.agy` to `~/.omp/agent/models.yml` and
point `modelRoles` in `~/.omp/agent/config.yml` at `agy/<model>`:

```yaml
# ~/.omp/agent/models.yml
providers:
  agy:
    baseUrl: http://127.0.0.1:8787/v1
    apiKey: local-agy
    api: openai-responses
    authHeader: true
    compat:
      supportsStore: false
      statefulResponses: false
      supportsDeveloperRole: true
      supportsReasoningEffort: true
      supportsReasoningSummary: true
      supportsToolChoice: true
      streamIdleTimeoutMs: 1800000
    models:
      - id: gemini-4-carbon-high
        name: "Gemini 4 Carbon (High)"
        api: openai-responses
        reasoning: true
        thinking:
          mode: effort
          efforts: [low, medium, high]
          defaultLevel: high
        input: [text, image]
        cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 }
        contextWindow: 500000
        maxTokens: 64000
        preferWebsockets: false
```

```yaml
# ~/.omp/agent/config.yml
inlineToolDescriptors: "off"
modelRoles:
  default: agy/gemini-4-carbon-high
  slow: agy/gemini-4-carbon-high
  plan: agy/gemini-4-carbon-high
  task: agy/gemini-4-carbon-high
  vision: agy/gemini-4-carbon-high
  smol: agy/gemini-4-hydrogen-low
  commit: agy/gemini-4-hydrogen-low
  tiny: agy/gemini-4-hydrogen-low
  memory: agy/gemini-4-hydrogen-low
  widget: agy/gemini-4-hydrogen-low
```

- **Polyglot Code Mode (`eval` + `wait` + `tools.commands`)**: Oh My Pi's
  persistent Python (`py`) and Bun JavaScript (`js`) `eval` kernels stay at Tier
  0 with full `<prelude>` / `<browser>` / `<computer>` / `<dsm>` documentation
  preserved (`64 KiB` budget, backed by `inlineToolDescriptors: "off"` so Gemini
  models keep wire tool descriptions), folding subordinate read/search/shell
  tools (`read`, `bash`, `grep`, `glob`, `lsp`, etc.) into `mcp_lg_eval` via
  dehydrated `<eval_session_tools>` signatures while keeping `edit`, `write`,
  `task`, `ask`, and `wait` top-level.
  Pass `lg omp --full-code-mode` to activate `mcp.evalNamespaces: true` (binding
  MCP servers directly as globals inside `eval`), or `lg omp --no-code-mode` to
  disable `eval` (`PI_PY=0`, `PI_JS=0`) and run all tools directly.
- **Hashline-safe `edit` & MCP virtualization**: Oh My Pi's default `hashline`
  `edit` tool (`[path#TAG]` + `PUT N.=M:` envelopes inside `*** Begin Patch`,
  both JSON `{ input }` and custom Lark grammar) passes through untouched without
  false OpenAI V4A rejections, while `apply_patch` receives 0-RTT V4A healing and
  large `mcp__<server>_<tool>`, `memory`, and `session_state` toolsets fold
  cleanly into `mcp_lg_ns__*` hubs via `OmpToolProfile`.

## Pi (`pi`)

Prefer `lg pi` (`liftgate pi`, alias `lg pi-agent`) for zero-side-effect sessions: Liftgate registers an ephemeral TypeScript extension via `-e <provider.ts>` (`LIFTGATE_PI_API_KEY` in memory), selects `--provider agy --model <model>`, and activates QuickJS Code Mode via `--tools +codemode` unless `--no-code-mode` or custom tool flags are passed.

For persistent setup, run `lg config pi --global` (merges `providers.agy` into `~/.pi/agent/models.json` with `0600` permissions and sets `defaultProvider` / `defaultModel` / `defaultTools: ["+codemode"]` in `~/.pi/agent/settings.json`, honoring `PI_CODING_AGENT_DIR`) or `lg config pi` inside a project (`.pi/settings.json` + `.pi/extensions/liftgate-agy-provider.ts`). For project setup, set `LIFTGATE_PI_API_KEY` to the gateway key (`local-agy` for a keyless gateway) in the environment that launches Pi, then approve the project in Pi. Run `lg config pi --uninstall` in the configured scope to restore displaced settings.

- **QuickJS `codemode` & line-1 `// @options:` preservation**: `PiToolProfile` pins `codemode` at Tier 0, preserves line-1 `// @options: {"max_output_tokens": ..., "timeout_ms": ...}` pragmas when injecting `btoa`/`atob` shims, leaves Pi's `edit` (`edits: [{ oldText, newText }]`) untouched by V4A checks, and folds `@earendil-works/pi-mcp` `mcp__<server>__<tool>` registrations into `ns__*` hubs.

## DeepSeek Harness (`dsh`)

Prefer `lg dsh` (`liftgate dsh`, alias `lg deepseek-harness`) for zero-side-effect sessions: Liftgate parses `@deepseek-ai/dsh`'s two-stage launcher prefix (`--profile`, `--from-default-profile`, `--patch`), defaults to `--profile web` when omitted, and injects an ephemeral Cordis `--patch <overlay.yml>` (`LIFTGATE_DSH_API_KEY` in memory) strictly ahead of inner profile arguments.

Run `lg config dsh --global` to add the Liftgate provider to `$DSH_HOME/cordis.patch.yml` and its credential reference to the owner-only `$DSH_HOME/.credentials.yaml`. In a project, `lg config dsh` generates `.dsh/liftgate.patch.yml`. Set `LIFTGATE_DSH_API_KEY` to the gateway key (`local-agy` for a keyless gateway) in the environment you use to run `dsh --profile web --patch .dsh/liftgate.patch.yml`. Uninstall in the same scope with `lg config dsh --uninstall` (add `--global` for a global installation). The selected DSH profile must include the `llm-pi-ai` adapter. Cordis uses the Liftgate route table while its patch is active and restores the underlying routes when the patch is removed.

- **PTC TypeScript `run_code` & V4A `apply_patch`**: `DshToolProfile` pins `run_code` (`{ code, description }`, `inspect(...values)`) at Tier 0 without rewriting TypeScript syntax, applies 0-RTT V4A preflight validation and auto-repair to `dsh`'s `apply_patch` (`input` field), and groups built-in plugin families (`terminal_*`, `schedule_*`, `team_task_*`, `stagehand_*`, `im_*`, `document_*`, `job_*`, `session_*`, `goals`) plus `mcp__*` servers into semantic `ns__*` hubs.

## Other clients

Point an OpenAI Responses client at `http://127.0.0.1:8787/v1` and an Anthropic
Messages client at `http://127.0.0.1:8787` ([API](api.md)).

## Dashboard

Liftgate serves the observability dashboard directly at `http://127.0.0.1:8787/`
(embedded inside release binaries at compile time, or opened via `liftgate ui`):
in-flight and recent turns with their token counts and cache hit rates, every
tool call with its full input and output (CodeMode scripts highlighted, patches
as diffs, gateway-local 0-RTT replies and preflight rejections included), each
session's tool catalog (how client tools were virtualized onto `lg`, client vs.
wire definitions, and context composition), opt-in full-context captures, the
session pool (idle or MCP-suspended sessions can be closed by hand, and the
Hybrid MCP Tool Bridge and `>=300k` vision offload can be toggled live), the
model catalog, the providers (instances, readiness, sign-in, connectivity tests,
quota, the default provider and the optimization policy), how recent requests
were routed, the background scheduler (quota warming, idle-session cleanup and
auto-update, with next runs and why a run failed) and the last lines of `agy`
stderr. A usage view prices every request
from its model's API price (defaults follow each provider's published standard
price and can be overridden per model) and totals tokens and cost per model, for
today, yesterday, the last 7 or 30 days, any single day, or everything recorded,
with a daily chart in the browser's own time zone, and compares providers. In
`lg top`, `p` cycles the default among ready providers and `O` toggles
`optimized` / `passthrough`. The
dashboard follows the system language (Chinese or English) and can be switched
from the top bar. With `--api-key`, `liftgate ui` passes the key automatically
(or enter it in the dashboard's connection settings). Serve an extra dedicated
UI port with `--ui-listen <addr>` or override assets on disk with `--ui-dir <dir>`.

## Flags and environment

| Flag | Environment | Default |
| --- | --- | --- |
| `--state-dir` | `LIFTGATE_HOME` | `~/.liftgate` |
| `--listen` | `AGY_GATEWAY_LISTEN` | `127.0.0.1:8787` |
| `--ui-listen` | `AGY_UI_LISTEN` | none (served on `--listen`) |
| `--agy-bin` | `AGY_BIN` | found on `PATH` or in standard install paths |
| `--agy-proxy` (`<port\|url>` or `off`) | `AGY_PROXY` | none (direct; or `agy_proxy` in `~/.liftgate/settings.json`) |
| `--agy-auto-update` / `--no-agy-auto-update` | `AGY_AUTO_UPDATE` | `true` (or `agy_auto_update` in `~/.liftgate/settings.json`) |
| `--mcp-tool-bridge` / `--no-mcp-tool-bridge` | `AGY_MCP_TOOL_BRIDGE` | `true` (or `mcp_tool_bridge` in `~/.liftgate/settings.json`; also live-toggleable via `POST /api/telemetry/mcp-tool-bridge`, Web UI & `b` in `lg top`) |
| `--vision-offload` / `--no-vision-offload` | `AGY_VISION_OFFLOAD` | `false` (or `vision_offload` in `~/.liftgate/settings.json`; optional `>=300k` sub-session offload, also live-toggleable in Web UI & `lg top`) |
| `--max-low-cache-records` | `AGY_MAX_LOW_CACHE_RECORDS` | `1000` (`0..=50000`; persisted in `~/.liftgate/cache-telemetry.json`, live-configurable in Web UI) |
| `--low-cache-threshold-pct` | `AGY_LOW_CACHE_THRESHOLD_PCT` | `50` (`0..=100%`; turns below threshold are persisted as low-cache-hit records) |
| `--low-cache-capture-payload` / `--no-low-cache-capture-payload` | `AGY_LOW_CACHE_CAPTURE_PAYLOAD` | `true` (persists full low-cache request payloads under `~/.liftgate/low-cache-payloads/`, live-toggleable in Web UI) |
| `--capture-full-context` / `--no-capture-full-context` | `AGY_CAPTURE_FULL_CONTEXT` | `false` (or `capture_full_context` in `~/.liftgate/settings.json`; writes every turn's full context — message history, reasoning, ACP prompt, output — to `~/.liftgate/context-captures/`, live-toggleable in the Web UI) |
| `--max-context-captures` | `AGY_MAX_CONTEXT_CAPTURES` | `200` (`1..=10000`; oldest captures are deleted first) |
| `--max-context-capture-mib` | `AGY_MAX_CONTEXT_CAPTURE_MIB` | `512` (`16..=65536` MiB disk quota for full-context captures) |
| `--default-model` (used for unknown or generic model names) | `AGY_DEFAULT_MODEL` | `gemini-4-carbon-high` |
| `--acp-mode` (`auto`, `accept-edits`, `default`, `plan`) | `AGY_ACP_MODE` | `auto` |
| `--acp-cwd` | `AGY_ACP_CWD` | an isolated empty directory under the system temp dir |
| `--api-key` (required as `Authorization: Bearer` or `x-api-key`) | `AGY_GATEWAY_API_KEY` | none: no check |
| `--ui-dir` | `AGY_UI_DIR` | embedded `web/dist` bundle |
| `--max-idle-sessions` | | `64` |
| `--max-stored-responses` | | `256` |
| `--turn-timeout-secs` | Overall gateway deadline per turn, in seconds | `1800` |
| `--max-body-bytes` | | 64 MiB |
| `--max-line-bytes` (one ACP JSON-RPC line) | | 96 MiB |
| `--channel-capacity` (per stream) | | `256` |

Logs follow `RUST_LOG` (default `info`). `liftgate --help` prints the same list.

## Troubleshooting

- **Requests hang or go to a proxy** — add `127.0.0.1,localhost,::1` to
  `NO_PROXY`. If `agy` itself needs an outbound proxy to reach Google
  Antigravity, run `lg proxy 7890` (or `lg proxy <url>`).
- **`could not locate agy executable`** — run `lg agy install`, or pass
  `--agy-bin <path>` / set `AGY_BIN`.
- **`401`** — the client's key does not match `--api-key`.
- **Quota exhausted (`Individual quota reached` / `insufficient_quota`)** — your
  Antigravity account or model quota is exhausted (the error includes the reset
  countdown when `agy` reports one); switch models with `/model` or wait for the
  reset window.
- **Logs from a background run** — run `liftgate logs -f` (`~/.liftgate/gateway.log`),
  or check `.agy-runtime/gateway.{out,err}.log` when using `./run-gateway`.
