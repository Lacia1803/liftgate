<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="packaging/icons/app_icon_dark.svg">
    <img src="packaging/icons/app_icon.svg" width="76" alt="Liftgate icon">
  </picture>
</p>

<h1 align="center">Liftgate</h1>

<p align="center">
  <strong>Lift</strong>&nbsp;+&nbsp;<strong>gate</strong>way · <em>Turn subscriptions into a safe API, run every model at its best in every harness, and keep improving from full traces.</em>
</p>

<p align="center">
  <a href="https://github.com/acking-you/liftgate/releases/latest"><img alt="CLI release" src="https://img.shields.io/github/v/release/acking-you/liftgate?color=355ACF&label=CLI"></a>
  <a href="https://github.com/acking-you/liftgate/actions/workflows/syntax-check.yml"><img alt="CI" src="https://github.com/acking-you/liftgate/actions/workflows/syntax-check.yml/badge.svg"></a>
  <a href="https://www.rust-lang.org"><img alt="rust 1.100.0" src="https://img.shields.io/badge/rust-1.100.0-355ACF.svg"></a>
  <a href="#license"><img alt="license" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-355ACF.svg"></a>
</p>

<p align="center">
  <strong>English</strong> · <a href="README.zh-CN.md">中文</a>
</p>

> [!WARNING]
> Liftgate is pre-1.0: flags, endpoints and defaults can change without
> notice. Bug reports and feedback are welcome.

Liftgate is a local gateway between coding agents (harnesses) and the models
behind them. Codex CLI and App, Claude Code and Desktop, OpenCode, Oh My Pi
(`omp`), Pi (`pi`), DeepSeek Harness (`dsh`) and SDK code keep speaking OpenAI
Responses or Anthropic Messages, and Liftgate runs each turn on the provider
you choose. You drive it with `lg`
(the same program as `liftgate`), which bundles a CLI, a terminal dashboard
and a web dashboard.

## Why Liftgate

