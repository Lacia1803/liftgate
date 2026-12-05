/** Backend job groups, event kinds and outcome codes. Chinese defines the set. */
const zhTerms = {
  quota: "额度",
  "auto-update": "自动升级",
  "session-cleanup": "会话清理",
  added: "注册",
  removed: "移除",
  scheduled: "入轮",
  retry: "重试入轮",
  cascade: "下移",
  queued: "到期",
  skipped: "已合并",
  running: "开始执行",
  paused: "暂停",
  configured: "设置变更",
  ok: "成功",
  shared: "复用结果",
  failed: "失败",
  timeout: "超时",
  missing: "CLI 未安装",
  signed_out: "未登录",
  unsupported: "不支持",
  cancelled: "已取消",
  deferred_busy: "忙碌暂缓",
  disabled: "无启用目标",
  updated: "已升级",
  up_to_date: "已是最新",
  available: "有新版本",
  installer_required: "需用安装程序",
  unsupported_platform: "平台不支持",
  update_skipped: "已跳过",
  ledger_failed: "记录失败",
  handoff_failed: "重启交接失败",
};

const enTerms: Record<keyof typeof zhTerms, string> = {
  quota: "Quota",
  "auto-update": "Auto-update",
  "session-cleanup": "Session cleanup",
  added: "Added",
  removed: "Removed",
  scheduled: "Scheduled",
  retry: "Retry scheduled",
  cascade: "Moved down",
  queued: "Due",
  skipped: "Coalesced",
  running: "Started",
  paused: "Paused",
  configured: "Settings changed",
  ok: "Succeeded",
  shared: "Shared result",
  failed: "Failed",
  timeout: "Timed out",
  missing: "CLI missing",
  signed_out: "Signed out",
  unsupported: "Unsupported",
  cancelled: "Cancelled",
  deferred_busy: "Deferred, busy",
  disabled: "No targets enabled",
  updated: "Updated",
  up_to_date: "Up to date",
  available: "Update available",
  installer_required: "Needs installer",
  unsupported_platform: "Unsupported platform",
  update_skipped: "Skipped",
  ledger_failed: "Could not record",
  handoff_failed: "Restart handoff failed",
};

/** Label of a backend code; a code this dashboard does not know shows as-is. */
const lookup =
  (terms: Readonly<Record<string, string>>) =>
  (code: string): string =>
    (Object.hasOwn(terms, code) ? terms[code] : undefined) ?? code;

/** Whole days, hours, minutes and seconds of a span, largest first. */
function parts(ms: number): [d: number, h: number, m: number, s: number] {
  const total = Math.max(0, Math.round(ms / 1000));
  return [Math.floor(total / 86400), Math.floor((total % 86400) / 3600), Math.floor((total % 3600) / 60), total % 60];
}

/** One unit, rounded only once the value is large enough for rounding not to mislead. */
function rough(ms: number, units: readonly [day: string, hour: string, minute: string, second: string]): string {
  const s = ms / 1000;
  if (s < 600) return Math.round(s) + units[3];
  if (s < 3 * 3600) return Math.round(s / 60) + units[2];
  if (s < 3 * 86400) return Math.round(s / 3600) + units[1];
  return Math.round(s / 86400) + units[0];
}

const zhSpan = (ms: number): string => {
  const [d, h, m, s] = parts(ms);
  if (d) return h ? `${d} 天 ${h} 小时` : `${d} 天`;
  if (h) return m ? `${h} 小时 ${m} 分` : `${h} 小时`;
  if (m) return s ? `${m} 分 ${s} 秒` : `${m} 分钟`;
  return `${s} 秒`;
};

const enSpan = (ms: number): string => {
  const [d, h, m, s] = parts(ms);
  if (d) return h ? `${d}d ${h}h` : `${d}d`;
  if (h) return m ? `${h}h ${m}m` : `${h}h`;
  if (m) return s ? `${m}m ${s}s` : `${m}m`;
  return `${s}s`;
};

