import type * as React from "react";
import { useState } from "react";
import { Card, Disclosure, EmptyState, Note, Segmented, SwitchRow } from "@/components/ui";
import { useGateway } from "@/hooks/gateway";
import { errorMessage } from "@/lib/api";
import { useI18n } from "@/lib/i18n";
import type { OptimizationMode, OptimizationPolicy } from "@/types/telemetry";

type SpillChoice = "auto" | "on" | "off";

/** Boolean optimization switches that are on (spill has its own three-way control). */
function enabledSwitches(policy: OptimizationPolicy): number {
  return [
    policy.prompt_distillation,
    policy.tool_virtualization,
    policy.code_mode_enhancements,
    policy.strip_billing_noise,
    policy.media_retention ?? false,
  ].filter(Boolean).length;
}

function spillChoice(policy: OptimizationPolicy): SpillChoice {
  if (policy.spill_truncation === true) return "on";
  if (policy.spill_truncation === false) return "off";
  return "auto";
}

export function OptimizationView(): React.JSX.Element {
  const { client, snapshot, refresh } = useGateway();
  const { m } = useI18n();
  const t = m.providers;
  const [flash, showFlash] = useState<{ tone: "ok" | "err"; text: string } | null>(null);
  const [busy, setBusy] = useState(false);
  const policy = snapshot?.optimization_policy;
  const optMode = snapshot?.optimization_mode ?? "optimized";
  if (!policy) return <Card><EmptyState title={m.shell.views.optimization} hint={m.shell.policyUnavailable} /></Card>;

  const applyOptimization = (update: Parameters<typeof client.setOptimizationPolicy>[0], label: string): void => {
    if (busy) return;
    setBusy(true);
    client
      .setOptimizationPolicy(update)
      .then(() => {
        refresh();
        showFlash({ tone: "ok", text: t.optApplied(label) });
      })
      .catch((err: unknown) => showFlash({ tone: "err", text: t.failed(errorMessage(err)) }))
      .finally(() => setBusy(false));
  };

  const togglePolicy = (patch: Partial<OptimizationPolicy>): void => {
    const next = { ...policy, ...patch };
    applyOptimization({ policy: next }, t.optModes.custom);
  };

  return (
    <>
      {flash && <Note tone={flash.tone}>{flash.text}</Note>}
      <Card
        className="min-w-0"
        title={t.optTitle}
        sub={t.optSub}
        actions={
          <Segmented<OptimizationMode>
            ariaLabel={t.optTitle}
            value={optMode}
            onChange={(mode) => {
              if (mode === optMode || mode === "custom") return;
              applyOptimization({ mode }, t.optModes[mode]);
            }}
            options={[
              { value: "optimized", label: t.optModes.optimized },
              { value: "passthrough", label: t.optModes.passthrough },
              ...(optMode === "custom" ? [{ value: "custom" as const, label: t.optModes.custom }] : []),
            ]}
          />
        }
      >
        <p className="lg-hint m-0 mb-3">{t.optModeHint[optMode]}</p>
        <Disclosure
          key={optMode === "custom" ? "custom" : "preset"}
          defaultOpen
          head={<span className="font-medium text-fg-2">{t.optDetails}</span>}
          meta={t.optEnabledCount(enabledSwitches(policy), 5)}
        >
          <div className="grid grid-cols-1 gap-x-8 gap-y-3 pt-1 md:grid-cols-2">
            <SwitchRow
              title={t.optSwitches.prompt}
              hint={t.optSwitches.promptHint}
              checked={policy.prompt_distillation}
              disabled={busy}
              onChange={(v) => togglePolicy({ prompt_distillation: v })}
            />
            <SwitchRow
              title={t.optSwitches.tools}
              hint={t.optSwitches.toolsHint}
              checked={policy.tool_virtualization}
              disabled={busy}
              onChange={(v) => togglePolicy({ tool_virtualization: v })}
            />
            <SwitchRow
              title={t.optSwitches.codeMode}
              hint={t.optSwitches.codeModeHint}
              checked={policy.code_mode_enhancements}
              disabled={busy}
              onChange={(v) => togglePolicy({ code_mode_enhancements: v })}
            />
            <SwitchRow
              title={t.optSwitches.billing}
              hint={t.optSwitches.billingHint}
              checked={policy.strip_billing_noise}
              disabled={busy}
              onChange={(v) => togglePolicy({ strip_billing_noise: v })}
            />
            <SwitchRow
              title={t.optSwitches.media}
              hint={t.optSwitches.mediaHint}
              checked={policy.media_retention ?? false}
              disabled={busy}
              onChange={(v) => togglePolicy({ media_retention: v })}
            />
            <div className="flex flex-wrap items-start justify-between gap-x-4 gap-y-2 md:col-span-2">
              <div className="min-w-0">
                <div className="text-[12.5px] font-medium text-fg">{t.optSwitches.spill}</div>
                <p className="lg-hint m-0 mt-0.5">{t.optSwitches.spillHint}</p>
              </div>
              <Segmented<SpillChoice>
                ariaLabel={t.optSwitches.spill}
                value={spillChoice(policy)}
                onChange={(choice) =>
                  togglePolicy({ spill_truncation: choice === "auto" ? null : choice === "on" })
                }
                options={[
                  { value: "auto", label: t.optSwitches.spillAuto },
                  { value: "on", label: t.optSwitches.spillOn },
                  { value: "off", label: t.optSwitches.spillOff },
                ]}
              />
            </div>
          </div>
          <p className="lg-hint m-0 mt-3 [overflow-wrap:anywhere]">
            {t.optOverride(<code>lg cx --opt passthrough</code>)} · <code>/p/&lt;id&gt;@passthrough</code>
          </p>
        </Disclosure>
      </Card>
    </>
  );
}
