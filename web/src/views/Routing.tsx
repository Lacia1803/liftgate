import type * as React from "react";
import { useMemo } from "react";
import { ArrowRight, ExternalLink } from "lucide-react";
import { HarnessLogo, ProviderLogo } from "@/components/Brand";
import { CodeBlock } from "@/components/CodeBlock";
import { clientOf, isLive, type RouteSource, type Routed, routeCounts, traffic } from "@/components/providers/model";
import { RouteMap } from "@/components/routing/RouteMap";
import { Card, Dot, EmptyState } from "@/components/ui";
import { useGateway } from "@/hooks/gateway";
import { harnessMeta } from "@/lib/harness";
import { useI18n } from "@/lib/i18n";
import { sortProviders } from "@/lib/provider";
import { cn } from "@/lib/utils";

const ORCHESTRATION_ISSUE = "https://github.com/acking-you/liftgate/issues/38";

function useReason(): (task: Routed) => string {
  const { m } = useI18n();
  const r = m.providers.route.reason;
  return (task) => {
    const route: RouteSource | undefined = task.route;
    switch (route) {
      case "path":
        return r.path(task.provider_id);
      case "header":
        return r.header;
      case "session_pin":
        return r.session_pin(task.provider_id);
      case "default":
        return r.default;
      case "unknown":
      case undefined:
        return "";
    }
  };
}

function Stat({ value, label }: { value: number; label: string }): React.JSX.Element {
  return (
    <div className="flex min-w-12 flex-col-reverse gap-1">
      <dt className="text-[11.5px] text-fg-3">{label}</dt>
      <dd className="lg-num m-0 text-[22px] leading-none font-semibold text-fg">{value}</dd>
    </div>
  );
}

