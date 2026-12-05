import type * as React from "react";
import { useEffect, useRef, useState } from "react";
import { ChevronRight } from "lucide-react";
import { Button, Card, Dot, Segmented, Switch, Tag } from "@/components/ui";
import { useGateway } from "@/hooks/gateway";
import { errorMessage } from "@/lib/api";
import { useI18n } from "@/lib/i18n";
import { cn } from "@/lib/utils";
import type { Details, Edit, Policy, SchedulerReport } from "@/types/scheduler";
import { deadlineKind, isProblem, type Job, type JobRow, jobState, outcomeTone, progress, reasonsOf } from "./model";

const TONE_TEXT = { ok: "text-fg-3", neutral: "text-fg-3", warn: "text-warn", err: "text-err" } as const;

/** Per-target statuses saved by the updater, in the scheduler's vocabulary. */
const TARGET_STATUS: Readonly<Record<string, string>> = {
  update_available: "available",
  not_installed: "missing",
  skipped: "update_skipped",
};

export function useJobLabel(): (id: string) => string {
  const { m } = useI18n();
  const t = m.scheduler;
  return (id) => (id.startsWith("quota/") ? `${t.term("quota")} · ${id.slice(6)}` : t.term(id));
}

/** Per-target results in words; reasons are shown on their own. */
function targetsText(details: Details | null | undefined, term: (code: string) => string): string {
  return (details?.targets ?? []).map(({ target, outcome }) => `${target} ${term(outcome)}`).join(" · ");
}

/** Why the last run failed or was deferred, in full. */
function Why({ tone, lines }: { tone: ReturnType<typeof outcomeTone>; lines: readonly string[] }): React.JSX.Element {
  const { m } = useI18n();
  const t = m.scheduler;
  return (
    <div className={cn("rounded-lg px-3 py-2", tone === "err" ? "bg-err-soft text-err" : "bg-warn-soft text-warn")}>
      <span className="text-[11px] font-medium opacity-80">{t.jobs.why}</span>
      {lines.map((line) => (
        <p key={line} className="m-0 mt-0.5 text-[12.5px] [overflow-wrap:anywhere]">
          {t.reason(line)}
        </p>
      ))}
    </div>
  );
}

function NextRun({ job, time }: { job: Job; time: number }): React.JSX.Element {
  const { m } = useI18n();
  const t = m.scheduler;
  const state = jobState(job);
  if (state !== "waiting" || job.due === null) {
    return <span className={cn("text-[12px]", state === "running" ? "text-accent" : "text-fg-3")}>{t.jobs.state[state]}</span>;
  }
  const kind = deadlineKind(job);
  const ratio = progress(job, time) ?? 0;
  return (
    <span className="flex min-w-0 flex-col gap-1">
      <span className="lg-num truncate text-[12px] text-fg-2">
        {kind && <span className="mr-1.5 text-fg-4">{t.jobs.kind[kind]}</span>}
        {t.jobs.in(t.span(job.due - time))}
      </span>
      <span className="block h-[3px] overflow-hidden rounded-full bg-line" aria-hidden="true">
        <span className="block h-full rounded-full bg-accent-solid" style={{ width: `${ratio * 100}%` }} />
      </span>
    </span>
  );
}

