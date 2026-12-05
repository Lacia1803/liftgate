import type * as React from "react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { CircleAlert, Settings2 } from "lucide-react";
import { Activity } from "@/components/scheduler/Activity";
import { JobList, useJobLabel } from "@/components/scheduler/JobList";
import { groupColor, isProblem, type JobRow, outcomeTone, reasonsOf, type SchedulerEvent } from "@/components/scheduler/model";
import { type Replay, WheelBars } from "@/components/scheduler/WheelBars";
import { WheelSettings } from "@/components/scheduler/WheelSettings";
import { Button, Card, Loading, Note } from "@/components/ui";
import { useGateway } from "@/hooks/gateway";
import { errorMessage } from "@/lib/api";
import { useI18n } from "@/lib/i18n";
import { cn } from "@/lib/utils";
import type { Edit, SchedulerReport } from "@/types/scheduler";

/** A report, when it arrived (`performance.now()`), and the wall clock at scheduler time 0. */
type Sample = { report: SchedulerReport; received: number; base: number };

const POLL_MS = 2500;
/** Between polls the clock runs on locally, but never further than this past the last report. */
const MAX_EXTRAPOLATION_MS = 3500;

export function SchedulerView(): React.JSX.Element {
  const { client } = useGateway();
  const { m, locale } = useI18n();
  const t = m.scheduler;
  const labelOf = useJobLabel();
  const [sample, setSample] = useState<Sample | null>(null);
  const [error, setError] = useState("");
  const [clock, setClock] = useState(0);
  const [focus, setFocus] = useState("");
  const [replay, setReplay] = useState<Replay | null>(null);
  useEffect(() => {
    if (!replay) return;
    const timer = window.setTimeout(() => setReplay(null), 3500);
    return () => window.clearTimeout(timer);
  }, [replay]);
  const [settingsOpen, setSettingsOpen] = useState(false);
  /** Bumped by every save, so a poll that started earlier cannot overwrite its answer. */
  const serial = useRef(0);

  const publish = useCallback((report: SchedulerReport) => {
    const received = performance.now();
    setSample({ report, received, base: Date.now() - report.now });
    setClock(received);
    setError("");
  }, []);

  useEffect(() => {
    setSample(null);
    setFocus("");
    let pending = false;
    const poll = async () => {
      if (document.hidden || pending) return;
      pending = true;
      const version = serial.current;
      try {
        const report = await client.scheduler();
        if (version === serial.current) publish(report);
      } catch (e) {
        if (version === serial.current) setError(errorMessage(e));
      } finally {
        pending = false;
      }
    };
    void poll();
    const timer = window.setInterval(poll, POLL_MS);
    const frame = window.setInterval(() => {
      if (!document.hidden) setClock(performance.now());
    }, 250);
    document.addEventListener("visibilitychange", poll);
    return () => {
      serial.current++;
      window.clearInterval(timer);
      window.clearInterval(frame);
      document.removeEventListener("visibilitychange", poll);
    };
  }, [client, publish]);

  const save = useCallback(
    async (edit: Edit) => {
      const version = ++serial.current;
      const report = await client.scheduler(edit);
      if (version === serial.current) publish(report);
    },
    [client, publish],
  );

  const formatter = useMemo(
    () => new Intl.DateTimeFormat(locale, { hour: "2-digit", minute: "2-digit", second: "2-digit", hour12: false }),
    [locale],
  );
  const base = sample?.base ?? 0;
  const timeOf = useCallback(
    (ms: number) => (Number.isFinite(base + ms) && Math.abs(base + ms) <= 8.64e15 ? formatter.format(base + ms) : "—"),
    [formatter, base],
  );

  if (!sample) {
    return <Card>{error ? <Note tone="err" icon={<CircleAlert />}>{error}</Note> : <Loading label={t.connecting} />}</Card>;
  }

  const { report } = sample;
  const { wheel, invalid, warmup, demo } = report;
  const { tick_ms, slots, concurrency } = wheel.config;
  // Why edits are off, if they are.
  const readOnly = invalid ? t.invalid : demo === true ? t.readOnly : null;
  const time = report.now + (error ? 0 : Math.min(Math.max(clock - sample.received, 0), MAX_EXTRAPOLATION_MS));
  const tick = Math.max(wheel.cursor, time / tick_ms);
  const rows: JobRow[] = Object.entries(wheel.jobs).sort(
    ([a, x], [b, y]) => (x.due ?? Infinity) - (y.due ?? Infinity) || a.localeCompare(b),
  );
  const focused = wheel.jobs[focus];
  const focusWhy = focused && isProblem(focused.last) ? reasonsOf(focused.details) : [];
  const groups = [...new Set(rows.map(([, j]) => j.group))];
  const failing = rows.some(([, j]) => outcomeTone(j.last) === "err");

  const select = (event: SchedulerEvent) => {
    if (event.id && wheel.jobs[event.id]) setFocus(event.id);
    // Events from before a tick or slot change point at slots that no longer exist.
    const current = event.seq >= (wheel.geometry_seq ?? 0);
    if (current && (event.from || event.to)) setReplay({ key: event.seq, id: event.id, from: event.from, to: event.to });
  };

  return (
    <>
      {error && (
        <Note tone="warn" icon={<CircleAlert />}>
          {t.disconnected} {error}
        </Note>
      )}
      {invalid && (
        <Note tone="err" icon={<CircleAlert />}>
          {t.invalid}
        </Note>
      )}
      {!warmup && <Note>{t.warmupOff}</Note>}

      <Card
        title={t.wheel.title}
        sub={t.wheel.sub(wheel.levels ?? 0, slots, t.span(tick_ms), concurrency)}
        actions={
          <Button
            icon
            size="sm"
            variant="ghost"
            aria-label={t.wheel.settings}
            title={readOnly ?? t.wheel.settings}
            disabled={readOnly !== null}
            onClick={() => setSettingsOpen(true)}
          >
            <Settings2 />
          </Button>
        }
      >
        {wheel.levels === undefined ? (
          <p className="lg-hint m-0">{t.wheel.upgrade}</p>
        ) : (
          <WheelBars
            wheel={wheel}
            tick={tick}
            focus={focus}
            onFocus={setFocus}
            replay={replay}
            labelOf={labelOf}
          />
        )}
        <div className="mt-2 flex min-h-5 flex-wrap items-center gap-x-4 gap-y-1 text-[11.5px] text-fg-3">
          {focused ? (
            <>
              <span className="inline-flex items-center gap-1.5 font-medium text-fg-2">
                <span className="size-2 rounded-full" style={{ background: groupColor(focused.group) }} />
                {labelOf(focus)}
              </span>
              {focused.bucket && focused.due !== null && (
                <span className="lg-num">
                  {t.wheel.focus(`L${focused.bucket[0]} #${focused.bucket[1]}`, t.jobs.in(t.span(focused.due - time)))}
                </span>
              )}
              {focused.last && isProblem(focused.last) && (
                <span className={cn("min-w-0", outcomeTone(focused.last) === "err" ? "text-err" : "text-warn")}>
                  {t.term(focused.last)}
                  {focusWhy[0] && ` · ${t.reason(focusWhy[0])}`}
                </span>
              )}
            </>
          ) : (
            <>
              {groups.map((group) => (
                <span key={group} className="inline-flex items-center gap-1.5">
                  <span className="size-2 rounded-full" style={{ background: groupColor(group) }} />
                  {t.term(group)}
                </span>
              ))}
              <span className="inline-flex items-center gap-1.5">
                <span className="size-2.5 rounded-[2px] border border-accent-solid bg-accent-soft" />
                {t.wheel.cursor}
              </span>
              {failing && (
                <span className="inline-flex items-center gap-1.5">
                  <span className="size-2 rounded-full bg-err-solid" />
                  {t.wheel.failing}
                </span>
              )}
            </>
          )}
        </div>
      </Card>

      <div className="grid items-start gap-4 xl:grid-cols-[minmax(0,1.1fr)_minmax(0,1fr)]">
        <JobList
          report={report}
          rows={rows}
          time={time}
          focus={focus}
          setFocus={setFocus}
          timeOf={timeOf}
          readOnly={readOnly}
          onSave={save}
        />
        <Activity wheel={wheel} focus={focus} onSelect={select} labelOf={labelOf} timeOf={timeOf} />
      </div>

      <WheelSettings
        open={settingsOpen}
        onOpenChange={setSettingsOpen}
        geometry={{ tick_ms, slots, concurrency }}
        onSave={save}
      />
    </>
  );
}