1. **Your subscription becomes a safe API.** Liftgate drives the official
   agent CLI of your Antigravity, Codex or Grok Build plan the way an editor
   does (`agy acp`, `codex app-server`, `grok agent stdio`), and your harness
   sees a standard API. The plan's credentials stay inside the CLI, the CLI
   runs in an empty directory instead of your project, and tool calls run in
   your harness under its own permissions. Nothing is reverse-engineered
   ([why ACP](docs/architecture.md#why-acp)).
2. **Every model at its best in every harness.** Liftgate distills bulky
   system prompts, folds oversized tool catalogs into searchable namespace
   hubs, steers each harness's Code Mode (Codex `exec`, OpenCode `execute`,
   Oh My Pi `eval`, Pi `codemode`, DeepSeek Harness `run_code`) and repairs
   broken scripts and patches before the harness
   runs them. It also handles each provider's specifics, such as Anthropic
   cache breakpoints, Gemini thought signatures and `previous_response_id`
   history. `passthrough` mode forwards the context verbatim so you can
   compare ([optimization modes](docs/providers.md#optimization-modes)).
3. **Full traces keep it improving.** Every tool call is recorded with its
   input, output and errors, failed turns and turns with a failed tool call
   keep their full request, and full-context capture can save every turn as
   the harness sent it, as Liftgate rewrote it and as the provider received
   it. These records, the failures above all, are what point 2 is refined
   from, and each refinement produces the records for the next: a continuous
   recursive self-improvement (RSI) loop ([dashboard](docs/usage.md#dashboard)).

Sessions stay on the provider they started on, and a `429` comes back on the
model you asked for instead of being retried on another model or provider
([providers](docs/providers.md)).

## See it in action

Real recordings: each harness was started with `lg` in a small demo
repository, given one task and routed to Grok 4.7 (`-P grok-acp`). Sped-up
stretches carry a speed badge in the top-right corner.

### `lg` in the terminal

<p align="center">
  <img src="assets/readme/demo/lg-menu.gif" width="100%" alt="Running lg opens the command center menu; lg m -i filters and picks the default model, lg provider lists providers and their readiness, and lg st shows gateway health, the session pool and token metrics.">
</p>

<details>
<summary>More clips: Codex CLI, Claude Code, OpenCode and Oh My Pi sessions, and <code>lg top</code></summary>

<table>
  <tr>
    <td width="50%"><img src="assets/readme/demo/lg-cx.gif" width="100%" alt="lg cx -P grok-acp starts Codex CLI; Codex plans, edits fib.py with functools.lru_cache and runs it."><br><sub><b>Codex CLI</b> · <code>lg cx -P grok-acp</code></sub></td>
    <td width="50%"><img src="assets/readme/demo/lg-cc.gif" width="100%" alt="lg cc -P grok-acp starts Claude Code, which writes unittest tests for fib() and runs them."><br><sub><b>Claude Code</b> · <code>lg cc -P grok-acp</code></sub></td>
  </tr>
  <tr>
    <td width="50%"><img src="assets/readme/demo/lg-oc.gif" width="100%" alt="lg oc -P grok-acp starts OpenCode, which adds a command-line argument to fib.py and runs it with 15."><br><sub><b>OpenCode</b> · <code>lg oc -P grok-acp</code></sub></td>
    <td width="50%"><img src="assets/readme/demo/lg-omp.gif" width="100%" alt="lg omp -P grok-acp starts Oh My Pi, which adds type hints and a docstring to fib() and shows git diff."><br><sub><b>Oh My Pi</b> · <code>lg omp -P grok-acp</code></sub></td>
  </tr>
</table>

`lg top` follows the same traffic in the terminal: running and recent turns
with their cache hit rate, a per-turn inspector and the model catalog.

<p align="center">
  <img src="assets/readme/demo/lg-top.gif" width="100%" alt="lg top lists turns from Codex, Claude Code, OpenCode and Oh My Pi with hit rate, tokens and latency, opens a turn inspector, and switches to the models tab.">
</p>

</details>

### Web dashboard: context and traces

The dashboard (`lg ui`, `http://127.0.0.1:8787/`) shows what each harness
sent, what Liftgate changed and what reached the provider. **Overview**
streams turns from every harness as they run, charts cache hit rate and tool
activity, and opens any turn's latency, token mix and tool calls.

<p align="center">
  <img src="assets/readme/demo/web-overview.gif" width="100%" alt="The Overview view shows running turns from four harnesses, the per-turn cache hit-rate chart and tool pulse, harness filter chips, and a turn detail sheet.">
</p>

<details>
<summary>More clips: Full context trace, Tool calls, Cache and usage</summary>

**Full context** traces a turn through three stages: the raw harness input,
Liftgate's optimization and the final upstream request. It shows the message
timeline, where the tokens go, and a diff of every rewrite (**lg rewrites**).

<p align="center">
  <img src="assets/readme/demo/web-context.gif" width="100%" alt="A captured Oh My Pi turn: the three-stage pipeline shows the system prompt shrinking from 13.0 KB to 772 B and the tools from 11 to 7; the timeline, request structure with diff, lg rewrites and model output tabs follow.">
</p>

**Tool calls** lists every call from every harness with its route (client
round trip or answered by the gateway), duration, input and output. Patches
render as diffs and Code Mode scripts with syntax highlighting.

<p align="center">
  <img src="assets/readme/demo/web-tools.gif" width="100%" alt="The Tool calls view: per-harness scorecards, the I/O skyline, the call stream filtered to patches and then CodeMode, and an inspector showing a patch diff and a Python eval script with its output.">
</p>

**Cache and usage** keeps low-hit turns with the reason the cache missed and
breaks usage and cost down by day, model and provider.

<p align="center">
  <img src="assets/readme/demo/web-cache-usage.gif" width="100%" alt="The Cache view filters low-hit records by cause and opens one with its routing and context composition; the Usage view shows daily cost, tokens and cache hits, the token mix, and per-provider and per-model totals.">
</p>

</details>

## Works with

<table>
  <tr>
    <td align="center" width="25%"><a href="docs/usage.md#codex-cli"><img src="assets/readme/openai.svg" width="36" alt=""><br><b>Codex CLI &amp; App</b></a><br><sub>OpenAI Responses</sub></td>
    <td align="center" width="25%"><a href="docs/usage.md#claude-code"><img src="assets/readme/claude.svg" width="36" alt=""><br><b>Claude Code &amp; Desktop</b></a><br><sub>Anthropic Messages</sub></td>
    <td align="center" width="25%"><a href="docs/usage.md#opencode"><img src="assets/readme/opencode.svg" width="36" alt=""><br><b>OpenCode</b></a><br><sub><code>lg oc</code> · Code Mode</sub></td>
    <td align="center" width="25%"><a href="docs/usage.md#oh-my-pi-omp"><img src="assets/readme/omp.svg" width="36" alt=""><br><b>Oh My Pi</b></a><br><sub><code>lg omp</code> · Code Mode</sub></td>
  </tr>
  <tr>
    <td align="center" width="25%"><a href="docs/usage.md#pi-pi"><b>Pi</b></a><br><sub><code>lg pi</code> · QuickJS <code>codemode</code></sub></td>
    <td align="center" width="25%"><a href="docs/usage.md#deepseek-harness-dsh"><b>DeepSeek Harness</b></a><br><sub><code>lg dsh</code> · PTC <code>run_code</code></sub></td>
    <td align="center" width="25%"><a href="docs/api.md#openai-responses"><img src="assets/readme/openai.svg" width="36" alt=""><br><b>OpenAI SDKs</b></a><br><sub><code>/v1/responses</code></sub></td>
    <td align="center" width="25%"><a href="docs/api.md#anthropic-messages"><img src="assets/readme/anthropic.svg" width="36" alt=""><br><b>Anthropic SDKs</b></a><br><sub><code>/v1/messages</code></sub></td>
  </tr>
</table>

Any other harness that speaks either API connects the same way
([API](docs/api.md)).

## Runs on

| Provider | How Liftgate reaches it | Pick it with |
| --- | --- | --- |
| **Google Antigravity** (default) | your plan, through the official `agy acp` | `lg agy login` |
| **Codex** | your ChatGPT plan, through the official `codex app-server` | `-P codex-app-server` |
| **Grok Build** | your Grok plan, through the official `grok agent stdio` | `-P grok-acp` |
| **OpenAI**, **Anthropic**, **Gemini** APIs | your API key | `-P openai`, `-P anthropic`, `-P gemini` |
| **Anything compatible** (vLLM, LM Studio, proxies) | your endpoint and key | `lg provider add my-llm --driver openai --endpoint …` |

`-P` applies to one session and changes nothing global; `lg provider use <id>`
sets the default for new sessions ([providers guide](docs/providers.md)).

## Install

The install scripts download prebuilt `lg` and `liftgate` binaries (web
dashboard included) and verify them against `SHA256SUMS`:

**macOS / Linux / FreeBSD**

```bash
curl -fsSL https://raw.githubusercontent.com/acking-you/liftgate/main/scripts/install.sh | sh
```

**Windows (PowerShell)**

```powershell
irm https://raw.githubusercontent.com/acking-you/liftgate/main/scripts/install.ps1 | iex
```

`LIFTGATE_VERSION=v0.3.6` pins a tag, `LIFTGATE_BIN_DIR` sets the install
directory and `LIFTGATE_NO_MODIFY_PATH=1` leaves `PATH` alone. `lg upgrade`
updates in place.

<details>
<summary>Other CLI install methods (<code>cargo binstall</code>, GitHub Releases, source build)</summary>

```bash
# Prebuilt archive via cargo-binstall
cargo binstall liftgate

# Build from a local checkout (Rust 1.100.0; embeds Web UI automatically when Bun is installed)
cargo install --path crates/liftgate --locked
```

Prebuilt 17-target archives (static `musl` Linux, `glibc` Linux, macOS
ARM64/Intel, Windows x64/ARM64/x86, FreeBSD) are also available directly on the
[latest CLI release](https://github.com/acking-you/liftgate/releases/latest).

</details>

## Quick start

```bash
lg agy install                   # once: the official Antigravity CLI, SHA-512 verified
lg agy login                     # once: sign in to Antigravity
lg proxy 7890                    # optional: route agy through a proxy (lg proxy off: direct, the default)

lg                               # command center
lg cx                            # Codex CLI in this directory (lg cxa: Codex App)
lg cc                            # Claude Code (lg cd: Claude Desktop)
lg oc                            # OpenCode
lg omp                           # Oh My Pi
lg pi                            # Pi (QuickJS codemode)
lg dsh                           # DeepSeek Harness (web profile + PTC run_code)
lg cx resume                     # resume a session (also lg cc -r, lg oc -c, lg omp -c, lg pi -c)
```

Launchers start the background gateway if needed and leave your configs as
they were when the session ends. Other providers and everyday commands:

```bash
lg provider                      # providers, readiness and the default (★)
lg cc -P grok-acp                # this Claude Code session on your Grok plan
lg provider login openai         # store an API key (hidden prompt) and test it
lg cx -P openai@passthrough      # Codex on OpenAI, context forwarded verbatim
lg provider use anthropic        # default for new sessions; running ones stay put

lg top                           # terminal dashboard: turns, sessions, models, logs
lg ui                            # web dashboard
lg st                            # gateway health, session pool, token totals
lg m -i                          # pick the default Antigravity model
lg agy                           # agy version, sign-in, proxy, idle auto-update
lg remote 10.0.0.8:8787          # use a remote gateway (lg remote local to undo)
lg cfg -g                        # write persistent harness configs (--uninstall removes them)
lg upgrade                       # update lg and liftgate
lg down                          # stop the background gateway
```

Full command reference and SDK examples: [usage guide](docs/usage.md). In a
source checkout, `./run-gateway.{sh,cmd}` builds and starts the gateway.

## How it works

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/readme/how-it-works-dark.svg">
  <img src="assets/readme/how-it-works-light.svg" width="100%" alt="Codex CLI, Claude Code and SDKs send stateless HTTP requests to Liftgate, which translates them, reuses a warm session, and streams events back; it talks JSON-RPC over stdio to one agy acp process per session, and only agy holds the credentials for Google Antigravity.">
</picture>

Standard LLM APIs are stateless: every request carries the whole
conversation. Liftgate picks the provider for each request (explicit route,
then session pin, then default) and adapts the context to it. On a CLI
provider (`agy acp`, `codex app-server`, `grok`) it reuses a warm session and
sends only the new turn; on an HTTP API it replays the state the API needs,
such as response history and thought signatures. Upstream events stream back
as OpenAI or Anthropic events. See [architecture](docs/architecture.md).

## Documentation

| | |
| --- | --- |
| **Use** | [Usage guide](docs/usage.md) · [Providers](docs/providers.md) · [Remote gateway](docs/remote.md) · [Dashboard](docs/usage.md#dashboard) · [Flags](docs/usage.md#flags-and-environment) |
| **Reference** | [API](docs/api.md) · [Architecture](docs/architecture.md) · [All pages](docs/README.md) |
| **Project** | [Changelog](CHANGELOG.md) · [Rust standard](docs/2026-11-09-RUST.md) · [AGENTS.md](AGENTS.md) |

## Contributing

[AGENTS.md](AGENTS.md) has the build, lint and test commands, the architecture
rules and the Rust standard every change follows. Note user-visible changes in
[CHANGELOG.md](CHANGELOG.md).

## License

Either [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your
option. The client marks in `assets/readme/` come from Simple Icons (CC0) and
belong to their owners ([notice](assets/readme/NOTICE.txt)).
