import * as React from "react";
import { useState } from "react";
import { CircleAlert, CircleCheck, Gauge, LogIn, Pencil, Play, Plus, Star } from "lucide-react";
import { HarnessLogo, ProviderLogo } from "@/components/Brand";
import { CopyButton } from "@/components/CopyButton";
import { InstanceQuota } from "@/components/QuotaPanel";
import { Button, Pill, Switch } from "@/components/ui";
import { Sheet } from "@/components/ui/dialog";
import { useGateway } from "@/hooks/gateway";
import { errorMessage } from "@/lib/api";
import { formatNumber, formatUsd } from "@/lib/format";
import { harnessMeta } from "@/lib/harness";
import { useI18n } from "@/lib/i18n";
import { driverLabel, isStatefulProvider, providerLoginCommand, providerReadiness } from "@/lib/provider";
import type { ProviderProbeFailure, ProviderProbeReport, ProviderTelemetrySummary, ProviderUsage } from "@/types/telemetry";
import { CLI_DRIVERS } from "./model";
import { CredentialLabel, READINESS_TONE, titleOf } from "./ProviderRows";

const isLoopbackPage = (origin: string): boolean =>
  origin === window.location.origin &&
  window.location.protocol === "http:" &&
  /^(localhost|127(?:\.\d+){3}|\[::1\])$/.test(window.location.hostname);

function Section({ title, children }: { title: string; children: React.ReactNode }): React.JSX.Element {
  return (
    <section>
      <h3 className="lg-section-title">{title}</h3>
      {children}
    </section>
  );
}

/** Values to copy, one per row: a label, the value and a copy button. */
function CopyRows({ rows }: { rows: ReadonlyArray<readonly [string, string]> }): React.JSX.Element {
  return (
    <div className="divide-y divide-line rounded-lg border border-line">
      {rows.map(([label, value]) => (
        <div key={label} className="flex items-center gap-3 py-1 pr-1 pl-3">
          <span className="w-[4.5rem] shrink-0 whitespace-nowrap text-[12px] text-fg-3">{label}</span>
          <code className="lg-num min-w-0 flex-1 truncate text-[12px] text-fg">{value}</code>
          <CopyButton value={value} title={value} />
        </div>
      ))}
    </div>
  );
}

