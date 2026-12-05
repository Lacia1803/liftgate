import type { Address, Details, SchedulerReport } from "@/types/scheduler";

export type Wheel = SchedulerReport["wheel"];
export type Job = Wheel["jobs"][string];
export type SchedulerEvent = Wheel["events"][number];
export type JobRow = readonly [id: string, job: Job];

/** Categorical data colour per job group, from the console palette. */
export function groupColor(group: string): string {
  switch (group) {
    case "quota":
      return "var(--lg-s1)";
    case "auto-update":
      return "var(--lg-s4)";
    case "session-cleanup":
      return "var(--lg-s6)";
    default:
      return "var(--lg-s-neutral)";
  }
}

export type JobState = "running" | "queued" | "paused" | "waiting";

export function jobState(job: Job): JobState {
  if (job.running !== null) return "running";
  if (job.queued) return "queued";
  return job.due === null ? "paused" : "waiting";
}

/** Why the pending deadline exists when it is not a regular period. */
export function deadlineKind(job: Job): "retry" | "initial" | null {
  return job.retry ? "retry" : job.initial ? "initial" : null;
}

/** Share of the pending delay that has passed, 0..1; `null` when nothing is pending. */
export function progress(job: Job, now: number): number | null {
  if (job.due === null) return null;
  const total = ((job.delay_secs ?? job.policy.period_secs) + job.jitter) * 1000;
  if (total <= 0) return 1;
  return Math.min(1, Math.max(0, 1 - (job.due - now) / total));
}

/** Wheel bookkeeping, as opposed to what a job did. */
const LIFECYCLE = new Set(["added", "removed", "scheduled", "retry", "cascade", "queued", "skipped", "running", "paused", "configured"]);
const MECHANICS = new Set(["scheduled", "retry", "cascade", "queued", "running"]);
const ERRORS = new Set(["failed", "timeout", "missing", "signed_out", "ledger_failed", "handoff_failed"]);
const WARNINGS = new Set(["deferred_busy", "cancelled"]);
const SUCCESSES = new Set(["ok", "shared", "up_to_date", "updated"]);

export const isOutcome = (kind: string): boolean => !LIFECYCLE.has(kind);
export const isMechanic = (kind: string): boolean => MECHANICS.has(kind);

export function outcomeTone(status: string | null | undefined): "ok" | "warn" | "err" | "neutral" {
  if (!status) return "neutral";
  if (ERRORS.has(status)) return "err";
  if (WARNINGS.has(status)) return "warn";
  return SUCCESSES.has(status) ? "ok" : "neutral";
}

/** A result that needs attention: a failure, or a deferral. */
export function isProblem(status: string | null | undefined): boolean {
  const tone = outcomeTone(status);
  return tone === "err" || tone === "warn";
}

/** What went wrong, as the gateway wrote it: the run's own reason, then each failed target's. */
export function reasonsOf(details: Details | null | undefined): string[] {
  if (!details) return [];
  const targets = details.targets.flatMap((t) => (t.reason ? [`${t.target}: ${t.reason}`] : []));
  return details.reason ? [details.reason, ...targets] : targets;
}

/** Run time of each outcome event, from the `running` event of the same job before it. */
export function runDurations(events: readonly SchedulerEvent[]): Map<number, number> {
  const started = new Map<string, number>();
  const durations = new Map<number, number>();
  for (const e of events) {
    if (e.kind === "running") started.set(e.id, e.at);
    else if (isOutcome(e.kind)) {
      const at = started.get(e.id);
      if (at !== undefined) durations.set(e.seq, e.at - at);
      started.delete(e.id);
    }
  }
  return durations;
}

/** One materialized level of the wheel. */
export interface Ring {
  /** 1 is the finest level. */
  level: number;
  slots: number;
  /** Ticks covered by one bucket. */
  stride: number;
  /** Bucket under the cursor, fractional within the finest level. */
  cursor: number;
}

