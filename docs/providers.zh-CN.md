# Provider（上游）

Liftgate 最初是把 Google Antigravity 接到标准 API 之后。从 0.3.0 起，同一个网关可以把任意
Harness 路由到**任意 Provider**：Antigravity、OpenAI / Anthropic / Gemini 官方平台 API、本地
CLI Agent（`codex app-server`、`grok`），以及任何兼容 OpenAI、Anthropic 或 Gemini 协议的端点
（vLLM、LM Studio、公司内部代理）。Harness 仍然只和 Liftgate 说 OpenAI Responses 或 Anthropic
Messages；翻译、优化与转发都由 Liftgate 完成。

[English](providers.md)

## 一分钟上手

```bash
lg provider                      # 列出 Provider、就绪状态与默认项（★）
lg provider login openai         # 保存 API Key（隐藏输入）并自动测试连通
lg cx -P openai                  # 只让这一个 Codex 会话走 OpenAI，不改任何全局配置
lg cc -P anthropic@passthrough   # Claude Code 走 Anthropic，并原样透传上下文
lg provider use anthropic        # 设为新会话的默认 Provider
lg provider show anthropic       # 能力、模型列表与 SDK 接入地址
```

监控面板的 **Provider**（`#/providers`）页面可交互式完成全部管理：添加、编辑、启用/停用、删除或恢复默认、保存密钥（只写）、从端点实时模型目录中选择模型、测试连通，以及切换默认 Provider 与优化策略。每一行显示实例的端点、最近使用它的客户端和正在处理的请求；点开即可登录、复制接入方式或查看额度。**路由**（`#/routing`）页面展示最近每个请求去了哪个实例、由哪条规则决定。`lg top` 顶栏显示默认 Provider 与优化模式。

## 添加第二个 Antigravity 登录

![Provider 页面，打开了新建的 agy-2 实例（演示数据）。](assets/provider-instance-flow.png)

1. 打开 **Provider**，点 **添加 Provider**，再选 **Antigravity**。网关分配新 ID（例如 `agy-2`）并打开它的详情面板，默认路由保持不变。
2. 在本机同源面板上点 **打开登录终端**，在官方 CLI 中完成 Google 登录。远程网关、无桌面环境或自定义命令、参数、代理、目录的实例，可直接在网关主机运行页面给出的 `lg provider login agy-2`。
3. 点 **测试** 检查后端连通性。账号身份和凭证由 CLI 管理，连接测试无法证明当前 Google 账号的身份。
4. 用 `lg cx -P agy-2` 为新客户端指定实例，或点 **设为默认**。可通过 `#/providers/agy-2` 直接打开这个实例。它正在处理请求时，列表中会显示「回答中」和请求数。
5. 点 **读取额度** 只查询这个实例。目前官方 AGY 的打印模式额度命令没有隔离目录参数，隔离 AGY 实例会显示不支持。面板不会用默认账号的额度填充这一项。

## 内置 Provider

| Id | 类型 | 上游 | 凭据 |
| --- | --- | --- | --- |
| `agy` | 本地 CLI 会话 | `agy acp`（Google Antigravity） | `lg agy login`（Liftgate 从不读取） |
| `openai` | HTTP API | OpenAI `/v1/responses` | `OPENAI_API_KEY` 或 `lg provider login openai` |
| `anthropic` | HTTP API | Anthropic `/v1/messages` | `ANTHROPIC_API_KEY` 或 `lg provider login anthropic` |
| `gemini` | HTTP API | Gemini `streamGenerateContent` | `GEMINI_API_KEY` / `GOOGLE_API_KEY` 或 `lg provider login gemini` |
| `codex-app-server` | 本地 CLI 会话 | `codex app-server`（stdio JSON-RPC） | Codex CLI 自身登录，或保存的 OpenAI Key |
| `grok-acp` | 本地 CLI 会话 | `grok agent stdio`（ACP） | `grok` CLI 自身登录，或保存/导出的 `XAI_API_KEY` |

**就绪状态。** 每个 Provider 处于 `ready`（就绪）、`missing_credentials`（缺少密钥）或
`disabled`（已停用）。`lg provider`、`lg top` 与面板都会显示；`lg top` 的 `p` 键和面板的
「设为默认」只会选择就绪的 Provider，默认 Provider 不可用时面板会醒目提示。