function Body({
  p,
  origin,
  busy,
  usage,
  clients,
  onMakeDefault,
  onEdit,
  onToggle,
  onAddAnother,
}: {
  p: ProviderTelemetrySummary;
  origin: string;
  busy: boolean;
  usage: ProviderUsage | undefined;
  clients: readonly { id: string; count: number }[];
  onMakeDefault: () => void;
  onEdit: () => void;
  onToggle: (enabled: boolean) => void;
  onAddAnother: () => void;
}): React.JSX.Element {
  const { client } = useGateway();
  const { m } = useI18n();
  const t = m.providers;
  const readiness = providerReadiness(p);
  const blocked = readiness === "missing_credentials" || readiness === "disabled" ? readiness : null;
  const loginCmd = providerLoginCommand(p);
  const [login, setLogin] = useState<{ state: "idle" | "opening" | "opened" } | { state: "failed"; error: string }>({
    state: "idle",
  });
  const [probe, setProbe] = useState<ProviderProbeReport | ProviderProbeFailure | "running">();
  const [quota, setQuota] = useState(false);

  const test = async () => {
    setProbe("running");
    try {
      setProbe(await client.testProvider(p.id));
    } catch (e) {
      setProbe({ ok: false, provider_id: p.id, kind: "gateway_error", error: errorMessage(e) });
    }
  };
  const openLogin = async () => {
    setLogin({ state: "opening" });
    try {
      await client.openInstanceLogin(p.id);
      setLogin({ state: "opened" });
    } catch (e) {
      setLogin({ state: "failed", error: errorMessage(e) });
    }
  };

  const loginNote =
    login.state === "opened" ? t.opened : login.state === "failed" ? `${login.error} · ${t.loginHelp}` : null;
  const facts: Array<[string, React.ReactNode, string?]> = [
    [
      t.models,
      <>
        {p.default_model}
        {p.fast_model && <span className="text-fg-3"> / {p.fast_model}</span>}
      </>,
    ],
    [t.endpoint, p.endpoint ?? t.localCli, p.endpoint ?? undefined],
    [t.credentials, <CredentialLabel source={p.auth_source} />],
  ];
  if (p.data_dir) facts.push([t.profileDir, p.data_dir, p.data_dir]);
  if (usage && usage.calls > 0) facts.push([t.usageLabel, t.usageLine(formatNumber(usage.calls), formatUsd(usage.cost_usd))]);

  return (
    <div className="flex flex-col gap-5">
      <div className="flex flex-wrap items-center gap-2">
        {!p.active && (
          <Button
            variant="primary"
            size="sm"
            disabled={busy || blocked !== null}
            title={blocked ? t.setDefaultBlocked[blocked] : undefined}
            onClick={onMakeDefault}
          >
            <Star />
            {t.setDefault}
          </Button>
        )}
        <Button size="sm" disabled={probe === "running" || readiness === "disabled"} onClick={() => void test()}>
          <Play />
          {probe === "running" ? t.testing : t.test}
        </Button>
        <Button size="sm" variant="ghost" disabled={busy} onClick={onEdit}>
          <Pencil />
          {t.edit}
        </Button>
        <span className="ml-auto inline-flex items-center gap-2 text-[12px] text-fg-2">
          {t.enabledLabel}
          <Switch checked={p.enabled} disabled={busy || (p.active && p.enabled)} label={t.enabledLabel} onChange={onToggle} />
        </span>
      </div>

      {probe !== undefined && probe !== "running" && (
        <p className="lg-num m-0 flex items-start gap-1.5 text-[12px]" role={probe.ok ? "status" : "alert"}>
          {probe.ok ? (
            <>
              <CircleCheck className="size-3.5 shrink-0 text-ok" />
              <span className="text-ok">{t.testOk(Math.round(probe.latency_ms), probe.models_discovered ?? null)}</span>
            </>
          ) : (
            <>
              <CircleAlert className="size-3.5 shrink-0 text-err" />
              <span className="min-w-0 break-words text-err" title={probe.error}>
                {t.testFail(probe.kind)} — {probe.error}
              </span>
            </>
          )}
        </p>
      )}
      {!loginCmd && readiness === "missing_credentials" && (
        <p className="lg-hint m-0 [overflow-wrap:anywhere]">{t.needsKey(<code>{`lg provider login ${p.id}`}</code>)}</p>
      )}
      {readiness === "disabled" && (
        <p className="lg-hint m-0 [overflow-wrap:anywhere]">{t.enableHint(<code>lg provider enable {p.id}</code>)}</p>
      )}

      {loginCmd && (
        <Section title={t.sheet.login}>
          <div className="flex flex-col gap-2.5 rounded-lg border border-line p-3">
            <p className="lg-hint m-0">{t.sheet.loginHint}</p>
            <div className="flex min-w-0 items-center gap-2">
              {p.driver === "agy_acp" && isLoopbackPage(origin) && (
                <Button size="sm" disabled={login.state === "opening"} onClick={() => void openLogin()}>
                  <LogIn />
                  {t.login}
                </Button>
              )}
              <code className="lg-num min-w-0 flex-1 truncate text-[12px]">{loginCmd}</code>
              <CopyButton value={loginCmd} title={loginCmd} />
            </div>
            {loginNote && (
              <p className="lg-hint m-0" role="status">
                {loginNote}
              </p>
            )}
          </div>
        </Section>
      )}

      <Section title={t.sheet.connect}>
        <CopyRows
          rows={[
            [t.launchLabel, `lg cx -P ${p.id}`],
            [t.sdkLabel, `${origin}/p/${p.id}/v1`],
          ]}
        />
      </Section>

      <Section title={t.sheet.details}>
        <dl className="m-0 grid grid-cols-[auto_minmax(0,1fr)] gap-x-5 gap-y-1.5 text-[12.5px]">
          {facts.map(([label, value, title]) => (
            <React.Fragment key={label}>
              <dt className="text-fg-3">{label}</dt>
              <dd className="lg-num m-0 truncate text-fg-2" title={title}>
                {value}
              </dd>
            </React.Fragment>
          ))}
        </dl>
      </Section>

      {clients.length > 0 && (
        <Section title={t.sheet.clients}>
          <ul className="m-0 flex list-none flex-wrap gap-2 p-0">
            {clients.map((c) => (
              <li key={c.id} className="inline-flex items-center gap-1.5 rounded-full border border-line py-1 pr-2.5 pl-1.5 text-[12px] text-fg-2">
                <HarnessLogo id={c.id} size={16} />
                {t.sheet.clientCount(harnessMeta(c.id).label, c.count)}
              </li>
            ))}
          </ul>
        </Section>
      )}

      {isStatefulProvider(p) && (
        <Section title={t.sheet.quota}>
          {quota ? (
            <InstanceQuota provider={p} />
          ) : (
            <Button size="sm" onClick={() => setQuota(true)}>
              <Gauge />
              {t.sheet.quotaLoad}
            </Button>
          )}
        </Section>
      )}

      {CLI_DRIVERS.includes(p.driver) && (
        <button
          type="button"
          disabled={busy}
          onClick={onAddAnother}
          className="inline-flex w-fit items-center gap-1.5 text-[12.5px] text-fg-3 hover:text-fg disabled:opacity-50"
        >
          <Plus className="size-3.5" aria-hidden="true" />
          {t.sheet.another(driverLabel(p.driver))}
        </button>
      )}
    </div>
  );
}

/** One instance in a side sheet, opened from its row or a `#/providers/<id>` link. */
export function ProviderSheet({
  p,
  notice,
  onClose,
  ...rest
}: Omit<React.ComponentProps<typeof Body>, "p"> & {
  p: ProviderTelemetrySummary | undefined;
  /** The page's latest result, repeated here so the sheet does not hide it. */
  notice?: React.ReactNode;
  onClose: () => void;
}): React.JSX.Element {
  const { m } = useI18n();
  const t = m.providers;
  return (
    <Sheet
      open={p !== undefined}
      onOpenChange={(open) => !open && onClose()}
      title={
        p && (
          <>
            <ProviderLogo provider={p} size={22} />
            <span className="truncate">{titleOf(p)}</span>
            {p.active && (
              <Pill tone="accent" icon={<Star className="size-3" />}>
                {t.isDefault}
              </Pill>
            )}
            <Pill tone={READINESS_TONE[providerReadiness(p)]}>{t.status[providerReadiness(p)]}</Pill>
          </>
        )
      }
      description={
        p && (
          <>
            <code className="lg-num">{p.id}</code> · {driverLabel(p.driver)} · {isStatefulProvider(p) ? t.kind.stateful : t.kind.http}
          </>
        )
      }
    >
      {p && (
        <>
          {notice && <div className="mb-4">{notice}</div>}
          <Body key={p.id + (p.launch_revision ?? "")} p={p} {...rest} />
        </>
      )}
    </Sheet>
  );
}