function PolicyEditor({
  id,
  job,
  siblings,
  overridden,
  readOnly,
  onSave,
  summary,
}: {
  id: string;
  job: Job;
  /** Schedule in words, shown beside the enable switch. */
  summary: React.ReactNode;
  /** Jobs that follow their group's default, this one included. */
  siblings: number;
  overridden: boolean;
  /** Why edits are off, if they are. */
  readOnly: string | null;
  onSave: (edit: Edit) => Promise<void>;
}): React.JSX.Element {
  const { m } = useI18n();
  const t = m.scheduler;
  const fleet = id === "auto-update";
  // Session cleanup frees the idle sessions upgrades wait for: always on, at least hourly.
  const essential = id === "session-cleanup";
  const policy = job.policy;
  const [scope, setScope] = useState<"task" | "group">(fleet || overridden ? "task" : "group");
  const [period, setPeriod] = useState(String(policy.period_secs));
  const [jitter, setJitter] = useState(String(policy.jitter_secs));
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState("");
  useEffect(() => {
    setPeriod(String(policy.period_secs));
    setJitter(String(policy.jitter_secs));
  }, [policy.period_secs, policy.jitter_secs]);

  const min = fleet ? 300 : 15;
  const max = essential ? 3600 : 86400;
  const p = Number(period);
  const j = Number(jitter);
  const valid =
    Number.isInteger(p) && p >= min && p <= max && Number.isInteger(j) && j >= 0 && j <= Math.min(p, 3600) && (!essential || p + j <= 3600);
  const dirty = p !== policy.period_secs || j !== policy.jitter_secs;
  const submit = async (edit: Edit) => {
    setSaving(true);
    setError("");
    try {
      await onSave(edit);
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setSaving(false);
    }
  };
  // A job with its own override only ever edits itself, even if it gained one while open.
  const target = fleet || overridden ? "task" : scope;
  const apply = (next: Policy) =>
    submit(target === "group" ? { type: "group", id: job.group, policy: next } : { type: "task", id, policy: next });
  const locked = readOnly !== null || saving;
  return (
    <form
      className="flex flex-col gap-3"
      title={readOnly ?? undefined}
      onSubmit={(e) => {
        e.preventDefault();
        if (valid && dirty) void apply({ ...policy, period_secs: p, jitter_secs: j });
      }}
    >
      <div className="flex items-start justify-between gap-3">
        <div className="min-w-0">{summary}</div>
        <Switch
          checked={policy.enabled}
          disabled={locked || essential}
          label={t.editor.enabled}
          onChange={(enabled) => void apply({ ...policy, enabled })}
        />
      </div>
      {!fleet && !overridden && siblings > 1 && (
        <Segmented
          value={scope}
          onChange={setScope}
          ariaLabel={t.editor.scopeTask}
          options={[
            { value: "task", label: t.editor.scopeTask },
            { value: "group", label: t.editor.scopeGroup(t.term(job.group), siblings) },
          ]}
        />
      )}
      <div className="flex flex-wrap items-end gap-x-3 gap-y-2">
        <label className="flex flex-col">
          <span className="lg-label">{t.editor.period}</span>
          <input
            className="lg-input lg-num w-24"
            type="number"
            inputMode="numeric"
            min={min}
            max={max}
            value={period}
            disabled={locked}
            onChange={(e) => setPeriod(e.target.value)}
          />
        </label>
        <label className="flex flex-col">
          <span className="lg-label">{t.editor.jitter}</span>
          <input
            className="lg-input lg-num w-24"
            type="number"
            inputMode="numeric"
            min={0}
            max={3600}
            value={jitter}
            disabled={locked}
            onChange={(e) => setJitter(e.target.value)}
          />
        </label>
        <Button type="submit" size="sm" variant="primary" disabled={locked || !dirty || !valid}>
          {saving ? t.editor.saving : t.editor.save}
        </Button>
        {overridden && (
          <Button size="sm" variant="ghost" disabled={locked} onClick={() => void submit({ type: "reset", id })}>
            {fleet ? t.editor.resetFleet : t.editor.reset}
          </Button>
        )}
      </div>
      {essential && <p className="lg-hint m-0">{t.editor.essential}</p>}
      {dirty && !valid && <p className="lg-hint m-0 text-warn">{t.editor.range(min, max)}</p>}
      {error && (
        <p className="m-0 text-[12px] text-err" role="alert">
          {error}
        </p>
      )}
    </form>
  );
}

