import type * as React from "react";
import { useLayoutEffect, useMemo, useRef, useState } from "react";
import { HarnessLogo, LiftgateMark, ProviderLogo } from "@/components/Brand";
import { isLive, type Link, links as linksOf, type Routed } from "@/components/providers/model";
import { harnessMeta, sortHarnessIds } from "@/lib/harness";
import { useI18n } from "@/lib/i18n";
import { providerReadiness } from "@/lib/provider";
import { cn } from "@/lib/utils";
import type { ProviderTelemetrySummary } from "@/types/telemetry";

type Wire = { key: string; d: string; color: string; live: boolean; faint?: boolean };

/** A horizontal S-curve between two points. */
const curve = ([x1, y1]: readonly [number, number], [x2, y2]: readonly [number, number]): string => {
  const bend = Math.max(24, (x2 - x1) * 0.5);
  return `M ${x1} ${y1} C ${x1 + bend} ${y1}, ${x2 - bend} ${y2}, ${x2} ${y2}`;
};

/**
 * Clients on the left, the gateway in the middle and every instance on the right, wired the way
 * recent requests actually went. Dotted wires carry a client's colour; they move while a request
 * on them is in flight.
 */
export function RouteMap({
  providers,
  tasks,
  host,
  mode,
}: {
  providers: readonly ProviderTelemetrySummary[];
  /** Routed turns, newest first. */
  tasks: readonly Routed[];
  host: string;
  mode: string;
}): React.JSX.Element {
  const { m } = useI18n();
  const t = m.providers.route;
  const box = useRef<HTMLDivElement>(null);
  const [wires, setWires] = useState<Wire[]>([]);
  const wiring = useMemo(() => linksOf(tasks), [tasks]);
  const clients = useMemo(() => sortHarnessIds(wiring.map((l) => l.client)), [wiring]);
  const latestOf = (client: string): Link | undefined => wiring.find((l) => l.client === client);
  const perProvider = useMemo(() => {
    const counts = new Map<string, { count: number; live: boolean }>();
    for (const task of tasks) {
      const c = counts.get(task.provider_id) ?? { count: 0, live: false };
      c.count += 1;
      c.live ||= isLive(task);
      counts.set(task.provider_id, c);
    }
    return counts;
  }, [tasks]);
  const layoutKey = [clients.join(","), providers.map((p) => `${p.id}:${p.enabled}`).join(","), wiring.map((l) => `${l.client}>${l.provider}:${l.live}`).join(",")].join("|");

  useLayoutEffect(() => {
    const root = box.current;
    if (!root) return;
    const measure = () => {
      const base = root.getBoundingClientRect();
      const edge = (el: Element | null, side: "left" | "right"): [number, number] | null => {
        if (!el) return null;
        const r = el.getBoundingClientRect();
        return [(side === "left" ? r.left : r.right) - base.left, r.top + r.height / 2 - base.top];
      };
      const gateway = root.querySelector('[data-node="gateway"]');
      const gwIn = edge(gateway, "left");
      const gwOut = edge(gateway, "right");
      if (!gwIn || !gwOut) return setWires([]);
      const next: Wire[] = [];
      for (const p of providers) {
        const to = edge(root.querySelector(`[data-provider="${CSS.escape(p.id)}"]`), "left");
        if (to && p.enabled) next.push({ key: `base:${p.id}`, d: curve(gwOut, to), color: "var(--lg-line-strong)", live: false, faint: true });
      }
      clients.forEach((client, i) => {
        const color = harnessMeta(client).color;
        const from = edge(root.querySelector(`[data-client="${CSS.escape(client)}"]`), "right");
        // Fan the client wires out a little where they meet the gateway.
        const spread = (i - (clients.length - 1) / 2) * 6;
        const inPoint: [number, number] = [gwIn[0], gwIn[1] + spread];
        const outPoint: [number, number] = [gwOut[0], gwOut[1] + spread];
        const mine = wiring.filter((l) => l.client === client);
        if (from) next.push({ key: `in:${client}`, d: curve(from, inPoint), color, live: mine.some((l) => l.live) });
        for (const link of mine) {
          const to = edge(root.querySelector(`[data-provider="${CSS.escape(link.provider)}"]`), "left");
          if (to) next.push({ key: `out:${client}:${link.provider}`, d: curve(outPoint, to), color, live: link.live });
        }
      });
      setWires((prev) => (JSON.stringify(prev) === JSON.stringify(next) ? prev : next));
    };
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(root);
    return () => observer.disconnect();
    // `layoutKey` changes whenever anything the wires depend on does.
  }, [layoutKey]);

  return (
    <div
      ref={box}
      className="relative grid gap-4 md:grid-cols-[minmax(160px,220px)_minmax(150px,180px)_minmax(0,1fr)] md:items-center md:gap-x-16"
    >
      <svg className="pointer-events-none absolute inset-0 hidden size-full md:block" aria-hidden="true">
        {wires.map((w) => (
          <path
            key={w.key}
            d={w.d}
            fill="none"
            stroke={w.color}
            strokeWidth={w.faint ? 1 : 1.75}
            strokeDasharray={w.faint ? undefined : "3 4"}
            strokeLinecap="round"
            className={w.live ? "lg-flow" : undefined}
          />
        ))}
      </svg>

      <div className="relative flex flex-col gap-3">
        {clients.length === 0 ? (
          <p className="lg-hint m-0 rounded-xl border border-dashed border-line-strong p-3 text-center">{t.noTraffic}</p>
        ) : (
          clients.map((client) => {
            const meta = harnessMeta(client);
            const latest = latestOf(client);
            return (
              <div
                key={client}
                data-client={client}
                className="flex items-center gap-3 rounded-xl border border-line bg-surface px-3 py-2.5 md:block md:text-center"
              >
                <HarnessLogo id={client} size={22} className="md:mx-auto" />
                <div className="min-w-0 md:contents">
                  <div className="flex items-center gap-1.5 text-[13px] font-medium text-fg md:mt-1 md:justify-center">
                    <span className="size-2 shrink-0 rounded-full" style={{ background: meta.color }} />
                    <span className="truncate">{meta.label}</span>
                  </div>
                  {latest && (
                    <div className="lg-num truncate text-[11.5px] text-fg-3">
                      {latest.latest.route && latest.latest.route !== "unknown" ? `${t.short[latest.latest.route]} · ` : ""}
                      {latest.provider}
                    </div>
                  )}
                </div>
              </div>
            );
          })
        )}
      </div>

      <div
        data-node="gateway"
        className="relative mx-auto flex w-full max-w-[200px] flex-col items-center rounded-2xl border-2 border-fg bg-surface px-4 py-4 text-center"
      >
        <LiftgateMark size={34} />
        <div className="mt-1.5 text-[14px] font-semibold text-fg">Liftgate</div>
        <div className="lg-num text-[11.5px] text-fg-3">{host}</div>
        <span className="mt-2 rounded-full bg-fg px-2.5 py-0.5 text-[11px] font-medium text-canvas">{mode}</span>
      </div>

      <ul className="relative m-0 flex list-none flex-col gap-2 p-0">
        {providers.map((p) => {
          const stats = perProvider.get(p.id);
          const readiness = providerReadiness(p);
          return (
            <li
              key={p.id}
              data-provider={p.id}
              className={cn(
                "flex min-w-0 items-center gap-2.5 rounded-xl border bg-surface px-3 py-2",
                stats?.live ? "border-fg" : "border-line",
                !p.enabled && "border-dashed",
              )}
            >
              <span
                className={cn("size-2.5 shrink-0 rounded-full border", stats?.live ? "border-fg bg-fg" : "border-fg-4")}
                aria-hidden="true"
              />
              <ProviderLogo provider={p} size={18} className={cn(!p.enabled && "opacity-50 grayscale")} />
              <span className={cn("shrink-0 text-[13px] font-semibold", p.enabled ? "text-fg" : "text-fg-3")}>{p.id}</span>
              <code className="lg-num hidden min-w-0 truncate rounded bg-sunken px-1.5 py-0.5 text-[11.5px] text-fg-2 lg:inline">
                {p.default_model}
              </code>
              {p.active && (
                <span className="lg-pill shrink-0" data-tone="accent">
                  {m.providers.isDefault}
                </span>
              )}
              <span
                className={cn(
                  "ml-auto shrink-0 whitespace-nowrap text-[12px]",
                  stats?.live
                    ? "font-medium text-fg"
                    : readiness === "missing_credentials"
                      ? "text-warn"
                      : readiness === "disabled"
                        ? "text-fg-4"
                        : "text-fg-3",
                )}
              >
                {stats?.live
                  ? t.state.live
                  : readiness === "missing_credentials"
                    ? t.state.missing
                    : readiness === "disabled"
                      ? t.state.disabled
                      : stats
                        ? t.times(stats.count)
                        : t.state.idle}
              </span>
            </li>
          );
        })}
      </ul>
    </div>
  );
}
