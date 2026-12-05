/** Minimum gap between background quota reads for the same provider. */
const INTERVAL = 60_000;
/** The gateway may serve a forced read from its five-second throttle window. */
const GRACE = 6_000;

export interface PendingQuotaTurns {
  unread: Map<string, { first: number; last: number }>;
  lastRead: Map<string, number>;
}

function* pending(state: PendingQuotaTurns, onlyId?: string) {
  if (onlyId !== undefined) {
    const turns = state.unread.get(onlyId);
    if (turns) yield [onlyId, turns] as const;
  } else {
    yield* state.unread;
  }
}

function dueAt(lastRead: number | undefined, turns: { first: number; last: number }) {
  return Math.max((lastRead ?? -Infinity) + INTERVAL, Math.min(turns.last + GRACE, turns.first + INTERVAL));
}

/** Time of the next read for the mounted inspector, or for the entire Usage page. */
export function nextQuotaRead(state: PendingQuotaTurns, onlyId?: string): number | null {
  let next = Infinity;
  for (const [id, turns] of pending(state, onlyId)) next = Math.min(next, dueAt(state.lastRead.get(id), turns));
  return Number.isFinite(next) ? next : null;
}

/** Take only reads the caller will issue. Other instances keep their original deadlines. */
export function takeDueQuotaReads(state: PendingQuotaTurns, now: number, onlyId?: string): Set<string> {
  const ids = new Set<string>();
  for (const [id, turns] of pending(state, onlyId)) {
    if (dueAt(state.lastRead.get(id), turns) > now) continue;
    ids.add(id);
    state.lastRead.set(id, now);
    if (turns.last + GRACE <= now) state.unread.delete(id);
    else state.unread.set(id, { first: now, last: turns.last });
  }
  return ids;
}