## 每个请求如何选择 Provider

按以下顺序，先命中者生效：

1. **显式指定**：启动器参数 `-P/--provider <spec>`、`/p/<spec>/…` 形式的 base URL，或
   `x-liftgate-provider` 请求头。
2. **会话粘性**：会话始终留在它开始时的 Provider 上，期间切换默认 Provider 也不受影响。Liftgate
   记录调用方的会话标识（Codex thread id、Claude Code 会话元数据、OpenCode / Oh My Pi 会话头、
   `previous_response_id`，或对不带标识的客户端使用首轮对话指纹），保存在
   `~/.liftgate/session-affinity.json`，7 天未使用自动过期。
3. **默认 Provider**：即 `lg provider use <id>` 设置的当前默认项。

面板的 **路由** 页面会实时画出这一过程：每个客户端、网关和所有实例按最近的请求连线，并标出每个请求命中的规则。任务遥测用 `route` 字段记录这条规则：`path`、`header`、`session_pin` 或 `default`。

![路由页面：客户端、网关与实例按最近的请求连线（演示数据）。](assets/provider-routing.png)

`<spec>` 的写法是 `<provider>`、`<provider>@<mode>` 或 `@<mode>`，mode 为 `optimized` 或
`passthrough`。`@passthrough` 沿用上面的 Provider 选择规则，只改变优化模式。

Liftgate 从不在 Provider 或模型之间静默切换：所选 Provider 返回的 `429` 或配额错误，会以 `429`
原样返回给客户端，并保留它请求的模型。

### 启动器

所有启动器都支持同样的两个参数，只作用于这一次会话：

```bash
lg cx  -P openai                 # Codex CLI
lg cxa -P anthropic              # Codex App
lg cc  -P anthropic@passthrough  # Claude Code
lg cd  -P openai                 # Claude Desktop
lg oc  --provider gemini         # OpenCode
lg omp -P my-vllm --opt passthrough
lg pi  -P codex-app-server       # Pi
lg dsh -P grok-acp               # DeepSeek Harness
```

`-P` 特意使用大写：小写 `-p` 永远属于 Harness 自己（Codex 的 `--profile`、Claude Code、
Oh My Pi 与 Pi 的 `--print`、OpenCode 的 `--prompt`、DeepSeek Harness Profile 参数如
`lg dsh headless -p`）。启动器会拉取该 Provider 的模型目录供 Harness
的模型选择器使用，并把子进程指向 `/p/<spec>`，全局配置保持不变。

### SDK 与其它 Harness

```bash
export OPENAI_BASE_URL=http://127.0.0.1:8787/p/openai/v1      # OpenAI SDK、Codex 类客户端
export ANTHROPIC_BASE_URL=http://127.0.0.1:8787/p/anthropic   # Anthropic SDK、Claude 类客户端
```

入口协议与上游协议相互独立：Claude Code 会话可以跑在 OpenAI 上，Codex 会话也可以跑在 Anthropic
或 Gemini 上。两者一致时（OpenAI Responses → `openai`、Anthropic Messages → `anthropic`），
Liftgate 走同构快路径。

## 管理 Provider

```bash
lg provider list|ls                               # 列表（无子命令时的默认行为）
lg provider show|info <id>                        # 详情与接入示例
lg provider add|set <id> [选项]                    # 注册或修改
lg provider login|key <id> [--env VAR] [--no-test]
lg provider logout <id>                           # 删除保存的密钥
lg provider use|select <id>                       # 设为新会话的默认 Provider
lg provider enable|disable <id>
lg provider test [<id> | --all]
lg provider models [<id>]
lg provider opt [optimized|passthrough] [--prompt-distillation BOOL ...]
lg provider remove|rm <id>                        # 自定义：删除；内置：恢复默认
```

所有子命令都支持 `--json`。

**自定义端点。** 任何兼容 OpenAI Responses、Anthropic Messages 或 Gemini 的服务都可以接入：

```bash
lg provider add my-vllm --driver openai --endpoint http://127.0.0.1:8000/v1 \
  -m qwen3-coder --clear-auth
lg provider add corp --driver anthropic --endpoint https://llm.corp.example \
  -m claude-sonnet-5-5 --api-key-env CORP_LLM_KEY --proxy http://127.0.0.1:7890
```

