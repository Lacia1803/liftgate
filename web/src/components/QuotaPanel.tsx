import * as React from "react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { RotateCw } from "lucide-react";
import { Button, Card, Meter, Pill, ProviderBadge } from "@/components/ui";
import { useGateway } from "@/hooks/gateway";
import { ApiError, type GatewayClient, errorMessage, isUnsupported } from "@/lib/api";
import { formatDateTime } from "@/lib/format";
import { useI18n } from "@/lib/i18n";
import { isStatefulProvider } from "@/lib/provider";
import { nextQuotaRead, takeDueQuotaReads, type PendingQuotaTurns } from "@/lib/quota-turns";
import { cn } from "@/lib/utils";
import type {
  ProviderQuota,
  ProviderTelemetrySummary,
  QuotaFailureKind,
  QuotaMeter,
  UsageSummary,
} from "@/types/telemetry";

type QuotaText = ReturnType<typeof useI18n>["m"]["usage"]["quota"];
type MeterTone = "ok" | "warn" | "err";

const MINUTE = 60_000;
const DAY = 1440 * MINUTE;
/** Below this share a meter turns amber. */
const LOW_SHARE = 0.2;
/** Failures that only mean "no plan quota on this machine": not worth a row. */
const SILENT_FAILURES: ReadonlySet<QuotaFailureKind> = new Set(["not_installed", "unsupported"]);

/*
 * Layout follows the card's width (a size container), not the window's. From 520px every meter
 * is one line of aligned columns, window · bar · share · reset, so the eye can run down any
 * column; from 720px the provider name and plan move into a column of their own. Below 520px
 * each meter puts window, reset and share above its bar. Widths are in px because the
 * dashboard's root font size is 13px.
 */
const PROVIDER_ROW = "grid gap-x-6 gap-y-1 py-4 first:pt-0 last:pb-0 @min-[720px]:grid-cols-[168px_minmax(0,1fr)]";
const PROVIDER_HEAD = "flex min-w-0 flex-wrap items-center gap-x-2.5 @min-[720px]:block";
/** Height of one line on a wide card: badge, group caption and one-line meter alike. */
const LINE_H = "min-h-[28px] @min-[520px]:min-h-[30px]";
const LINE =
  "grid grid-cols-[auto_minmax(0,1fr)_auto] items-center gap-x-3 gap-y-1.5 @min-[520px]:min-h-[30px] @min-[520px]:grid-cols-[80px_minmax(0,1fr)_72px_128px] @min-[520px]:gap-x-4";
/** Vertical rhythm between stacked meters; one-line meters are spaced by their own height. */
const STACK = "flex min-w-0 flex-col gap-2.5 @min-[520px]:gap-0";
const AT_LABEL = "col-[1] row-[1]";
const AT_BAR = "col-[1/-1] row-[2] @min-[520px]:col-[2] @min-[520px]:row-[1]";
const AT_VALUE = "col-[3] row-[1] text-right";
const AT_RESET = "col-[2] row-[1] @min-[520px]:col-[4]";

/** A provider to read, and which account it reads: a different account never shows another's numbers. */
interface Target {
  id: string;
  account: string;
  /** The profile's `launch_revision` (empty from gateways without one). */
  revision: string;
}

function accountOf(provider: ProviderTelemetrySummary): string {
  return [provider.driver, provider.auth_source, provider.endpoint ?? "", provider.launch_revision ?? ""].join("|");
}

/** A profile that signs its CLI in with an API key (\`env:<VAR>\`, \`stored:vault\`): no plan quota. */
function usesApiKey(provider: ProviderTelemetrySummary): boolean {
  return provider.auth_source.startsWith("env:") || provider.auth_source.startsWith("stored:");
}

/** Targets as a string, so a new snapshot object with the same providers reads nothing. */
function targetsKey(providers: readonly ProviderTelemetrySummary[]): string {
  return providers
    .filter((p) => p.enabled && isStatefulProvider(p) && !usesApiKey(p))
    .map((p) => `${p.id}\t${accountOf(p)}\t${p.launch_revision ?? ""}`)
    .join("\n");
}

