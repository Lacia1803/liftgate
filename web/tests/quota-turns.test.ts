import { expect, test } from "bun:test";
import { nextQuotaRead, takeDueQuotaReads, type PendingQuotaTurns } from "../src/lib/quota-turns";

test("viewing one instance leaves sibling refreshes pending for the Usage page", () => {
  const state: PendingQuotaTurns = {
    unread: new Map([["agy", { first: 0, last: 1000 }], ["codex-work", { first: 0, last: 0 }]]),
    lastRead: new Map(),
  };
  expect(nextQuotaRead(state, "agy")).toBe(7000);
  expect([...takeDueQuotaReads(state, 6000, "agy")]).toEqual([]);
  expect([...takeDueQuotaReads(state, 7000, "agy")]).toEqual(["agy"]);
  expect(nextQuotaRead(state, "agy")).toBeNull();
  expect(nextQuotaRead(state)).toBe(6000);
  expect([...takeDueQuotaReads(state, 7000)]).toEqual(["codex-work"]);
});

test("continuous traffic refreshes after a minute and preserves the newest turn", () => {
  const state: PendingQuotaTurns = { unread: new Map([["agy", { first: 0, last: 59_000 }]]), lastRead: new Map() };
  expect([...takeDueQuotaReads(state, 60_000, "agy")]).toEqual(["agy"]);
  expect(nextQuotaRead(state, "agy")).toBe(120_000);
  expect([...takeDueQuotaReads(state, 120_000, "agy")]).toEqual(["agy"]);
  expect(nextQuotaRead(state)).toBeNull();
});