模型：HTTP Provider 会列出端点实际提供的模型（启动时、修改后及每次 `test` 时自动发现），Harness 的模型选择器因此保持准确。

托管网页搜索和抓取只由所选 Provider 执行；自定义端点需显式启用原生能力。Provider 无法表达的访问限制会报错，网关不会自行联网兜底。

`add` 的常用选项：`--fast-model` / `--title-model`（标题、分类器等辅助请求使用）、`--bin`
（本地 CLI Provider 的可执行文件）、`--proxy <url|端口|direct|inherit>`、
`--opt <optimized|passthrough|inherit>`（该 Provider 的默认优化模式）、`--use`（同时设为默认）。
对自定义端点 Liftgate 采取保守策略：只有官方域名才默认启用托管 Web 搜索与 OpenAI freeform 自定义工具。

**凭据。** 密钥来自请求时读取的环境变量（`--api-key-env VAR` 或 `login --env VAR`），或仅属主
可读写（`0600`）的 `~/.liftgate/credentials.json`（`login`，或 `add --api-key-stdin`）。密钥
从不出现在命令行参数里：`login` 在终端中以隐藏输入提示，在管道中则读取标准输入：

```bash
printf %s "$OPENAI_API_KEY" | lg provider login openai
```

**配置保存在哪里。** Provider 配置、默认 Provider 与优化策略保存在 `~/.liftgate/providers.json`
（未知字段会保留；无法解析的文件只会报错，绝不会被默认值覆盖）。本地网关运行时，所有修改即时热加载。
连接远程网关（`lg remote …`）时，CLI 通过网关 API 读取；`use` 与 `opt` 直接作用于远程网关，
Provider 配置与密钥则需要在网关所在主机上修改。

**套餐额度。** 对订阅制 Provider（`agy`、`codex-app-server`、`grok-acp`），仪表盘「用量与费用」页的
「套餐额度」标签页会显示每个窗口（5 小时、每周、计费周期）还剩多少额度、何时重置，以及积分余额。网关只通过各 CLI
自己的官方接口和登录状态读取：`agy -p /usage --output-format json`（由 CLI 本地回答，不发起模型
调用）、`codex app-server` 的 `account/rateLimits/read`，以及 `grok agent stdio` 的
`_x.ai/billing`。按需查询的结果缓存一分钟。API Key 登录没有套餐额度，不会显示。也可以直接调用
`GET /api/telemetry/quota`（见 [API 参考](api.md)）。

### 后台读取与「后台调度」

即使关闭所有页面，网关也会自行预热符合条件的额度：启动时（或新增实例后）读取一次，之后每 300 秒加 0–30 秒随机延迟读取一次，失败也按同一周期重试。只有使用 CLI 自带命令、默认参数和默认状态目录的实例会被预热，其余实例按需查询。可见的额度面板每 30 秒以及切回标签页时读取共享缓存，不会启动 CLI；手动刷新仍会立即查询，按需查询的实例还会在请求完成或额度窗口重置后重新读取。启动网关前设置 `LIFTGATE_QUOTA_WARMUP=0` 可关闭后台读取。

打开「后台调度」可查看每个任务的下次执行时间、最近结果和最近 128 条事件。额度预热、空闲会话清理和自动升级共用这一个时间轮。

- **任务。** 点开任务可查看计划和最近结果，并修改周期、随机延迟或启停，可只改此任务，也可改整组（单独设置按任务 ID 保留，重启后仍生效）。暂停会阻止之后的执行，已开始的任务会继续完成。时间轮右上角的齿轮可设置每格时长、首层槽数和最多同时执行的任务数。设置保存在 `scheduler.json`，额度结果和事件只在内存中。
- **自动升级。** 默认继承升级设置的周期（通常 30 分钟），再加最多 30 秒随机延迟。可单独设置 300–86400 秒的周期、随机延迟和启停；恢复继承后重新跟随升级设置，时间轮不会启用已关闭的升级目标。首次空闲检查等 45 秒，忙碌重试等 60 秒，二者也加随机延迟。活跃请求、会话、客户端和静默冷却都会推迟升级。倒计时区分首次检查、常规检查和忙碌重试；事件记录暂缓原因和各目标结果。调度次数、忙碌暂缓次数和实际升级的目标数自网关启动起分别统计，因为一次检查可能升级多个目标，也可能一个都没有。
- **时间轮。** 3D 视图把每一层画成一排槽位，最细的 L1 在最前面，更深的层依次靠后；槽号从 0 开始，强调色的格子是各层的当前槽。任务以柱体立在所在的槽上，每个任务一块。选中任务后会显示它入轮以来从后排逐层下移到前排经过的槽。「最近活动」默认只列执行结果，切到「全部」可看到时间轮自身的移动，点击一条即可在时间轮上回放。下移只是换到更细的槽，不会执行任务，回放也不会。