function parseTargets(key: string): Target[] {
  return key
    ? key.split("\n").map((line) => {
        const [id = "", account = "", revision = ""] = line.split("\t");
        return { id, account, revision };
      })
    : [];
}

interface Row {
  /** The account `quota` belongs to; rows of another account are never shown. */
  account: string;
  /**
   * The newest answer. With both `snapshot` and `error`, the gateway's newest read failed for a
   * passing reason and `snapshot` is the same account's last good answer.
   */
  quota: ProviderQuota | null;
  /** The gateway did not answer the newest request; `quota` is its last answer. */
  stale: string | null;
  /** Why the newest request failed when there is no answer to show. */
  requestError: string | null;
  /** The gateway has no quota source for this provider. */
  absent: boolean;
  /** Every answer came from a profile the snapshot does not show, until rechecks ran out. */
  changed?: boolean;
}

/** What every mounted panel shares per gateway client. */
interface ClientQuotas {
  /** Generation of the newest request per provider: only its answer is committed. */
  latest: Map<string, number>;
  /**
   * Last answer per provider that decides its row at once on a revisit: numbers to show, or no
   * plan quota here (`quota: null` when the gateway has no quota source for it).
   */
  memory: Map<string, { account: string; quota: ProviderQuota | null }>;
  /** Gateway version that has no quota endpoint (`404`): not asked again until it changes. */
  unsupported: string | null;
}

const perClient = new WeakMap<GatewayClient, ClientQuotas>();
let generations = 0;

function sharedOf(client: GatewayClient): ClientQuotas {
  let state = perClient.get(client);
  if (!state) {
    state = { latest: new Map(), memory: new Map(), unsupported: null };
    perClient.set(client, state);
  }
  return state;
}

/** An answer that only says "no plan quota here": its provider is left out. */
function isSilent(quota: ProviderQuota): boolean {
  return !quota.snapshot && !!quota.error && SILENT_FAILURES.has(quota.error.kind);
}

function answeredRow(account: string, quota: ProviderQuota | null): Row {
  return { account, quota, stale: null, requestError: null, absent: quota === null };
}

/** Rechecks of a provider answered for a profile the snapshot does not show, and their spacing. */
const MAX_RECHECKS = 3;
const RECHECK_DELAY = 2_000;

/** The gateway refused the credentials: nothing read with them may stay on screen. */
function isAuthFailure(err: unknown): boolean {
  return err instanceof ApiError && (err.status === 401 || err.status === 403);
}

/**
 * Reads each provider on its own request, so a fast CLI is not held back by a slow one. Only the
 * newest request per provider, across every mounted panel, may commit its answer. A gateway
 * without the endpoint is not asked again until the client or the gateway version changes.
 */