function FleetDetails({ report }: { report: SchedulerReport }): React.JSX.Element | null {
  const { snapshot } = useGateway();
  const { m, locale } = useI18n();
  const t = m.scheduler;
  const stats = report.updates;
  const targets = snapshot?.auto_update?.targets ?? [];
  return (
    <>
      {stats && (
        <dl className="m-0 grid grid-cols-3 gap-2" title={t.jobs.statsHint}>
          {(["attempts", "deferred", "updated_targets"] as const).map((key) => (
            <div key={key} className="rounded-md border border-line px-2.5 py-1.5">
              <dt className="text-[11px] text-fg-4">{t.jobs.stats[key === "updated_targets" ? "updated" : key]}</dt>
              <dd className="lg-num m-0 text-[14px] font-medium text-fg">{stats[key]}</dd>
            </div>
          ))}
        </dl>
      )}
      {targets.length > 0 && (
        <div>
          <p className="lg-label m-0">{t.jobs.targets}</p>
          <ul className="m-0 grid list-none grid-cols-[auto_minmax(0,1fr)_auto] gap-x-3 gap-y-1 p-0 text-[12px]">
            {targets.map((row) => {
              const code = TARGET_STATUS[row.last_status] ?? row.last_status;
              return (
                <li key={row.target} className="contents">
                  <span className="lg-num text-fg-2">{row.target}</span>
                  <span className={row.enabled ? TONE_TEXT[outcomeTone(code)] : "text-fg-4"}>
                    {!row.enabled ? t.jobs.targetOff : row.last_check_unix_ms ? t.term(code) : t.jobs.neverChecked}
                  </span>
                  <span className="lg-num text-fg-4">
                    {row.last_check_unix_ms
                      ? new Date(row.last_check_unix_ms).toLocaleTimeString(locale, { hour12: false })
                      : ""}
                  </span>
                </li>
              );
            })}
          </ul>
        </div>
      )}
      <p className="lg-hint m-0">{t.jobs.gate}</p>
    </>
  );
}

function JobPanel({
  id,
  job,
  report,
  timeOf,
  readOnly,
  onSave,
}: {
  id: string;
  job: Job;
  report: SchedulerReport;
  timeOf: (ms: number) => string;
  /** Why edits are off, if they are. */
  readOnly: string | null;
  onSave: (edit: Edit) => Promise<void>;
}): React.JSX.Element {
  const { m } = useI18n();
  const t = m.scheduler;
  const { config, jobs } = report.wheel;
  const fleet = id === "auto-update";
  const overridden = config.overrides[id] !== undefined;
  const siblings = Object.entries(jobs).filter(([other, j]) => j.group === job.group && config.overrides[other] === undefined).length;
  const { period_secs, jitter_secs } = job.policy;
  const tone = outcomeTone(job.last);
  const why = isProblem(job.last) ? reasonsOf(job.details) : [];
  const targets = targetsText(job.details, t.term);
  return (
    <div className="@container border-t border-line bg-sunken px-4 py-4 text-[12.5px]">
      <div className="grid gap-x-6 gap-y-4 @3xl:grid-cols-[minmax(0,1.3fr)_minmax(0,1fr)]">
        <section className="flex min-w-0 flex-col gap-3">
          <PolicyEditor
            key={id}
            id={id}
            job={job}
            siblings={siblings}
            overridden={overridden}
            readOnly={readOnly}
            onSave={onSave}
            summary={
              <>
                <span className="mr-2 text-fg">
                  {job.policy.enabled
                    ? t.jobs.schedule(t.span(period_secs * 1000), jitter_secs ? t.span(jitter_secs * 1000) : null)
                    : t.jobs.state.paused}
                </span>
                <Tag>{overridden ? t.jobs.source.task : fleet ? t.jobs.source.fleet : t.jobs.source.group}</Tag>
                {job.due !== null && (
                  <span className="lg-num mt-1 block text-[12px] text-fg-3">
                    {t.jobs.next(timeOf(job.due))}
                    {job.bucket && ` · L${job.bucket[0]} #${job.bucket[1]}`}
                  </span>
                )}
              </>
            }
          />
          <p className="lg-hint m-0">{t.editor.note}</p>
        </section>
        <section className="flex min-w-0 flex-col gap-3">
          <div className="flex flex-col gap-1.5">
            <span className="flex flex-wrap items-baseline gap-x-2">
              <span className={cn("font-medium", job.last ? TONE_TEXT[tone] : "text-fg-3")}>
                {job.last ? t.term(job.last) : t.jobs.never}
              </span>
              {job.last_at != null && <span className="lg-num text-[12px] text-fg-4">{timeOf(job.last_at)}</span>}
            </span>
            {why.length > 0 && <Why tone={tone} lines={why} />}
            {targets && <span className="break-words text-fg-3">{targets}</span>}
            {!fleet && <span className="lg-num text-[12px] text-fg-4">{t.jobs.completed(job.completed)}</span>}
          </div>
          {fleet && <FleetDetails report={report} />}
        </section>
      </div>
    </div>
  );
}

