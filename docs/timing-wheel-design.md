# 时间轮与后台调度

网关的后台任务（额度预热、空闲会话清理、自动升级）共用一个分层时间轮。本文说明各层的职责、引用计数如何决定执行时机，并用一个 1,392 秒的例子走完从入轮到执行的整条调用链。性能数据见[性能与内存](timing-wheel-benchmarks.md)。

## 分层

| 层 | 源码 | 负责 | 不负责 |
|---|---|---|---|
| TimerIndex | [index.rs](../crates/liftgate-timing-wheel/src/index.rs) | 层、桶、游标；数字 ID 按绝对刻度挂入桶链表 | 对象、时钟、线程 |
| ReferenceWheel | [lib.rs](../crates/liftgate-timing-wheel/src/lib.rs) | 每次入轮持有一份 `Arc<T>`，到期时交还；入轮凭据 Ticket | 回调、重试、周期 |
| TimingWheel | 同上 | 单次闭包：最后一份引用释放时执行 | 周期 |
| Scheduler | [liftgate-scheduler](../crates/liftgate-scheduler/src/lib.rs) | 周期策略、随机延迟、FIFO 队列、并发名额、执行令牌、事件历史 | 业务逻辑、异步运行时 |
| Runner | [liftgate-task-runner](../crates/liftgate-task-runner/src/lib.rs) | 按任务组注册闭包，在 Tokio 上执行并回收结果 | 何时执行 |
| 网关绑定 | [scheduler.rs](../crates/liftgate-server/src/scheduler.rs) | 单调时钟、`scheduler.json`、任务清单、额度/清理/升级的实现 | 时间轮算法 |

下层不知道上层的存在：TimerIndex 只认识数字，ReferenceWheel 不知道对象会不会触发回调，Scheduler 不知道任务做什么。

## 所有权决定执行时机