function useProviderQuotas(targets: readonly Target[], gatewayVersion: string, watching: boolean) {
  const { client } = useGateway();
  const [rows, setRows] = useState<Record<string, Row>>({});
  const [unsupported, setUnsupported] = useState(() => sharedOf(client).unsupported === gatewayVersion);
  const [forcing, setForcing] = useState(0);
  const clientRef = useRef(client);
  const versionRef = useRef(gatewayVersion);
  /** The request this panel awaits per provider, so it never asks twice at once for one account. */
  const busy = useRef(new Map<string, { generation: number; account: string }>());
  /** Answers in a row per provider that came from a profile the snapshot does not show. */
  const mismatched = useRef(new Map<string, number>());
  const [recheck, setRecheck] = useState(0);

  // Declared before the read effect so a new client or gateway is reset before it is read.
  useEffect(() => {
    clientRef.current = client;
    versionRef.current = gatewayVersion;
    busy.current = new Map();
    mismatched.current = new Map();
    setRows({});
    setUnsupported(sharedOf(client).unsupported === gatewayVersion);
    setForcing(0);
  }, [client, gatewayVersion]);

  const read = useCallback(
    /** `loud` reads dim the card and spin the button; background re-reads stay quiet. */
    (list: readonly Target[], force: boolean, loud: boolean, cacheOnly = false) => {
      const shared = sharedOf(client);
      const version = versionRef.current;
      if (shared.unsupported === version) return;
      const { latest, memory } = shared;
      for (const { id, account, revision } of list) {
        if (!force && busy.current.get(id)?.account === account) continue;
        const generation = ++generations;
        latest.set(id, generation);
        busy.current.set(id, { generation, account });
        const owns = () => clientRef.current === client && latest.get(id) === generation;
        const remembered = memory.get(id);
        if (remembered && remembered.account !== account) memory.delete(id);
        if (loud) setForcing((n) => n + 1);
        setRows((prev) => {
          if (prev[id]?.account === account) return prev;
          const row =
            remembered?.account === account
              ? answeredRow(account, remembered.quota)
              : { account, quota: null, stale: null, requestError: null, absent: false };
          return { ...prev, [id]: row };
        });
        client
          .quota({ provider: id, refresh: force, cacheOnly })
          .then(
            (report) => {
              if (!owns()) return;
              const quota = report.providers.find((p) => p.provider_id === id) ?? null;
              // A cold cache has no answer yet; the row keeps what it showed.
              if (cacheOnly && quota === null) return;
              if (quota?.launch_revision && revision && quota.launch_revision !== revision) {
                // Read with a profile this snapshot does not show: a new snapshot reads again,
                // and so does a recheck shortly after, in case the profile changed back.
                // What was shown may be the old profile's: it goes at once, on screen and in memory.
                const misses = (mismatched.current.get(id) ?? 0) + 1;
                mismatched.current.set(id, misses);
                memory.delete(id);
                const changed = misses > MAX_RECHECKS;
                setRows((prev) => ({
                  ...prev,
                  [id]: { account, quota: null, stale: null, requestError: null, absent: false, changed },
                }));
                if (!changed) setRecheck((n) => n + 1);
                return;
              }
              mismatched.current.delete(id);
              // Failures that may pass (timeouts, a CLI signed out) are read again, never repainted.
              if (quota === null || quota.snapshot || isSilent(quota)) memory.set(id, { account, quota });
              else memory.delete(id);
              setRows((prev) => ({ ...prev, [id]: answeredRow(account, quota) }));
            },
            (err: unknown) => {
              if (!owns()) return;
              if (isUnsupported(err)) {
                shared.unsupported = version;
                setUnsupported(true);
              }
              const message = errorMessage(err);
              const revoked = isAuthFailure(err);
              if (revoked) memory.delete(id);
              setRows((prev) => {
                const before = prev[id]?.account === account ? prev[id]?.quota : null;
                // The gateway did not answer: this account's last answer stays, marked stale.
                const keep = !revoked && before?.snapshot ? before : null;
                return {
                  ...prev,
                  [id]: {
                    account,
                    quota: keep,
                    stale: keep ? message : null,
                    requestError: keep ? null : message,
                    absent: false,
                  },
                };
              });
            },
          )
          .finally(() => {
            if (clientRef.current !== client) return;
            if (busy.current.get(id)?.generation === generation) busy.current.delete(id);
            if (loud) setForcing((n) => Math.max(0, n - 1));
          });
      }
    },
    [client],
  );

  useEffect(() => {
    if (targets.length > 0) read(targets, false, false);
  }, [targets, gatewayVersion, read]);
  useEffect(() => {
    const due = () =>
      targets.filter((target) => {
        const misses = mismatched.current.get(target.id) ?? 0;
        return misses > 0 && misses <= MAX_RECHECKS;
      });
    if (due().length === 0) return;
    // Decided when it fires: a provider answered meanwhile needs no recheck.
    const timer = window.setTimeout(() => {
      const list = due();
      if (list.length > 0) read(list, false, false);
    }, RECHECK_DELAY);
    return () => window.clearTimeout(timer);
  }, [recheck, targets, read]);
  // Only poll gateways and profiles advertising the cache-only protocol. Older gateways
  // would silently ignore the parameter and could start a CLI for each periodic read.
  const warmIds = targets
    .filter(({ id, account }) => rows[id]?.account === account && rows[id]?.quota?.background_refresh !== undefined)
    .map(({ id }) => id).join("\n");
  useEffect(() => {
    if (!watching || !warmIds || unsupported) return;
    const ids = new Set(warmIds.split("\n"));
    const list = targets.filter(({ id }) => ids.has(id));
    const poll = () => {
      if (document.visibilityState === "visible") read(list, false, false, true);
    };
    const timer = window.setInterval(poll, 30_000);
    document.addEventListener("visibilitychange", poll);
    return () => {
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", poll);
    };
  }, [watching, warmIds, unsupported, targets, read]);

  // Instances the gateway refreshes on its own; the rest are re-read after turns and resets.
  const backgroundIds = targets
    .filter(({ id, account }) => rows[id]?.account === account && rows[id]?.quota?.background_refresh === true)
    .map(({ id }) => id).join("\n");

  const refresh = useCallback(() => {
    if (targets.length > 0) read(targets, true, true);
  }, [targets, read]);
  /** A background re-read of `ids` (every provider when absent). */
  const refreshQuietly = useCallback(
    (ids?: ReadonlySet<string>) => {
      const scheduled = new Set(backgroundIds.split("\n"));
      const list = targets.filter(({id}) => !scheduled.has(id) && (!ids || ids.has(id)));
      if (list.length > 0) read(list, true, false);
    },
    [targets, read, backgroundIds],
  );

  return { rows, unsupported, forcing: forcing > 0, refresh, refreshQuietly };
}

