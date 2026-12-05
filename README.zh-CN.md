<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="packaging/icons/app_icon_dark.svg">
    <img src="packaging/icons/app_icon.svg" width="76" alt="Liftgate icon">
  </picture>
</p>

<h1 align="center">Liftgate</h1>

<p align="center">
  <strong>Lift</strong>&nbsp;+&nbsp;<strong>gate</strong>way · <em>把订阅变成安全的 API，让每个模型在每个 Harness 中以最佳状态运行，并借助全链路追踪持续进化。</em>
</p>

<p align="center">
  <a href="https://github.com/acking-you/liftgate/releases/latest"><img alt="CLI release" src="https://img.shields.io/github/v/release/acking-you/liftgate?color=355ACF&label=CLI"></a>
  <a href="https://github.com/acking-you/liftgate/actions/workflows/syntax-check.yml"><img alt="CI" src="https://github.com/acking-you/liftgate/actions/workflows/syntax-check.yml/badge.svg"></a>
  <a href="https://www.rust-lang.org"><img alt="rust 1.100.0" src="https://img.shields.io/badge/rust-1.100.0-355ACF.svg"></a>
  <a href="#许可证"><img alt="license" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-355ACF.svg"></a>
</p>

<p align="center">
  <a href="README.md">English</a> · <strong>中文</strong>
</p>

> [!WARNING]
> Liftgate 尚未发布 1.0：参数、接口和默认值都可能不经通知而变化。欢迎反馈缺陷和意见。

Liftgate 是运行在本机的网关，位于编码智能体（Harness）与其背后的模型之间。Codex CLI 与 App、Claude Code 与 Desktop、OpenCode、Oh My Pi（`omp`）、Pi（`pi`）、DeepSeek Harness（`dsh`）以及 SDK 代码照常使用 OpenAI Responses 或 Anthropic Messages，Liftgate 把每一轮交给你选择的 Provider 执行。日常通过 `lg`（与 `liftgate` 是同一个程序）使用，它集成了 CLI、终端监控面板和 Web 监控面板。

## 为什么用 Liftgate