const zh = {
  term: lookup(zhTerms),
  span: zhSpan,
  roughSpan: (ms: number): string => rough(ms, [" 天", " 小时", " 分", " 秒"]),
  /** The gateway reports reasons in English; known fragments are translated. */
  reason: (raw: string): string =>
    raw
      .replace("active HTTP turn(s) in flight", "个 HTTP 请求正在执行")
      .replace("active ACP session stream", "ACP 会话正在传输")
      .replace("active / ", "个活跃会话 / ")
      .replace("suspended session(s)", "个挂起会话")
      .replace("session quiet cooldown (", "静默冷却还剩 ")
      .replace("s left)", " 秒")
      .replace("open CLI session", "CLI 会话未关闭")
      .replace("open desktop GUI session", "桌面会话未关闭")
      .replace(/`([^`]+)` is not installed or not on PATH/, "`$1` 未安装或不在 PATH 中")
      .replace(/`([^`]+)` exited with status (\S+)/, "`$1` 退出，状态码 $2")
      .replace("the provider CLI is not signed in", "CLI 未登录")
      .replace(/quota query timed out after (\d+)s/, "额度查询超时（$1 秒）")
      .replace("the job panicked", "任务崩溃（panic）")
      .replace("the job was cancelled", "任务已取消")
      .replace("no executor is registered for this job's group", "此分组没有注册执行器")
      .replace("the upgraded gateway could not take over: ", "升级后的网关未能接管：")
      .replace("could not save the update ledger: ", "无法保存升级记录："),
  connecting: "正在连接调度器…",
  disconnected: "连接中断，下面是最后一次收到的状态。",
  invalid: "scheduler.json 无效：自动升级、额度预热和设置修改已停用。修复后重启网关。",
  warmupOff: "额度预热已关闭（LIFTGATE_QUOTA_WARMUP=0），额度只在查看时读取。",
  readOnly: "演示数据不可修改",
  wheel: {
    title: "时间轮",
    sub: (levels: number, slots: number, tick: string, workers: number) =>
      `${levels} 层 · 首层 ${slots} 槽 · 每格 ${tick} · 最多同时执行 ${workers} 个`,
    settings: "时间轮设置",
    aria: "时间轮各层与任务所在的槽",
    perSlot: (span: string) => `${span}/槽`,
    cursor: "当前位置",
    upgrade: "升级网关后可查看各层槽位。",
    focus: (address: string, due: string) => `${address} · ${due}`,
    route: "入轮后的下移路径",
    failing: "上次失败",
  },
  jobs: {
    title: "任务",
    sub: (n: number, running: number, queued: number) =>
      [`${n} 个`, running ? `${running} 个执行中` : "", queued ? `${queued} 个排队` : ""].filter(Boolean).join(" · "),
    state: { running: "执行中", queued: "排队中", paused: "已暂停", waiting: "" },
    in: (span: string) => `${span}后`,
    kind: { retry: "重试", initial: "首次" },
    never: "尚未执行",
    schedule: (period: string, jitter: string | null) => (jitter ? `每 ${period}，另加最多 ${jitter} 随机延迟` : `每 ${period}`),
    source: { group: "组默认", task: "单独设置", fleet: "跟随升级设置" },
    next: (time: string) => `下次 ${time}`,
    completed: (n: number) => `已完成 ${n} 次`,
    stats: { attempts: "调度", deferred: "忙碌暂缓", updated: "已升级目标" },
    statsHint: "自网关启动起累计",
    targets: "各目标最近一次检查",
    targetOff: "已关闭",
    neverChecked: "尚未检查",
    gate: "只在没有活跃会话时升级；忙碌时约一分钟后重试。",
    why: "原因",
  },
  editor: {
    enabled: "启用",
    period: "周期（秒）",
    jitter: "随机延迟上限（秒）",
    scopeTask: "仅此任务",
    scopeGroup: (group: string, n: number) => `全部${group}任务（${n}）`,
    save: "保存",
    saving: "保存中…",
    reset: "恢复组默认",
    resetFleet: "恢复跟随升级设置",
    range: (min: number, max: number) => `周期需在 ${min}–${max} 秒之间，随机延迟不超过周期和 3600 秒。`,
    note: "执行中的任务会先完成。",
    essential: "会话清理负责释放升级要等待的空闲会话，因此不能暂停，周期加随机延迟最长 1 小时。",
  },
  activity: {
    title: "最近活动",
    results: "执行结果",
    failures: "失败",
    all: "全部",
    only: (label: string) => `只看 ${label}`,
    clear: "清除筛选",
    empty: "还没有记录。",
    noFailures: "最近没有失败。",
    replay: "在时间轮上回放",
  },
  settings: {
    title: "时间轮设置",
    description: "修改刻度或槽数时，所有任务按原截止时间重新放置。",
    tick: "每格时长（毫秒）",
    tickHint: "250–5000",
    slots: "首层槽数",
    concurrency: "最多同时执行",
  },
};