/** Calls so far per provider (`null` before the gateway reports usage), as a stable string. */
function callsKey(usage: UsageSummary | undefined): string | null {
  if (!usage) return null;
  return (usage.by_provider ?? [])
    .map((p) => `${p.provider_id}\t${p.calls}`)
    .sort()
    .join("\n");
}

function parseCalls(key: string): Map<string, string> {
  const calls = new Map<string, string>();
  for (const line of key ? key.split("\n") : []) {
    const [id = "", count = ""] = line.split("\t");
    calls.set(id, count);
  }
  return calls;
}

/** Turn bookkeeping per gateway client, kept across panel mounts. */
interface ClientTurns extends PendingQuotaTurns {
  /** Calls per provider when last seen; `null` before the client's first usage. */
  calls: Map<string, string> | null;
}

const turnsPerClient = new WeakMap<GatewayClient, ClientTurns>();

function turnsOf(client: GatewayClient): ClientTurns {
  let turns = turnsPerClient.get(client);
  if (!turns) {
    turns = { calls: null, unread: new Map(), lastRead: new Map() };
    turnsPerClient.set(client, turns);
  }
  return turns;
}

/**
 * Reads a provider again after turns on it finish (its call count moves), so a balance never
 * stays at its pre-turn value while the other CLIs are left alone. Instances the gateway refreshes
 * in the background are left to it. Each provider is read
 * after a short grace period, at most once a minute while turns keep coming. A turn too recent for
 * the read that fires stays unread for the next one. The bookkeeping outlives the panel, so
 * turns that finish while another view is open are read when the panel comes back.
 */
function useRefreshAfterTurns(calls: string | null, refresh: (ids: ReadonlySet<string>) => void, onlyId?: string): void {
  const { client } = useGateway();
  const [rearm, setRearm] = useState(0);
  useEffect(() => {
    if (calls === null) return;
    const turns = turnsOf(client);
    const before = turns.calls;
    const counts = parseCalls(calls);
    turns.calls = counts;
    // The first usage of a client is where it starts, not a finished turn.
    if (before === null) return;
    const now = Date.now();
    let moved = false;
    for (const [id, count] of counts) {
      if (before.get(id) === count) continue;
      turns.unread.set(id, { first: turns.unread.get(id)?.first ?? now, last: now });
      moved = true;
    }
    if (moved) setRearm((n) => n + 1);
  }, [client, calls]);
  useEffect(() => {
    const turns = turnsOf(client);
    const next = nextQuotaRead(turns, onlyId);
    if (next === null) return;
    const timer = window.setTimeout(
      () => {
        const ids = takeDueQuotaReads(turns, Date.now(), onlyId);
        if (ids.size > 0) refresh(ids);
        setRearm((n) => n + 1);
      },
      Math.max(0, next - Date.now()),
    );
    return () => window.clearTimeout(timer);
  }, [client, rearm, refresh, onlyId]);
}

