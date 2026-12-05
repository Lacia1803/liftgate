<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="../packaging/icons/app_icon_dark.svg">
    <img src="../packaging/icons/app_icon.svg" width="64" alt="Liftgate icon">
  </picture>
</p>

<h1 align="center">Liftgate docs</h1>

Each page covers one topic: what it does, its limits and the rules a change
must keep. Start with the [usage guide](usage.md); contributor rules are in
[AGENTS.md](../AGENTS.md).

## Use

| Page | Covers |
| --- | --- |
| [Usage guide](usage.md) · [中文](usage.zh-CN.md) | running the gateway, launchers, per-harness setup (Codex CLI, Claude Code, OpenCode, Oh My Pi, Pi, DeepSeek Harness), dashboard, flags, troubleshooting |
| [Providers](providers.md) · [中文](providers.zh-CN.md) | running any harness on Antigravity, OpenAI, Anthropic, Gemini, Codex app-server, Grok or a compatible endpoint: routing, `lg provider`, credentials, optimization modes |
| [Remote gateway](remote.md) · [中文](remote.zh-CN.md) | running Liftgate on a remote server and connecting local `cx`, `omp`, `pi`, `dsh`, `cc`, and `oc` via `lg remote` or copy-paste manual configs |
| [API](api.md) | routes, provider selection (`/p/<spec>`, headers), authentication, OpenAI Responses and Anthropic Messages support, models |

## Design

| Page | Covers |
| --- | --- |
| [Architecture](architecture.md) | why ACP, provider routing, the request path for stateful sessions and HTTP APIs, session reuse, model routing, process supervision, workspace layout |
| [MCP tool virtualization](mcp-tool-virtualization.md) | `agy acp` Eager tool budget adaptation, namespace action hubs, 0-RTT gateway-local `search_client_tools`, preflight self-healing |
| [`agy acp` 1.5.18 verification & elastic I/O plan](agy-acp-optimization-plan.md) | empirical `agy acp 1.5.18` protocol benchmarks, budget recalibration, and Bash-first / orchestrator-first read-write design |
| [Timing wheel and background jobs (中文)](timing-wheel-design.md) | the layered timing wheel behind quota warming, idle-session cleanup and auto-update: ownership, the call chain from scheduling to execution, timing precision, failure cases, adding a job |
| [Timing wheel benchmarks (中文)](timing-wheel-benchmarks.md) | scheduler dispatch, churn and heap usage, and how to measure them again |
| [Harness readability evolution (中文)](harness-readability-evolution.zh-CN.md) | stage-by-stage system prompt & wire protocol evolution across Codex CLI, Stage-2 comparisons (`Antigravity`, `omp`), Claude Code, Code Mode `~0-RTT` `update_plan`, and gateway streaming/hash optimizations (with animated GIFs) |

## Project

| Page | Covers |
| --- | --- |
| [Rust engineering standard](2026-11-09-RUST.md) | the rules every Rust change follows |
| [Changelog](../CHANGELOG.md) | notable changes per release |