export type SchedulerMessages = typeof zh;

const en: SchedulerMessages = {
  term: lookup(enTerms),
  span: enSpan,
  roughSpan: (ms) => rough(ms, ["d", "h", "m", "s"]),
  reason: (raw) => raw,
  connecting: "Connecting to the scheduler…",
  disconnected: "Disconnected. Showing the last state received.",
  invalid: "scheduler.json is invalid, so auto-update, quota warming and edits are off. Repair it and restart the gateway.",
  warmupOff: "Quota warming is off (LIFTGATE_QUOTA_WARMUP=0); quota is read only when viewed.",
  readOnly: "Demo data is read-only",
  wheel: {
    title: "Timing wheel",
    sub: (levels, slots, tick, workers) => `${levels} levels · ${slots} slots on the first · ${tick} per tick · up to ${workers} at once`,
    settings: "Wheel settings",
    aria: "Wheel levels and the slot of each job",
    perSlot: (span) => `${span}/slot`,
    cursor: "Current position",
    upgrade: "Update the gateway to see the wheel's slots.",
    focus: (address, due) => `${address} · ${due}`,
    route: "Moves since this job was scheduled",
    failing: "Last run failed",
  },
  jobs: {
    title: "Jobs",
    sub: (n, running, queued) =>
      [`${n} ${n === 1 ? "job" : "jobs"}`, running ? `${running} running` : "", queued ? `${queued} queued` : ""]
        .filter(Boolean)
        .join(" · "),
    state: { running: "Running", queued: "Queued", paused: "Paused", waiting: "" },
    in: (span) => `in ${span}`,
    kind: { retry: "Retry", initial: "First" },
    never: "Not run yet",
    schedule: (period, jitter) => (jitter ? `Every ${period}, plus up to ${jitter} at random` : `Every ${period}`),
    source: { group: "Group default", task: "Custom", fleet: "Follows update settings" },
    next: (time) => `Next ${time}`,
    completed: (n) => `Completed ${n} ${n === 1 ? "time" : "times"}`,
    stats: { attempts: "Runs", deferred: "Deferred", updated: "Targets updated" },
    statsHint: "Since the gateway started",
    targets: "Latest check per target",
    targetOff: "Off",
    neverChecked: "Never checked",
    gate: "Updates run only with no active sessions; a busy gateway is retried in about a minute.",
    why: "Why",
  },
  editor: {
    enabled: "Enabled",
    period: "Period (seconds)",
    jitter: "Random delay up to (seconds)",
    scopeTask: "This job",
    scopeGroup: (group, n) => `All ${group.toLowerCase()} jobs (${n})`,
    save: "Save",
    saving: "Saving…",
    reset: "Use group default",
    resetFleet: "Follow update settings",
    range: (min, max) => `Use a period of ${min}–${max} s and a random delay no longer than the period or 3600 s.`,
    note: "A running job finishes first.",
    essential: "Session cleanup frees the idle sessions upgrades wait for, so it stays on, with its period plus random delay at most an hour.",
  },
  activity: {
    title: "Recent activity",
    results: "Results",
    failures: "Failures",
    all: "All",
    only: (label) => `Only ${label}`,
    clear: "Clear filter",
    empty: "Nothing recorded yet.",
    noFailures: "No failures recently.",
    replay: "Replay on the wheel",
  },
  settings: {
    title: "Wheel settings",
    description: "Changing the tick or slot count re-places every job by its original deadline.",
    tick: "Tick length (ms)",
    tickHint: "250–5000",
    slots: "First-level slots",
    concurrency: "Jobs at once",
  },
};

export default { zh, en };