/** Grace after a window resets before reading it again, so the CLI already reports the refill. */
const RESET_GRACE = 5_000;

/** A reported reset: when one of provider `id`'s windows refills. */
interface Reset {
  id: string;
  at: number;
}

/**
 * Reads a provider again once one of its reported resets has passed, so a used-up meter refills
 * on screen. Runs on its own timer (re-armed at most a day apart, the longest wait browsers keep
 * exact); each reset triggers one read, then the next pending reset is scheduled whatever that
 * read returns.
 */
function useRefreshAfterResets(resets: readonly Reset[], refresh: (ids: ReadonlySet<string>) => void): void {
  const handled = useRef(new Set<string>());
  const [rearm, setRearm] = useState(0);
  const key = [...new Set(resets.map(({ id, at }) => `${at}\t${id}`))].sort().join("\n");
  useEffect(() => {
    const pending = (key ? key.split("\n") : [])
      .filter((entry) => !handled.current.has(entry))
      .map((entry) => {
        const tab = entry.indexOf("\t");
        return { entry, at: Number(entry.slice(0, tab)), id: entry.slice(tab + 1) };
      });
    if (pending.length === 0) return;
    const next = Math.min(...pending.map(({ at }) => at));
    const timer = window.setTimeout(
      () => {
        const now = Date.now();
        const ids = new Set<string>();
        for (const { entry, at, id } of pending) {
          if (now < at + RESET_GRACE) continue;
          handled.current.add(entry);
          ids.add(id);
        }
        if (ids.size > 0) refresh(ids);
        setRearm((n) => n + 1);
      },
      Math.min(Math.max(0, next + RESET_GRACE - Date.now()), DAY),
    );
    return () => window.clearTimeout(timer);
  }, [key, rearm, refresh]);
}

/** Re-renders every minute so countdowns and the "updated" age stay current. */
function useMinuteClock(): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const timer = window.setInterval(() => setNow(Date.now()), MINUTE);
    return () => window.clearInterval(timer);
  }, []);
  return now;
}

function windowLabel(meter: QuotaMeter, t: QuotaText): string {
  const mins = meter.window_mins ?? 0;
  if (mins === 300) return t.window.h5;
  if (mins === 1440) return t.window.daily;
  if (mins === 10_080) return t.window.weekly;
  if (mins >= 40_320 && mins <= 44_640 && mins % 1440 === 0) return t.window.monthly;
  if (mins > 0 && mins % 1440 === 0) return t.window.days(mins / 1440);
  if (mins > 0 && mins % 60 === 0) return t.window.hours(mins / 60);
  if (mins > 0) return t.window.minutes(mins);
  // Codex: a spend limit the workspace set for this member, with no fixed window.
  if (meter.id === "individual") return t.window.individual;
  // Grok: usage billed past the plan, up to the spend cap.
  if (meter.id === "on_demand") return t.window.onDemand;
  return meter.label?.trim() || t.window.period;
}

/** The two largest units: "3d 4h", "2h 5m", "12m". */
function formatSpan(ms: number, t: QuotaText): string {
  const total = Math.max(1, Math.round(ms / MINUTE));
  const d = Math.floor(total / 1440);
  const h = Math.floor((total % 1440) / 60);
  const m = total % 60;
  if (d > 0) return h > 0 ? `${t.span.d(d)} ${t.span.h(h)}` : t.span.d(d);
  if (h > 0) return m > 0 ? `${t.span.h(h)} ${t.span.m(m)}` : t.span.h(h);
  return t.span.m(m);
}

/** Rounded down, so "1%" never hides a meter that is about to run out. */
function formatShare(share: number): string {
  // Snap float noise first (0.29 * 100 is 28.999…), then round down.
  const pct = Math.round(share * 1e6) / 1e4;
  if (pct >= 10) return `${Math.floor(pct)}%`;
  if (pct >= 0.1) return `${(Math.floor(pct * 10) / 10).toFixed(1)}%`;
  return "<0.1%";
}

function formatBalance(raw: string): string {
  const n = Number(raw);
  if (raw.trim() === "" || !Number.isFinite(n)) return raw;
  return n.toLocaleString(undefined, { maximumFractionDigits: Math.abs(n) >= 100 ? 0 : 2 });
}