1. **订阅变成安全的 API。** Liftgate 像编辑器一样驱动 Antigravity、Codex 或 Grok Build 订阅的官方智能体 CLI（`agy acp`、`codex app-server`、`grok agent stdio`），Harness 看到的就是一个标准 API。订阅凭据始终留在 CLI 内部，CLI 运行在空目录而不是你的项目里，工具调用都在 Harness 中按其自身权限执行，全程不做任何逆向（[为什么是 ACP](docs/architecture.md#why-acp)）。
2. **每个模型在每个 Harness 中都以最佳状态运行。** Liftgate 精简臃肿的系统提示词，把超大工具目录折叠为可检索的命名空间入口，引导各 Harness 的 Code Mode（Codex `exec`、OpenCode `execute`、Oh My Pi `eval`、Pi `codemode`、DeepSeek Harness `run_code`），并在 Harness 执行前修复出错的脚本与补丁。各 Provider 的特殊要求也一并处理，例如 Anthropic 缓存断点、Gemini 思考签名和 `previous_response_id` 历史。`passthrough` 模式原样转发上下文，方便对比（[优化模式](docs/providers.zh-CN.md#优化模式)）。
3. **全链路追踪驱动持续进化。** 每次工具调用都连同输入、输出和错误一起记录；失败的轮次以及含失败工具调用的轮次会保留完整请求；开启完整上下文捕获后，每一轮都按 Harness 原始输入、Liftgate 改写后、Provider 实际收到的三种形态保存。第 2 点的优化正是依据这些记录（尤其是失败记录）打磨的，每次改进又会产生下一轮的记录，形成持续的递归自我改进（RSI）循环（[监控面板](docs/usage.zh-CN.md#监控面板)）。

会话始终留在它开始时的 Provider 上；遇到 `429` 时直接在你请求的模型上返回，不会换个模型或 Provider 重试（[Provider 指南](docs/providers.zh-CN.md)）。

## 实际效果

以下都是真实录制：在一个小型演示仓库中用 `lg` 启动各个 Harness，交给它一个任务，并路由到 Grok 4.7（`-P grok-acp`）。加速播放的片段会在右上角标出倍速。

### 终端里的 `lg`

<p align="center">
  <img src="assets/readme/demo/lg-menu.gif" width="100%" alt="运行 lg 打开快捷控制中心；lg m -i 筛选并选择默认模型，lg provider 列出各 Provider 及其就绪状态，lg st 显示网关健康状态、会话池与 Token 统计。">
</p>

<details>
<summary>更多片段：Codex CLI、Claude Code、OpenCode 与 Oh My Pi 会话，以及 <code>lg top</code></summary>

<table>
  <tr>
    <td width="50%"><img src="assets/readme/demo/lg-cx.gif" width="100%" alt="lg cx -P grok-acp 启动 Codex CLI：Codex 制定计划，用 functools.lru_cache 修改 fib.py 并运行。"><br><sub><b>Codex CLI</b> · <code>lg cx -P grok-acp</code></sub></td>
    <td width="50%"><img src="assets/readme/demo/lg-cc.gif" width="100%" alt="lg cc -P grok-acp 启动 Claude Code：为 fib() 编写 unittest 测试并运行。"><br><sub><b>Claude Code</b> · <code>lg cc -P grok-acp</code></sub></td>
  </tr>
  <tr>
    <td width="50%"><img src="assets/readme/demo/lg-oc.gif" width="100%" alt="lg oc -P grok-acp 启动 OpenCode：为 fib.py 增加命令行参数，并以 15 运行。"><br><sub><b>OpenCode</b> · <code>lg oc -P grok-acp</code></sub></td>
    <td width="50%"><img src="assets/readme/demo/lg-omp.gif" width="100%" alt="lg omp -P grok-acp 启动 Oh My Pi：为 fib() 添加类型标注与文档字符串，并展示 git diff。"><br><sub><b>Oh My Pi</b> · <code>lg omp -P grok-acp</code></sub></td>
  </tr>
</table>

`lg top` 在终端里跟踪同一批流量：进行中与最近的轮次及其缓存命中率、单轮详情和模型目录。

<p align="center">
  <img src="assets/readme/demo/lg-top.gif" width="100%" alt="lg top 列出来自 Codex、Claude Code、OpenCode 与 Oh My Pi 的轮次，显示命中率、Token 与延迟，打开单轮详情，并切换到模型页。">
</p>

</details>

### Web 监控面板：上下文与链路追踪

监控面板（`lg ui`，`http://127.0.0.1:8787/`）展示每个 Harness 发送了什么、Liftgate 改了什么、最终发给 Provider 的又是什么。**总览**实时显示各 Harness 正在执行的轮次，用图表展示缓存命中率与工具调用活动，并可打开任一轮次查看延迟、Token 构成与工具调用。

<p align="center">
  <img src="assets/readme/demo/web-overview.zh-CN.gif" width="100%" alt="总览页：四个 Harness 的执行中轮次、逐轮缓存命中率图与工具脉搏、Harness 筛选，以及单轮详情面板。">
</p>

<details>
<summary>更多片段：完整上下文追踪、工具调用、缓存与用量</summary>

**完整上下文**按三段展示一轮的上下文：Harness 原始输入、Liftgate 的优化、最终发往上游的请求，并给出消息时间线、Token 分布，以及每处改写的差异对比（**lg 改写**）。

<p align="center">
  <img src="assets/readme/demo/web-context.zh-CN.gif" width="100%" alt="一条 Oh My Pi 轮次的完整上下文：三段式流转显示系统提示词从 13.0 KB 精简到 772 B、工具从 11 个减到 7 个；随后依次是时间线、带差异对比的请求结构、lg 改写与模型输出。">
</p>

**工具调用**列出所有 Harness 的每次调用，包括路由（客户端往返或由网关直接应答）、耗时、输入和输出；补丁以差异展示，Code Mode 脚本带语法高亮。

<p align="center">
  <img src="assets/readme/demo/web-tools.zh-CN.gif" width="100%" alt="工具调用页：各 Harness 的统计卡片、I/O 天际线、先后筛选补丁与 CodeMode 的调用流，以及展示补丁差异和 Python eval 脚本输出的详情面板。">
</p>

**缓存与用量**保留低命中轮次及缓存未命中的原因，并按天、模型和 Provider 统计用量与费用。

<p align="center">
  <img src="assets/readme/demo/web-cache-usage.zh-CN.gif" width="100%" alt="缓存页按原因筛选低命中记录，并打开一条查看其路由与上下文构成；用量页展示每日费用、Token 与缓存命中、Token 构成，以及按 Provider 和模型的汇总。">
</p>

</details>

## 支持的客户端

<table>
  <tr>
    <td align="center" width="25%"><a href="docs/usage.zh-CN.md#codex-cli"><img src="assets/readme/openai.svg" width="36" alt=""><br><b>Codex CLI / App</b></a><br><sub>OpenAI Responses</sub></td>
    <td align="center" width="25%"><a href="docs/usage.zh-CN.md#claude-code"><img src="assets/readme/claude.svg" width="36" alt=""><br><b>Claude Code / Desktop</b></a><br><sub>Anthropic Messages</sub></td>
    <td align="center" width="25%"><a href="docs/usage.zh-CN.md#opencode"><img src="assets/readme/opencode.svg" width="36" alt=""><br><b>OpenCode</b></a><br><sub><code>lg oc</code> · Code Mode</sub></td>
    <td align="center" width="25%"><a href="docs/usage.zh-CN.md#oh-my-piomp"><img src="assets/readme/omp.svg" width="36" alt=""><br><b>Oh My Pi</b></a><br><sub><code>lg omp</code> · Code Mode</sub></td>
  </tr>
  <tr>
    <td align="center" width="25%"><a href="docs/usage.zh-CN.md#pipi"><b>Pi</b></a><br><sub><code>lg pi</code> · QuickJS <code>codemode</code></sub></td>
    <td align="center" width="25%"><a href="docs/usage.zh-CN.md#deepseek-harnessdsh"><b>DeepSeek Harness</b></a><br><sub><code>lg dsh</code> · PTC <code>run_code</code></sub></td>
    <td align="center" width="25%"><a href="docs/api.md#openai-responses"><img src="assets/readme/openai.svg" width="36" alt=""><br><b>OpenAI SDK</b></a><br><sub><code>/v1/responses</code></sub></td>
    <td align="center" width="25%"><a href="docs/api.md#anthropic-messages"><img src="assets/readme/anthropic.svg" width="36" alt=""><br><b>Anthropic SDK</b></a><br><sub><code>/v1/messages</code></sub></td>
  </tr>
</table>

其它讲这两种 API 的 Harness 用同样方式接入（[API](docs/api.md)）。

## 支持的上游 Provider

| Provider | Liftgate 如何接入 | 选择方式 |
| --- | --- | --- |
| **Google Antigravity**（默认） | 你的订阅，经官方 `agy acp` | `lg agy login` |
| **Codex** | 你的 ChatGPT 订阅，经官方 `codex app-server` | `-P codex-app-server` |
| **Grok Build** | 你的 Grok 订阅，经官方 `grok agent stdio` | `-P grok-acp` |
| **OpenAI**、**Anthropic**、**Gemini** API | 你的 API 密钥 | `-P openai`、`-P anthropic`、`-P gemini` |
| **任意兼容端点**（vLLM、LM Studio、代理） | 你的端点与密钥 | `lg provider add my-llm --driver openai --endpoint …` |

`-P` 只作用于当前会话，不改任何全局配置；`lg provider use <id>` 设置新会话的默认 Provider（[Provider 指南](docs/providers.zh-CN.md)）。

## 安装与下载

安装脚本会下载预编译的 `lg` 与 `liftgate`（内置 Web 监控面板），并按 `SHA256SUMS` 校验：

**macOS / Linux / FreeBSD**

```bash
curl -fsSL https://raw.githubusercontent.com/acking-you/liftgate/main/scripts/install.sh | sh
```

**Windows (PowerShell)**

```powershell
irm https://raw.githubusercontent.com/acking-you/liftgate/main/scripts/install.ps1 | iex
```

`LIFTGATE_VERSION=v0.3.6` 指定版本，`LIFTGATE_BIN_DIR` 指定安装目录，`LIFTGATE_NO_MODIFY_PATH=1` 不修改 `PATH`。`lg upgrade` 可原地升级。

<details>
<summary>其它 CLI 安装方式（<code>cargo binstall</code>、手动下载、源码编译）</summary>

```bash
# 通过 cargo-binstall 直接拉取预编译二进制
cargo binstall liftgate

# 从本地源码编译安装（Rust 1.100.0；装有 Bun 时自动编译并内嵌 Web 面板）
cargo install --path crates/liftgate --locked
```

也可直接在 [最新 CLI Release](https://github.com/acking-you/liftgate/releases/latest) 下载覆盖 17 个平台目标的预编译压缩包（Linux 静态 `musl` / `glibc`、macOS ARM64/Intel、Windows x64/ARM64/x86、FreeBSD）。

</details>

## 快速开始

```bash
lg agy install                   # 首次：安装官方 Antigravity CLI（SHA-512 校验）
lg agy login                     # 首次：登录 Antigravity
lg proxy 7890                    # 可选：让 agy 走代理（默认直连，lg proxy off 恢复）

lg                               # 快捷控制中心
lg cx                            # 在当前目录启动 Codex CLI（lg cxa：Codex App）
lg cc                            # Claude Code（lg cd：Claude Desktop）
lg oc                            # OpenCode
lg omp                           # Oh My Pi
lg pi                            # Pi（QuickJS codemode）
lg dsh                           # DeepSeek Harness（默认 web Profile + PTC run_code）
lg cx resume                     # 恢复会话（另有 lg cc -r、lg oc -c、lg omp -c、lg pi -c）
```

启动器会在需要时拉起后台网关，会话结束后配置保持原样。其它 Provider 与常用命令：

```bash
lg provider                      # Provider、就绪状态与默认项（★）
lg cc -P grok-acp                # 本次 Claude Code 会话使用你的 Grok 订阅
lg provider login openai         # 隐藏输入保存 API 密钥并测试
lg cx -P openai@passthrough      # Codex 走 OpenAI，上下文原样转发
lg provider use anthropic        # 新会话的默认 Provider；运行中的会话不变

lg top                           # 终端监控面板：轮次、会话、模型、日志
lg ui                            # Web 监控面板
lg st                            # 网关健康、会话池、Token 统计
lg m -i                          # 选择默认的 Antigravity 模型
lg agy                           # agy 版本、登录、代理与空闲自动更新
lg remote 10.0.0.8:8787          # 使用远端网关（lg remote local 切回本地）
lg cfg -g                        # 写入持久的 Harness 配置（--uninstall 移除）
lg upgrade                       # 升级 lg 与 liftgate
lg down                          # 停止后台网关
```

完整命令说明与 SDK 接入见[使用指南](docs/usage.zh-CN.md)。在源码仓库中，`./run-gateway.{sh,cmd}` 会构建并启动网关。

## 工作原理

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/readme/how-it-works-dark.zh-CN.svg">
  <img src="assets/readme/how-it-works-light.zh-CN.svg" width="100%" alt="Codex CLI、Claude Code 与 SDK 以无状态 HTTP 请求访问 Liftgate；Liftgate 负责转换、复用预热会话并流式回传，经 stdio 上的 JSON-RPC 与每会话一个的 agy acp 进程通信，只有 agy 持有访问 Google Antigravity 的凭据。">
</picture>

标准 LLM API 是无状态的：每次请求都携带完整对话。Liftgate 为每个请求选择 Provider（依次是显式路由、会话粘性、默认值），并据此调整上下文。CLI 类 Provider（`agy acp`、`codex app-server`、`grok`）复用热会话、只发送新一轮；HTTP API 则回放其所需的状态，例如响应历史与思考签名。上游事件以 OpenAI 或 Anthropic 事件流式返回。详见[架构](docs/architecture.md)。

## 文档

| | |
| --- | --- |
| **使用** | [使用指南](docs/usage.zh-CN.md) · [Provider](docs/providers.zh-CN.md) · [远端部署](docs/remote.zh-CN.md) · [监控面板](docs/usage.zh-CN.md#监控面板) · [参数](docs/usage.zh-CN.md#参数与环境变量) |
| **参考** | [API](docs/api.md) · [架构](docs/architecture.md) · [全部文档](docs/README.md)（多为英文） |
| **项目** | [更新日志](CHANGELOG.md) · [Rust 规范](docs/2026-11-09-RUST.md) · [AGENTS.md](AGENTS.md) |

## 参与贡献

构建、检查与测试命令、架构约束以及每次改动都要遵循的 Rust 规范见 [AGENTS.md](AGENTS.md)；用户可见的改动请记录到 [CHANGELOG.md](CHANGELOG.md)。

## 许可证

[Apache License 2.0](LICENSE-APACHE) 或 [MIT](LICENSE-MIT) 双协议，任选其一。`assets/readme/` 中的客户端图标来自 Simple Icons（CC0），商标归各自所有者（[说明](assets/readme/NOTICE.txt)）。
