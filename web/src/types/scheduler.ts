export type Policy = {
  enabled: boolean;
  period_secs: number;
  jitter_secs: number;
};
export type Geometry = { tick_ms: number; slots: number; concurrency: number };
export type Edit =
  | ({ type: "wheel" } & Geometry)
  | { type: "task" | "group"; id: string; policy: Policy }
  | { type: "reset"; id: string };
/** One target's result within a run; `reason` says why it failed. */
export type Target = { target: string; outcome: string; reason?: string };
/** Why a run failed or was deferred, and its per-target results. */
export type Details = { reason: string | null; targets: Target[] };
export type Address = [level: number, bucket: number];
export interface SchedulerReport {
  demo?: boolean;
  updates?: { attempts: number; deferred: number; updated_targets: number };
  now: number;
  invalid: boolean;
  warmup: boolean;
  wheel: {
    cursor: number;
    levels?: number;
    geometry_seq?: number;
    config: Geometry & {
      defaults: Record<string, Policy>;
      overrides: Record<string, Policy>;
    };
    jobs: Record<
      string,
      {
        group: string;
        policy: Policy;
        due: number | null;
        jitter: number;
        bucket?: Address | null;
        queued: boolean;
        initial?: boolean;
        retry?: boolean;
        delay_secs?: number;
        running: number | null;
        last: string | null;
        /** When `last` arrived, in scheduler milliseconds. */
        last_at?: number | null;
        completed: number;
        details?: Details | null;
      }
    >;
    events: {
      from?: Address;
      to?: Address;
      initial?: boolean;
      seq: number;
      at: number;
      id: string;
      kind: string;
      details?: Details | null;
      due: number | null;
      jitter: number;
    }[];
  };
}