function meterTone(meter: QuotaMeter): MeterTone {
  if (meter.status === "exhausted" || meter.remaining === 0) return "err";
  if (meter.remaining != null && meter.remaining < LOW_SHARE) return "warn";
  return "ok";
}

function MeterLine({ meter, now, t }: { meter: QuotaMeter; now: number; t: QuotaText }): React.JSX.Element {
  const label = windowLabel(meter, t);
  const paused = meter.status === "paused";
  const tone = paused ? "ok" : meterTone(meter);
  const exhausted = tone === "err";
  const unknown = !paused && !exhausted && meter.remaining == null;
  const numeric = !paused && !exhausted && !unknown;
  const value = paused
    ? t.paused
    : exhausted
      ? t.exhausted
      : unknown
        ? "—"
        : t.left(formatShare(meter.remaining ?? 0));
  const resetsAt = meter.resets_at_unix_ms ?? 0;
  const reset =
    paused || resetsAt <= now
      ? ""
      : resetsAt - now < 7 * DAY
        ? t.resetsIn(formatSpan(resetsAt - now, t))
        : t.resetsAt(formatDateTime(resetsAt));

  return (
    <div className={LINE} title={meter.note ?? undefined}>
      <span className={cn(AT_LABEL, "truncate text-[12px] text-fg-2")}>{label}</span>
      <div className={cn(AT_BAR, paused && "opacity-40")}>
        {unknown ? (
          // Nothing reported: an empty dashed track, never a bar that reads as full.
          <div className="h-[6px] rounded-[3px] border border-dashed border-line-strong" aria-hidden="true" />
        ) : paused ? (
          // Not counted: an empty track, announced only through the value text (never as 0%).
          <div className="lg-meter" aria-hidden="true" />
        ) : (
          // A used-up meter has nothing usable left, whatever share it reports (a reached spend
          // limit can still say 60%).
          <Meter
            ratio={exhausted ? 0 : (meter.remaining ?? 0)}
            tone={tone === "ok" ? undefined : tone}
            label={`${label}: ${value}`}
          />
        )}
      </div>
      <span
        className={cn(
          AT_VALUE,
          "whitespace-nowrap text-[12px] font-medium",
          numeric && "lg-num",
          exhausted ? "text-err" : tone === "warn" ? "text-warn" : paused || unknown ? "text-fg-4" : "text-fg",
        )}
        title={unknown ? t.noPercent : undefined}
      >
        {value}
      </span>
      <span className={cn(AT_RESET, "truncate text-[11.5px]", exhausted ? "text-fg-3" : "text-fg-4")}>{reset}</span>
    </div>
  );
}

function SkeletonLines({ label }: { label: string }): React.JSX.Element {
  return (
    <div className={STACK} role="status" aria-label={label}>
      {[0, 1].map((i) => (
        <div key={i} className={LINE} aria-hidden="true">
          <span className={cn(AT_LABEL, "lg-shimmer h-2.5 w-10")} />
          <span className={cn(AT_BAR, "lg-shimmer h-[6px]")} />
          <span className={cn(AT_VALUE, "lg-shimmer ml-auto h-2.5 w-9")} />
        </div>
      ))}
    </div>
  );
}

function capitalize(text: string): string {
  return text.charAt(0).toUpperCase() + text.slice(1);
}