设计沿用 [netpoll-cpp](https://github.com/acking-you/netpoll-cpp/blob/master/netpoll/net/inner/timing_wheel.h) 的共享所有权：桶持有对象的强引用，**同一对象可以多次入轮，最后一份引用释放的时刻就是到期时刻**。netpoll-cpp 跨层时用中间回调[逐层转投](https://github.com/acking-you/netpoll-cpp/blob/master/netpoll/net/inner/timing_wheel.cc)；这里跨层只移动 TimerIndex 里的数字索引，引用始终原地不动，直到最终到期才释放一次。

### 单次闭包：TimingWheel

```rust
use liftgate_timing_wheel::TimingWheel;

let mut wheel = TimingWheel::new(64, 0).unwrap();
let handle = wheel.after(1392, || println!("到期")).unwrap();
wheel.advance_to(1000);
assert!(wheel.renew(600, &handle)); // 再入轮一次，到期于 1600
wheel.advance_to(1392);             // 第一份引用释放，闭包不执行
assert!(handle.upgrade().is_some());
wheel.advance_to(1600);             // 最后一份引用释放，闭包执行一次
assert!(handle.upgrade().is_none());
```

- `after` 返回 `Weak<Timer>`。持有 Weak 不影响执行；把它升级成强引用并一直持有，会推迟闭包到释放为止。
- `renew` 增加一次入轮，旧的仍有效，所以只能延长、不能缩短。
- `cancel` 立刻取走闭包；已入轮的空引用照常在原期限退出。
- 轮被销毁后，即使外部之后才释放引用，闭包也不会执行。句柄只对创建它的轮有效。
- 闭包在最后释放引用的线程上同步执行，应保持简短、不 panic。

已有业务 `Arc` 时直接用 `ReferenceWheel::insert(delay, &entry)`，首次入轮和续期是同一个调用；到期时轮只释放引用，业务对象自己的 `Drop` 照常执行。

### 周期任务：Scheduler

每个注册任务持有一个长期存在的 `Arc<Task>`。每次排期调用 `insert_at(tick, occurrence, &task)`：克隆这个 `Arc` 入轮，并在桶里附带一条本次入轮的记录 `Occurrence`。续期因此不分配内存。

1. 到期时 ReferenceWheel 交出 `Step::Expire { tag, entry }`。Scheduler 把引用放进这条记录，再把记录移出调度器锁。
2. `Scheduler::advance` 解锁后丢弃这批记录。`Occurrence::drop` 通过 `Weak` 找到调度器，重新加锁调用 `expire`。用 Weak 避免任务与调度器互相保活；锁外析构避免重入死锁。
3. `expire` 核对记录的令牌，作废的记录直接忽略。任务已在排队或执行时记为 skipped（合并），否则加入 FIFO 队列；两种情况都以当前时间安排下一次。长时间休眠后不会逐个补跑错过的周期。
4. 被取消或替换、尚未到期的记录从未收到引用，丢弃时什么也不做。

## 从网关启动到回调执行

1. [serve](../crates/liftgate-core/src/serve.rs) 启动 `scheduler::run`。它加载 `scheduler.json`，创建 Scheduler，并用 `Runner::register` 给三个任务组绑定闭包。
2. 每 5 秒，`specs` 根据 provider 配置生成任务清单，`reconcile` 与已注册任务比对：名称、组、`revision`（启动参数摘要）和首次延迟都不变的任务保留原排期。核对本身不会触发额度读取或升级。
3. 循环在下一个刻度、下一次核对、任务完成或设置变更时醒来，调用 `Runner::advance_to` → `Scheduler::advance`：先推进时钟，再按并发名额派发。
4. worker 完成后 `Runner::next` 交回 `(Run, Completion)`，`Scheduler::finish` 核对执行令牌、归还名额、记录结果。
5. 调度台保存设置时，[客户端](../web/src/lib/api.ts) POST 到 `/api/telemetry/scheduler`。[路由](../crates/liftgate-server/src/routes/telemetry_api.rs)鉴权后调用 `Service::edit`：校验、写盘都成功才 `configure` 并唤醒循环。

## 用 1,392 秒走一遍

以 session-cleanup 为例，把周期改为 1,392 秒、随机延迟 0。从刻度 0 开始，1 秒一格，按时推进，无并发阻塞。

| 刻度 | 调用路径 | 事件与实际动作 |
|---:|---|---|
| 0 | `reconcile` → `schedule` → `place` → `insert_at` → `TimerIndex::arm` | added、scheduled。进入 L2 #21 |
| 1344 | `advance` → `advance_observed` → `Step::Cascade` | cascade。下移到 L1 #48，仍是同一份引用 |
| 1392 | `Step::Expire` → `Occurrence::drop` → `expire` → `schedule` | queued，随后 scheduled（下次到期 2784） |
| 1392 | `dispatch` → `Runner::advance_to` → worker | running。执行清理闭包 |
| worker 结束 | `Runner::next` → `Scheduler::finish` | ok。归还名额 |

这条路径由单元测试 `documented_route_1392` 逐项断言。

### 截止时间

网关时钟是进程启动后的单调毫秒数；时间轮只认整数刻度。默认刻度 1,000 毫秒，可设 250–5,000。

```text
delay  = 常规周期、首次延迟或重试延迟（秒）
jitter = 0..=min(随机延迟上限, delay) 中均匀抽取（秒）
deadline = now + 1000 × (delay + jitter)            毫秒，请求的截止时间
tick     = max(⌈deadline / tick_ms⌉, cursor + 1)     向上取整，绝不提前
due      = tick × tick_ms                            实际交付的刻度边界
```

先加延迟再向上取整，所以在两个刻度之间注册也不会提前触发。例如在 748.686 秒注册 1,392 秒的周期，截止 2,140.686 秒，交付于 2,141 秒。休眠、排队或外部持有引用只会继续推迟。

### 选层与下移

L1 有 32、64、128 或 256 个槽，更高层固定 64 个槽，第一次用到时才创建。默认配置下 L1、L2、L3 每个桶分别覆盖 1、64、4,096 个刻度。层号从 1 开始，槽号从 0 开始。

选层看到期刻度与游标最高的不同位：两者落在同一圈 L1 内就用 L1，否则放进第一个能区分两者的上层桶。

```text
1392 = 21 × 64 + 48
L2 #21 覆盖 [1344, 1408)
到 1344：deadline > cursor，重新挂到 L1 #48
到 1392：deadline <= cursor，交出引用
```

层数取决于绝对边界而不是延迟长短：同样 1,392 秒从刻度 3,000 起算会跨过 4,096，路径是 L3 #1 → L2 #4 → L1 #40，在 4,392 到期。一次跳过很多刻度（例如进程休眠）时每层最多扫描一圈，逾期节点直接交出，不补记中间的下移，也不保证不同逾期刻度之间的先后。

### 桶里存什么

桶只存双向链表的首尾 ID；每个 ID 对应一个 16 字节节点（截止刻度和前后两个 `u32`），桶本身不含对象。槽号表示时间区间，ID 表示一次入轮，许多 ID 可以挂在同一个桶。

```text
L2 #21 → ID → routes[ID] = (Occurrence, Arc<Task>, serial)
                                         ↑
                              任务表也持有同一个 Arc<Task>
```

`Ticket` 由轮标识、ID 和入轮序号组成。别的轮、回收后复用的 ID、同一对象的另一次入轮都无法冒用它。

## 运行中修改与异常

| 情况 | 处理 |
|---|---|
| 修改刻度或槽数 | 新建一只轮，按原来的绝对截止时间重新放置每条记录，游标取当前时间；之前的事件不再对应新的物理位置（`geometry_seq` 标记分界） |
| 修改策略或暂停 | 撤下旧排期，策略版本 `epoch` 加一，从现在起按新策略排期；从暂停恢复时重新使用首次延迟 |
| 执行中改了策略 | 旧执行的重试请求按 `epoch` 判定作废，不覆盖新排期 |
| 删除实例或启动参数变化 | 撤下旧排期和排队项。仍在执行的旧任务占着名额，完成后结果不写给同名的新任务；新任务等旧执行结束才会派发 |
| worker panic | Runner 记为 failed（原因为 the job panicked）并归还名额，常规排期不受影响 |
| 网关重启 | 从 `scheduler.json` 恢复设置并重新排期。游标、队列和最近 128 条事件只存在内存里 |
| `scheduler.json` 损坏 | 记录原因，停用自动升级、额度预热和设置修改，直到修复并重启 |

## 调度台上的事件

| 事件 | 含义 |
|---|---|
| added / removed | 任务注册或移除 |
| scheduled / retry | 入轮。retry 表示忙碌重试替换了常规排期 |
| cascade | 只是跨层下移，不执行任务 |
| queued / skipped | 到期后排队；或已在排队、执行，被合并 |
| running | 已派发给 worker |
| ok、failed、deferred_busy 等 | 执行结果，由各任务组自定义。失败或暂缓时 `details.reason` 写明原因，升级的每个失败目标另带自己的原因；原因最多保留 200 字 |
| paused / configured | 暂停，或设置变更 |

默认策略：会话清理 60 秒加 0–5 秒；额度预热首次尽快执行，之后 300 秒加 0–30 秒；[自动升级](../crates/liftgate-core/src/auto_update.rs)继承升级器周期（默认 1,800 秒）加 0–30 秒，首次空闲检查 45 秒，忙碌重试 60 秒，二者也加随机延迟。

自动升级始终要求零活跃会话。deferred_busy 表示被空闲条件挡回、不计入完成数；是否真的升级以各目标结果（例如 `updated`）为准。69 秒的间隔可能只是 60 秒忙碌重试加 9 秒随机延迟，应看 retry 标记，不要凭间隔判断。

## 接入新的后台任务

只需要延迟执行一次时，直接用 `TimingWheel::after`。需要出现在调度台、共享并发名额和事件历史时：

1. 在 `defaults` 中给新组一个默认 `Policy`。`load` 会核对组名集合，旧文件缺少新组时要像 auto-update 一样补上默认值，否则会被判为无效。
2. 在 `specs` 中列出任务的稳定 ID、组名和 `revision`。任何影响执行的输入都应体现在 `revision` 里。首次尽快执行用 `Some(0)`，等满一个周期用 `None`。
3. 在 `scheduler::run` 中注册闭包。闭包只描述一次执行，返回 `Completion`；下一次由调度器安排。失败时返回 `Completion::failed(原因)` 或在 `details.reason` 写明原因。额度读取只写网关自己知道的事实，不带 CLI 输出；升级目标沿用升级器的说明，与升级记录里保存的一致。

   ```rust,ignore
   let cleanup_state = state.clone();
   runner.register(CLEANUP, move |_| {
       cleanup(&cleanup_state);
       std::future::ready("ok".into())
   });
   ```

4. 访问外部进程或网络时设置截止时间和取消路径；有副作用的任务在执行前重查条件。需要暂缓时返回 `retry_secs` 和可公开的原因，不要把凭证写进事件。
5. 用注入时钟测试首次排期、合并、重试和执行中删除。时间轮本身无需修改。

## 验证

```sh
cargo test --locked -p liftgate-timing-wheel -p liftgate-scheduler -p liftgate-task-runner
cargo bench --locked -p liftgate-scheduler --bench wheel
cargo bench --locked -p liftgate-scheduler --bench wheel --features bench-alloc
```

TimerIndex 的随机测试在四种 L1 槽数下逐步对照线性参考实现。Scheduler 的测试覆盖上面的例子、非整刻度注册、合并、重试与实时修改、改尺寸与暂停、执行中替换任务。