## 优化模式

Liftgate 在转发前会改写 Harness 的流量。优化策略包含五个开关：

| 开关 | optimized 下 | 作用 |
| --- | --- | --- |
| 提示词蒸馏 | 开 | 把 15–45 KB 的 Harness 内置提示词替换为紧凑契约，保留项目规则、环境与运行时信号 |
| 工具虚拟化 | 开 | 工具目录超出 Provider 预算时折叠为命名空间入口，并由网关本地（0-RTT）完成搜索 |
| Code Mode 增强 | 开 | 修复 Code Mode 脚本（模板字符串、V4A 补丁）并引导批量编排 |
| 清理计费噪声 | 开 | 去掉计费头与终端控制字符 |
| 大输出落盘 | 按 Provider | 超长工具输出写入 `~/.liftgate/spills/`，上下文保留首尾；仅对有单轮上限的 Provider（`agy`）自动启用 |

`passthrough` 关闭所有改写，原样转发 Harness 上下文但照常记录遥测，方便对比 Harness 原始行为与
优化后的效果。其它组合显示为 `custom`。

全局策略可通过 `lg provider opt …`、监控面板或 `lg top` 的 `O` 键设置；每个 Provider 可以有自己的
默认值（`add --opt`）；单个会话还可以覆盖两者（`--opt`、`/p/<id>@<mode>` 或
`x-liftgate-optimization` 请求头）。修改从不影响已在运行的会话。

## 两类 Provider 的内部差异

| | 有状态会话（`agy`、`codex-app-server`、`grok-acp`） | HTTP API（`openai`、`anthropic`、`gemini`、自定义） |
| --- | --- | --- |
| 进程 | 每个会话一个受监管子进程（进程组 / Job Object），运行在隔离的空目录中 | 无子进程；HTTP 走纯 Rust HTTP/1.1，HTTPS 由 `curl` 从标准输入读取配置（含密钥） |
| 复用 | 热会话池，只发送新一轮 | 从 `~/.liftgate/continuations.json` 恢复 `previous_response_id` 历史 |
| 工具 | `agy`/`grok`：本地回环 MCP（`mcp_lg_*`）；`codex`：动态工具 | 原生 API 工具，无前缀 |
| 网关本地工具 | 工具目录搜索与 Spill 读取 无需模型往返 | 同上，以 0-RTT 续接步骤在同一条客户端流中自动完成 |
| 缓存 | 会话 KV | 隐式前缀缓存；Anthropic `cache_control` 断点自动对齐 |
| 推理回放 | 会话内 | 工具续接时回放 Gemini thought signature 与 Anthropic 签名思考块 |

每个请求都会记录三段式摘要——Harness 原始输入、网关优化、最终上游载荷——在面板的完整上下文中展示；
用量与费用也会按 Provider 拆分统计。

## 常见问题

| 现象 | 处理 |
| --- | --- |
| `401` / `missing_api_key` | 运行 `lg provider login <id>`，或在 `lg start` 前导出 `lg provider show <id>` 中显示的环境变量 |
| `provider_disabled` | `lg provider enable <id>` |
| `lg cc -p …` 被当成 Provider | 已不会：`-p` 原样传给 Harness；Provider 请用 `-P` |
| 新会话仍在用旧 Provider | 运行中的会话会保持粘性，这是预期行为；开启新会话即可 |
| `providers.json is not valid provider state` | 修正 JSON，或把文件移走以恢复默认 |
| 本地 CLI Provider 启动失败 | `lg provider test <id>` 会检查可执行文件；用 `lg provider add <id> --bin <路径>` 指定 |