function ProviderRow({ id, row, now, t }: { id: string; row: Row | undefined; now: number; t: QuotaText }): React.JSX.Element {
  const quota = row?.quota ?? null;
  const snap = quota?.snapshot;
  const credits = snap?.credits;
  const facts = [
    snap?.plan ? capitalize(snap.plan) : null,
    credits?.unlimited ? t.unlimited : credits?.balance ? t.credits(formatBalance(credits.balance)) : null,
    credits?.reset_credits ? t.resetCredits(credits.reset_credits) : null,
  ].filter((fact): fact is string => !!fact);
  const groups = snap?.groups.filter((g) => g.meters.length > 0) ?? [];
  // A block the meters already explain (a used-up window) needs no second mark.
  const blocked = !!snap?.blocked;
  // A failed re-read keeps the account's last good answer on screen, marked as not current:
  // the gateway's own (snapshot plus a passing error) or the last one it sent.
  const stale = row?.stale ?? (snap && quota?.error ? quota.error.message : null);
  const failure = snap
    ? null
    : (quota?.error ?? (row?.requestError ? { kind: "request", message: row.requestError } : null));

  let body: React.ReactNode;
  if (row?.changed) {
    body = (
      <div className={cn(LINE_H, "flex min-w-0 items-center gap-2 text-[12px]")}>
        <Pill tone="warn">{t.changed}</Pill>
        <span className="truncate text-fg-3">{t.changedHint}</span>
      </div>
    );
  } else if (failure) {
    body = (
      <div className={cn(LINE_H, "flex min-w-0 items-center gap-2 text-[12px]")}>
        <Pill tone="warn">
          {failure.kind === "request"
            ? t.requestFailed
            : (t.failure[failure.kind as keyof QuotaText["failure"]] ?? t.failure.unknown)}
        </Pill>
        <span className="truncate text-fg-3" title={failure.message}>
          {failure.message}
        </span>
      </div>
    );
  } else if (!snap) {
    body = <SkeletonLines label={t.reading} />;
  } else if (groups.length === 0) {
    body = <div className={cn(LINE_H, "flex items-center text-[12px] text-fg-4")}>{t.empty}</div>;
  } else {
    body = groups.map((group, index) => (
      <div key={group.id} className={cn(STACK, index > 0 && "mt-2 @min-[520px]:mt-1")}>
        {groups.length > 1 && (
          <div className={cn(LINE_H, "flex min-w-0 items-center")} title={group.models ?? undefined}>
            <span className="truncate text-[11.5px] font-medium text-fg-3">{group.label}</span>
          </div>
        )}
        {group.meters.map((meter) => (
          <MeterLine key={meter.id} meter={meter} now={now} t={t} />
        ))}
      </div>
    ));
  }

  return (
    <div className={PROVIDER_ROW}>
      <div className={PROVIDER_HEAD} title={snap?.note ?? undefined}>
        <div className={cn(LINE_H, "flex min-w-0 items-center overflow-hidden")}>
          <ProviderBadge id={id} />
        </div>
        {(facts.length > 0 || blocked || !!stale) && (
          <div className="flex flex-wrap items-center gap-x-1.5 gap-y-1 text-[11.5px] leading-4 text-fg-3">
            {blocked && (
              <span className="shrink-0" title={t.blockedHint}>
                <Pill tone="err">{t.blocked}</Pill>
              </span>
            )}
            {stale && (
              <span className="shrink-0" title={stale}>
                <Pill tone="warn">{t.stale}</Pill>
              </span>
            )}
            {facts.map((fact, i) => (
              // Each fact wraps as a whole ("2 次重置券" never splits).
              <React.Fragment key={fact}>
                {i > 0 && <span aria-hidden="true">·</span>}
                <span className="whitespace-nowrap">{fact}</span>
              </React.Fragment>
            ))}
          </div>
        )}
      </div>
      <div className="min-w-0">{body}</div>
    </div>
  );
}

/** The plan quota the Usage view's quota page shows. */
export interface QuotaState {
  /** Providers with a plan quota here, or not answered yet, with their current account's rows. */
  shown: ReadonlyArray<{ id: string; row: Row | undefined }>;
  /** The gateway has the endpoint and some provider may have a plan quota: the page is worth a tab. */
  available: boolean;
  /** A read the user asked for is running. */
  forcing: boolean;
  /** When the read behind the oldest shown answer started; `null` before any answer. */
  fetchedAt: number | null;
  refresh: () => void;
}

/**
 * Remaining plan allowance for the selected instance or every enabled subscription provider (`agy`, `codex app-server`,
 * `grok`), read through each provider's own CLI, again after turns on a provider and after its
 * windows reset. An inspector also shows why its CLI could not report quota.
 */