export function RoutingView(): React.JSX.Element {
  const { client, snapshot } = useGateway();
  const { m } = useI18n();
  const t = m.providers;
  const r = t.route;
  const reason = useReason();
  const providers = useMemo(() => sortProviders(snapshot?.providers ?? []), [snapshot?.providers]);
  const routed = useMemo(
    () => traffic(snapshot?.active_tasks ?? [], snapshot?.recent_tasks ?? []),
    [snapshot?.active_tasks, snapshot?.recent_tasks],
  );
  const active = providers.find((p) => p.active);
  if (!active) return <Card><EmptyState title={m.shell.views.routing} hint={t.noProviders} /></Card>;

  const origin = client.origin;
  const host = (() => {
    try {
      return new URL(origin).host;
    } catch {
      return origin;
    }
  })();
  const mode = t.optModes[snapshot?.optimization_mode ?? "optimized"];
  const latest = routed[0];
  const counts = routeCounts(routed);
  const now = snapshot?.generated_at_unix_ms ?? 0;
  const failed = routed.filter((task) => task.phase === "failed").length;
  const sdkSnippet = `# OpenAI SDK / Codex-compatible clients
export OPENAI_BASE_URL="${origin}/p/${active.id}/v1"
# Anthropic SDK / Claude-compatible clients
export ANTHROPIC_BASE_URL="${origin}/p/${active.id}"

# Launchers: one session on a provider, nothing global changes
lg cx -P openai
lg cc -P anthropic@passthrough
lg oc --provider gemini --opt passthrough`;

  const rules: Array<[string, string, React.ReactNode]> = [
    [r.ruleNames[0] ?? "", r.ruleHints[0] ?? "", counts && r.times(counts.explicit)],
    [r.ruleNames[1] ?? "", r.ruleHints[1] ?? "", counts && r.times(counts.session_pin)],
    [r.ruleNames[2] ?? "", r.ruleHints[2] ?? "", counts && r.times(counts.default)],
  ];

  return (
    <>
      <div className="flex flex-wrap items-center justify-between gap-2 px-1">
        <p className="m-0 inline-flex items-center gap-2 text-[12.5px] text-fg-3">
          <Dot tone="ok" live />
          {r.live}
        </p>
        <a className="lg-btn" data-size="sm" href="#/providers">
          {t.routes.manage}
        </a>
      </div>

      <section className="lg-card">
        <div className="lg-card-body flex flex-col gap-5">
          <div>
            <p className="m-0 flex flex-wrap items-center gap-2 text-[14px] font-semibold text-fg">
              {r.defaultTo}
              <ArrowRight className="size-3.5 text-fg-4" aria-hidden="true" />
              <ProviderLogo provider={active} size={18} />
              <span className="lg-num">{active.id}</span>
              <span className="font-normal text-fg-3">· {mode}</span>
            </p>
            <p className="m-0 mt-1 text-[12.5px] text-fg-3">{r.rule}</p>
          </div>

          <RouteMap providers={providers} tasks={routed} host={host} mode={mode} />

          <div className="flex flex-wrap items-end justify-between gap-x-8 gap-y-3 border-t border-line pt-4">
            <p className="m-0 max-w-[62ch] text-[13.5px] text-fg">
              {latest
                ? r.latest(harnessMeta(clientOf(latest)).label, latest.provider_id, reason(latest))
                : r.noTraffic}
            </p>
            <dl className="m-0 flex gap-6">
              <Stat value={routed.length} label={r.stats.requests} />
              <Stat value={routed.filter(isLive).length} label={r.stats.live} />
              <Stat value={failed} label={r.stats.failed} />
            </dl>
          </div>

          {routed.length > 0 && (
            <div className="border-t border-line pt-4">
              <h3 className="lg-section-title">{r.recent}</h3>
              <ol className="m-0 flex list-none flex-col gap-2 p-0">
                {routed.slice(0, 6).map((task) => {
                  const who = harnessMeta(clientOf(task));
                  const why = reason(task);
                  return (
                    <li key={task.task_id} className="flex min-w-0 items-center gap-2 text-[12.5px] text-fg-2">
                      <Dot tone={isLive(task) ? "accent" : task.phase === "failed" ? "err" : "ok"} live={isLive(task)} />
                      <HarnessLogo id={clientOf(task)} size={15} />
                      <span className="shrink-0 font-medium text-fg">{who.label}</span>
                      <ArrowRight className="size-3 shrink-0 text-fg-4" aria-hidden="true" />
                      <span className="lg-num shrink-0">{task.provider_id}</span>
                      {why && <span className="min-w-0 truncate text-fg-3">· {why}</span>}
                      <span className="lg-num ml-auto shrink-0 text-[11.5px] text-fg-4">
                        {now > 0 ? r.ago(Math.max(0, now - task.started_at_unix_ms)) : ""}
                      </span>
                    </li>
                  );
                })}
              </ol>
            </div>
          )}
        </div>
      </section>

      <Card title={r.rules} sub={counts ? r.window(routed.length) : undefined} flush>
        <ol className="m-0 list-none p-0">
          {rules.map(([name, hint, count], i) => (
            <li key={name} className="flex items-center gap-4 border-t border-line px-5 py-3 first:border-t-0">
              <span className="lg-num grid size-6 shrink-0 place-items-center rounded-full bg-sunken text-[11.5px] text-fg-3">{i + 1}</span>
              <span className="min-w-0 flex-1">
                <span className="flex items-center gap-2 text-[13px] font-medium text-fg">
                  {name}
                  {i === 2 && (
                    <span className="inline-flex items-center gap-1.5 font-normal text-fg-2">
                      <ProviderLogo provider={active} size={14} />
                      <span className="lg-num">{active.id}</span>
                    </span>
                  )}
                </span>
                <span className="block text-[12px] text-fg-3">{hint}</span>
              </span>
              {count !== null && <span className={cn("lg-num shrink-0 text-[12.5px] text-fg-2")}>{count}</span>}
            </li>
          ))}
        </ol>
        <p className="lg-hint m-0 border-t border-line px-5 py-3 [overflow-wrap:anywhere]">
          {t.routes.planned(
            <a className="inline-flex items-center gap-1 text-accent underline" href={ORCHESTRATION_ISSUE} target="_blank" rel="noreferrer">
              #38 <ExternalLink className="size-3" />
            </a>,
          )}
        </p>
      </Card>

      <Card title={t.sdkTitle} sub={t.sdkSub}>
        <CodeBlock code={sdkSnippet} language="sh" maxHeight={null} />
      </Card>
    </>
  );
}