/** Every scheduled job on one line; the selected one opens its schedule, editor and results. */
export function JobList({
  report,
  rows,
  time,
  focus,
  setFocus,
  timeOf,
  readOnly,
  onSave,
}: {
  report: SchedulerReport;
  rows: readonly JobRow[];
  time: number;
  focus: string;
  setFocus: (id: string) => void;
  timeOf: (ms: number) => string;
  /** Why edits are off, if they are. */
  readOnly: string | null;
  onSave: (edit: Edit) => Promise<void>;
}): React.JSX.Element {
  const { m } = useI18n();
  const t = m.scheduler;
  const labelOf = useJobLabel();
  const list = useRef<HTMLUListElement>(null);
  useEffect(() => {
    if (!focus) return;
    list.current?.querySelector(`[data-job="${CSS.escape(focus)}"]`)?.scrollIntoView({ block: "nearest", behavior: "smooth" });
  }, [focus]);
  const running = rows.filter(([, j]) => j.running !== null).length;
  const queued = rows.filter(([, j]) => j.queued).length;
  return (
    <Card title={t.jobs.title} sub={t.jobs.sub(rows.length, running, queued)} flush>
      <ul ref={list} className="m-0 list-none p-0">
        {rows.map(([id, job]) => {
          const open = id === focus;
          const state = jobState(job);
          const tone = outcomeTone(job.last);
          const why = isProblem(job.last) ? reasonsOf(job.details) : [];
          const targets = targetsText(job.details, t.term);
          return (
            <li key={id} data-job={id} className="scroll-mt-20 border-t border-line first:border-t-0">
              <button
                type="button"
                aria-expanded={open}
                onClick={() => setFocus(open ? "" : id)}
                className="grid w-full grid-cols-[auto_minmax(0,1fr)_minmax(6.5rem,9rem)_minmax(4.5rem,auto)_auto] items-center gap-3 px-4 py-2.5 text-left transition-colors hover:bg-hover aria-expanded:bg-hover"
              >
                <Dot tone={state === "running" ? "accent" : state === "paused" ? "neutral" : tone} live={state === "running"} />
                <span className="min-w-0">
                  <span className="block truncate text-[13px] font-medium text-fg">{labelOf(id)}</span>
                  {why.length > 0 && (
                    <span className={cn("block truncate text-[12px]", TONE_TEXT[tone])} title={why.map(t.reason).join("\n")}>
                      {t.reason(why[0] ?? "")}
                    </span>
                  )}
                </span>
                <NextRun job={job} time={time} />
                <span className={cn("truncate text-right text-[12px]", job.last ? TONE_TEXT[tone] : "text-fg-4")} title={targets || undefined}>
                  {job.last ? t.term(job.last) : "—"}
                </span>
                <ChevronRight
                  aria-hidden="true"
                  className={cn("size-3.5 text-fg-4 transition-transform duration-150", open && "rotate-90")}
                />
              </button>
              {open && <JobPanel id={id} job={job} report={report} timeOf={timeOf} readOnly={readOnly} onSave={onSave} />}
            </li>
          );
        })}
      </ul>
    </Card>
  );
}