export function useQuota(provider?: ProviderTelemetrySummary, watching = true): QuotaState {
  const { client, snapshot } = useGateway();
  const key = targetsKey(provider ? [provider] : snapshot?.providers ?? []);
  const targets = useMemo(() => parseTargets(key), [key]);
  const { rows, unsupported, forcing, refresh, refreshQuietly } = useProviderQuotas(
    targets,
    snapshot?.gateway_version ?? "",
    watching,
  );
  useRefreshAfterTurns(callsKey(snapshot?.usage), refreshQuietly, provider?.id);

  // Only rows of each provider's current account; another account's answer never shows. Until
  // this view has its own, the client's last answer decides, so a revisit never flashes a tab.
  const { memory } = sharedOf(client);
  const shown: Array<{ id: string; row: Row | undefined }> = [];
  for (const { id, account } of targets) {
    const remembered = memory.get(id);
    const row =
      rows[id]?.account === account
        ? rows[id]
        : remembered?.account === account
          ? answeredRow(account, remembered.quota)
          : undefined;
    if (row?.absent || (!provider && row?.quota && isSilent(row.quota))) continue;
    shown.push({ id, row });
  }

  let fetchedAt = Number.POSITIVE_INFINITY;
  const resets: Reset[] = [];
  for (const { id, row } of shown) {
    const quota = row?.quota;
    if (!quota?.snapshot) continue;
    fetchedAt = Math.min(fetchedAt, quota.fetched_at_unix_ms);
    for (const group of quota.snapshot.groups) {
      for (const meter of group.meters) {
        const at = meter.resets_at_unix_ms;
        // A reset the answer already reflects needs no second read.
        if (at != null && at > quota.fetched_at_unix_ms && meter.status !== "paused") resets.push({ id, at });
      }
    }
  }
  useRefreshAfterResets(resets, refreshQuietly);

  return {
    shown,
    available: !unsupported && shown.length > 0,
    forcing,
    fetchedAt: Number.isFinite(fetchedAt) ? fetchedAt : null,
    refresh,
  };
}

/** How fresh the quota page is ("Updated 3 min ago"), and a button to read it again. */
export function QuotaStatus({ quota }: { quota: QuotaState }): React.JSX.Element {
  const { m } = useI18n();
  const t = m.usage.quota;
  const now = useMinuteClock();
  const age = quota.fetchedAt === null ? null : Math.max(0, now - quota.fetchedAt);
  const updated =
    age === null
      ? null
      : t.updated(
          age < MINUTE
            ? t.justNow
            : age < 60 * MINUTE
              ? t.agoMinutes(Math.floor(age / MINUTE))
              : t.agoHours(Math.floor(age / (60 * MINUTE))),
        );
  return (
    <div className="flex flex-none items-center gap-1.5 pb-1">
      {updated && (
        <span className="text-[11.5px] text-fg-4" title={quota.shown.some(({row}) => row?.quota?.background_refresh) ? t.background : t.source}>
          {updated}
        </span>
      )}
      <Button
        size="sm"
        variant="ghost"
        icon
        aria-label={t.refresh}
        title={t.refresh}
        disabled={quota.forcing}
        onClick={quota.refresh}
      >
        <RotateCw className={cn("h-3.5 w-3.5", quota.forcing && "lg-spin")} />
      </Button>
    </div>
  );
}

/** The quota page: a row per provider, its meters in columns aligned across providers. */
export function QuotaPanel({ quota }: { quota: QuotaState }): React.JSX.Element {
  const { m } = useI18n();
  const t = m.usage.quota;
  const now = useMinuteClock();
  return (
    <Card bodyClassName="@container">
      <div className={cn("divide-y divide-line transition-opacity", quota.forcing && "opacity-60")}>
        {quota.shown.map(({ id, row }) => (
          <ProviderRow key={id} id={id} row={row} now={now} t={t} />
        ))}
      </div>
    </Card>
  );
}

/** Explicit lookup for a selected instance. Includes official "unsupported" answers. */
export function InstanceQuota({ provider }: { provider: ProviderTelemetrySummary }): React.JSX.Element {
  const { m } = useI18n();
  const quota = useQuota(provider);
  if (!quota.available) return <p className="lg-hint">{m.providers.noQuota}</p>;
  return <section aria-label={m.providers.quotaAction}>
    <QuotaStatus quota={quota} />
    <QuotaPanel quota={quota} />
  </section>;
}
