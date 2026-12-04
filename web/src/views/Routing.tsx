import type * as React from "react";
import { ExternalLink } from "lucide-react";
import { CodeBlock } from "@/components/CodeBlock";
import { Card, Disclosure, EmptyState, Pill, ProviderBadge } from "@/components/ui";
import { useGateway } from "@/hooks/gateway";
import { useI18n } from "@/lib/i18n";
import { providerReadiness } from "@/lib/provider";

const ORCHESTRATION_ISSUE = "https://github.com/acking-you/liftgate/issues/38";

export function RoutingView(): React.JSX.Element {
  const { client, snapshot } = useGateway();
  const { m } = useI18n();
  const t = m.providers;
  const active = snapshot?.providers?.find((p) => p.active);
  if (!active) return <Card><EmptyState title={m.shell.views.routing} hint={t.noProviders} /></Card>;
  const origin = client.origin;
  const sdkProvider = active.id;
  const sdkSnippet = `# OpenAI SDK / Codex-compatible clients
export OPENAI_BASE_URL="${origin}/p/${sdkProvider}/v1"
# Anthropic SDK / Claude-compatible clients
export ANTHROPIC_BASE_URL="${origin}/p/${sdkProvider}"

# Launchers: one session on a provider, nothing global changes
lg cx -P openai
lg cc -P anthropic@passthrough
lg oc --provider gemini --opt passthrough`;

  return (
    <>
      <Card className="min-w-0" title={t.routes.title} sub={t.routes.sub} actions={<a className="lg-btn" href="#/providers">{t.routes.manage}</a>}>
        <div className="flex flex-col gap-3">
          <div className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-line bg-surface-2/40 px-3 py-2">
            <span className="inline-flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1">
              <code className="lg-num text-[12.5px] font-semibold text-fg" title={t.routes.defaultRouteHint}>
                {t.routes.defaultRoute}
              </code>
              <span className="text-fg-4" aria-hidden="true">
                →
              </span>
              <ProviderBadge id={active.id} className="text-[13px] font-medium text-fg" />
              <span className="lg-num truncate text-[12px] text-fg-3">{active.default_model}</span>
            </span>
            <Pill tone={providerReadiness(active) === "ready" ? "ok" : "warn"}>{t.status[providerReadiness(active)]}</Pill>
          </div>
          <Disclosure defaultOpen head={<span className="font-medium text-fg-2">{t.routes.order}</span>}>
            <ol className="m-0 flex list-none flex-col gap-2 p-0 pt-1 text-[12.5px] text-fg-2 [overflow-wrap:anywhere]">
              {t.routingSteps.map((step, idx) => (
                <li key={idx} className="flex gap-2.5">
                  <span className="lg-num flex size-5 shrink-0 items-center justify-center rounded-full bg-surface-2 text-[11px] text-fg-3">
                    {idx + 1}
                  </span>
                  <span className="min-w-0">{step(<code>-P &lt;id&gt;</code>)}</span>
                </li>
              ))}
            </ol>
            <p className="lg-hint m-0 mt-2.5 [overflow-wrap:anywhere]">
              {t.routes.planned(
                <a className="inline-flex items-center gap-1 text-accent-fg underline" href={ORCHESTRATION_ISSUE} target="_blank" rel="noreferrer">
                  #38 <ExternalLink className="size-3" />
                </a>,
              )}
            </p>
          </Disclosure>
        </div>
      </Card>
      <Card title={t.sdkTitle} sub={t.sdkSub}>
        <CodeBlock code={sdkSnippet} language="sh" maxHeight={null} />
      </Card>
    </>
  );
}