/** At most this many levels are drawn; deeper ones only hold very distant deadlines. */
export const MAX_RINGS = 4;

export function rings(wheel: Pick<Wheel, "levels" | "cursor" | "config">, tick = wheel.cursor): Ring[] {
  const out: Ring[] = [];
  let stride = 1;
  for (let level = 1; level <= Math.min(MAX_RINGS, wheel.levels ?? 0); level++) {
    const slots = level === 1 ? wheel.config.slots : 64;
    const position = level === 1 ? tick : Math.floor(tick / stride);
    out.push({ level, slots, stride, cursor: position % slots });
    stride *= slots;
  }
  return out;
}

/** Jobs that sit in a drawn bucket, grouped by `level:slot`. */
export function occupancy(wheel: Wheel, drawn: number): Map<string, string[]> {
  const bins = new Map<string, string[]>();
  for (const [id, job] of Object.entries(wheel.jobs)) {
    const b = job.bucket;
    if (!b || b[0] < 1 || b[0] > drawn) continue;
    const key = b[0] + ":" + b[1];
    bins.set(key, [...(bins.get(key) ?? []), id]);
  }
  return bins;
}

/**
 * The buckets a job's pending placement has passed through: where it entered the wheel, then
 * each cascade. Empty once the placement left the wheel or predates the current geometry.
 */
export function route(wheel: Wheel, id: string): Address[] {
  let path: Address[] = [];
  for (const e of wheel.events) {
    if (e.id !== id || e.seq < (wheel.geometry_seq ?? 0)) continue;
    if ((e.kind === "scheduled" || e.kind === "retry") && e.to) path = [e.to];
    else if (e.kind === "cascade" && e.to && path.length > 0) path.push(e.to);
    else if (e.kind === "queued" || e.kind === "removed" || e.kind === "paused") path = [];
  }
  return path;
}

/** Columns drawn per level: finer levels with more slots merge neighbours into one column. */
export const MAX_COLUMNS = 64;

/**
 * Levels as strips of slots in an oblique 3D view: level 1, the finest, in front and deeper
 * levels further back. Jobs stand on their slot as columns, one block per job.
 */
export interface BarLayout {
  width: number;
  height: number;
  /** Height of one job's block. */
  unit: number;
  /** From a strip's front edge to its back edge. */
  depth: readonly [number, number];
  columns(level: number): number;
  /** Display column of a physical slot. */
  column(level: number, slot: number): number;
  /** Front-left corner and width of a column's floor tile. */
  tile(level: number, column: number): { x: number; y: number; w: number };
  /** Front-left corner and length of a level's strip. */
  strip(level: number): { x: number; y: number; length: number };
}

export function barLayout(levels: readonly Pick<Ring, "level" | "slots">[], width: number, tallest = 1): BarLayout {
  const count = Math.max(1, levels.length);
  const unit = 24;
  const step = [22, -46] as const;
  const depth = [step[0] * 0.6, step[1] * 0.6] as const;
  const left = 30;
  const right = 62;
  const top = 10 + unit * Math.max(1, tallest);
  const bottom = 8;
  const length = Math.max(64, width - left - right - (count - 1) * step[0] - depth[0]);
  const height = Math.round(top + (count - 1) * -step[1] - depth[1] + bottom);
  const slotsOf = (level: number) => levels.find((l) => l.level === level)?.slots ?? MAX_COLUMNS;
  const columns = (level: number) => Math.min(MAX_COLUMNS, slotsOf(level));
  const strip = (level: number) => ({
    x: left + (level - 1) * step[0],
    y: height - bottom - 3 + (level - 1) * step[1],
    length,
  });
  return {
    width,
    height,
    unit,
    depth,
    columns,
    column: (level, slot) => Math.floor(slot / (slotsOf(level) / columns(level))),
    tile(level, column) {
      const s = strip(level);
      const w = length / columns(level);
      return { x: s.x + column * w, y: s.y, w };
    },
    strip,
  };
}
