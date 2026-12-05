import { expect, test } from "bun:test";
import { barLayout, isProblem, occupancy, reasonsOf, rings, route, runDurations, type Wheel } from "../src/components/scheduler/model";
import { demoScheduler } from "../src/dev/scheduler";

const event = (seq: number, kind: string, extra: Partial<Wheel["events"][number]> = {}) => ({
  seq,
  at: seq * 1000,
  id: "a",
  kind,
  due: null,
  jitter: 0,
  ...extra,
});

test("levels follow the cursor, and jobs sit in their physical bucket", () => {
  for (const slots of [32, 64, 128, 256]) {
    const wheel = { levels: 3, cursor: slots * 66 + 7, config: { slots } } as Wheel;
    expect(rings(wheel).map((r) => [r.slots, r.stride, r.cursor])).toEqual([
      [slots, 1, 7],
      [64, slots, 2],
      [64, slots * 64, 1],
    ]);
  }
  const demo = demoScheduler(performance.now()).wheel;
  const bins = occupancy(demo, rings(demo).length);
  for (const [id, job] of Object.entries(demo.jobs)) {
    expect(bins.get(job.bucket![0] + ":" + job.bucket![1])).toContain(id);
  }
});

test("a route restarts with each placement and ends when the job leaves the wheel", () => {
  const events = [
    event(1, "scheduled", { to: [3, 1] }),
    event(2, "cascade", { from: [3, 1], to: [2, 4] }),
    event(3, "cascade", { from: [2, 4], to: [1, 40] }),
  ];
  const wheel = { events, geometry_seq: 0 } as unknown as Wheel;
  expect(route(wheel, "a")).toEqual([[3, 1], [2, 4], [1, 40]]);
  expect(route({ ...wheel, events: [...events, event(4, "queued", { from: [1, 40] })] }, "a")).toEqual([]);
  expect(route({ ...wheel, geometry_seq: 2 }, "a")).toEqual([]);
});

test("run time pairs each outcome with the start of the same job", () => {
  const durations = runDurations([
    event(1, "running"),
    event(2, "running", { id: "b" }),
    event(5, "deferred_busy"),
    event(6, "cascade"),
    event(9, "ok", { id: "b" }),
  ]);
  expect([...durations]).toEqual([
    [5, 4000],
    [9, 7000],
  ]);
});

test("deeper levels stand behind finer ones, and wide levels merge slots into 64 columns", () => {
  const layout = barLayout([{ level: 1, slots: 256 }, { level: 2, slots: 64 }, { level: 3, slots: 64 }], 800);
  const [front, middle, back] = [1, 2, 3].map((level) => layout.strip(level));
  // Each strip's back edge stays in front of the next strip, so no level hides another's floor.
  expect(front!.y + layout.depth[1]).toBeGreaterThan(middle!.y);
  expect(middle!.x).toBeGreaterThan(front!.x);
  expect(back!.x + back!.length + layout.depth[0]).toBeLessThanOrEqual(800);
  expect(layout.columns(1)).toBe(64);
  expect([0, 3, 4, 255].map((slot) => layout.column(1, slot))).toEqual([0, 0, 1, 63]);
  expect(layout.column(2, 63)).toBe(63);
});

test("a result explains itself: the run's reason first, then each failed target's", () => {
  const details = {
    reason: "1 active HTTP turn(s) in flight",
    targets: [
      { target: "agy", outcome: "up_to_date" },
      { target: "codex", outcome: "failed", reason: "npm exited with status 1" },
    ],
  };
  expect(reasonsOf(details)).toEqual(["1 active HTTP turn(s) in flight", "codex: npm exited with status 1"]);
  expect(reasonsOf(null)).toEqual([]);
  expect(["failed", "signed_out", "deferred_busy", "ok", "shared"].map(isProblem)).toEqual([true, true, true, false, false]);
  // The demo keeps a reason with every failed run.
  const failures = demoScheduler(performance.now()).wheel.events.filter((e) => e.kind === "failed" || e.kind === "signed_out");
  expect(failures.length).toBeGreaterThan(0);
  expect(failures.every((e) => reasonsOf(e.details).length > 0)).toBe(true);
});
