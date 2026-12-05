import type * as React from "react";
import { useMemo, useState } from "react";
import { X } from "lucide-react";
import { Card, EmptyState, Segmented } from "@/components/ui";
import { formatDurationMs } from "@/lib/format";
import { useI18n } from "@/lib/i18n";
import { cn } from "@/lib/utils";
import type { Address } from "@/types/scheduler";
import { groupColor, isMechanic, isOutcome, isProblem, outcomeTone, reasonsOf, runDurations, type SchedulerEvent, type Wheel } from "./model";

const TONE_TEXT = { ok: "text-ok", neutral: "text-fg-2", warn: "text-warn", err: "text-err" } as const;
const where = (a: Address) => `L${a[0]} #${a[1]}`;

function groupOf(id: string): string {
  return id.startsWith("quota/") ? "quota" : id;
}

/** Recent events, newest first: results by default, only failures or every wheel move on request. */
export function Activity({
  wheel,
  focus,
  onSelect,
  labelOf,
  timeOf,
}: {
  wheel: Wheel;
  focus: string;
  /** A row was chosen: select its job and replay its move, if it has one. */
  onSelect: (event: SchedulerEvent) => void;
  labelOf: (id: string) => string;
  timeOf: (ms: number) => string;
}): React.JSX.Element {
  const { m } = useI18n();
  const t = m.scheduler;
  const [mode, setMode] = useState<"results" | "failures" | "all">("results");
  const [only, setOnly] = useState("");
  const durations = useMemo(() => runDurations(wheel.events), [wheel.events]);
  const filter = only && wheel.jobs[only] ? only : "";
  const shown = (e: SchedulerEvent): boolean =>
    mode === "failures" ? outcomeTone(e.kind) === "err" : mode === "all" || !isMechanic(e.kind);
  const rows = wheel.events
    .filter((e) => shown(e) && (!filter || e.id === filter))
    .slice(-80)
    .reverse();
  const chip = filter || focus;
  return (
    <Card
      title={t.activity.title}
      flush
      actions={
        <div className="flex flex-wrap items-center gap-2">
          {chip && (
            <button
              type="button"
              className="lg-tag inline-flex items-center gap-1"
              aria-pressed={filter !== ""}
              onClick={() => setOnly(filter ? "" : focus)}
              title={filter ? t.activity.clear : undefined}
            >
              {t.activity.only(labelOf(chip))}
              {filter && <X className="size-3" aria-hidden="true" />}
            </button>
          )}
          <Segmented
            value={mode}
            onChange={setMode}
            ariaLabel={t.activity.title}
            options={[
              { value: "results", label: t.activity.results },
              { value: "failures", label: t.activity.failures },
              { value: "all", label: t.activity.all },
            ]}
          />
        </div>
      }
    >
      {rows.length === 0 ? (
        <EmptyState title={mode === "failures" ? t.activity.noFailures : t.activity.empty} />
      ) : (
        <ul className="m-0 max-h-[440px] list-none overflow-y-auto p-0">
          {rows.map((e) => {
            const outcome = isOutcome(e.kind);
            const tone = outcomeTone(e.kind);
            const moved = e.from || e.to;
            const duration = durations.get(e.seq);
            const why = outcome && isProblem(e.kind) ? reasonsOf(e.details) : [];
            const detail = (e.details?.targets ?? []).map(({ target, outcome: code }) => `${target} ${t.term(code)}`).join(" · ");
            return (
              <li key={e.seq} className="border-t border-line first:border-t-0">
                <button
                  type="button"
                  onClick={() => onSelect(e)}
                  title={moved ? t.activity.replay : undefined}
                  className={cn(
                    "grid w-full grid-cols-[4.25rem_minmax(0,1fr)_auto] items-center gap-3 px-4 py-2 text-left text-[12.5px] transition-colors hover:bg-hover sm:grid-cols-[4.75rem_minmax(7rem,13rem)_minmax(0,1fr)_auto]",
                    e.id !== "" && e.id === focus && "bg-hover",
                  )}
                >
                  <span className="lg-num text-[11.5px] text-fg-4">{timeOf(e.at)}</span>
                  <span className="flex min-w-0 items-center gap-2">
                    <span className="size-2 shrink-0 rounded-full" style={{ background: groupColor(groupOf(e.id)) }} />
                    <span className="truncate text-fg-2">{e.id ? labelOf(e.id) : "—"}</span>
                  </span>
                  <span className="flex min-w-0 items-baseline gap-2">
                    <span className={cn("shrink-0", outcome ? TONE_TEXT[tone] : "text-fg-3")}>{t.term(e.kind)}</span>
                    {detail && <span className="hidden truncate text-fg-3 sm:inline">{detail}</span>}
                  </span>
                  <span className="lg-num hidden whitespace-nowrap text-[11.5px] text-fg-4 sm:inline">
                    {duration !== undefined
                      ? formatDurationMs(duration)
                      : moved
                        ? [e.from && where(e.from), e.to && where(e.to)].filter(Boolean).join(" → ")
                        : ""}
                  </span>
                  {why.length > 0 && (
                    <span className={cn("col-span-full -mt-1 pl-[5rem] text-[12px] [overflow-wrap:anywhere] sm:pl-[5.5rem]", TONE_TEXT[tone])}>
                      {why.map(t.reason).join(" · ")}
                    </span>
                  )}
                </button>
              </li>
            );
          })}
        </ul>
      )}
    </Card>
  );
}
