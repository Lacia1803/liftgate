import * as React from "react";
import { useEffect, useMemo, useRef, useState } from "react";
import { CircleAlert, CircleCheck, CopyPlus, Pencil, Play, Plus, Star } from "lucide-react";
import { CopyButton } from "@/components/CopyButton";
import { type EditorTarget, ProviderEditor, type RemovalAction } from "@/components/ProviderEditor";
import {
  Button,
  Card,
  EmptyState,
  Note,
  Pill,
  Switch,
  type Tone,
} from "@/components/ui";
import { useGateway } from "@/hooks/gateway";
import { errorMessage } from "@/lib/api";
import { formatNumber, formatUsd } from "@/lib/format";
import { useI18n } from "@/lib/i18n";
import { driverLabel, isStatefulProvider, providerMeta, providerReadiness, sortProviders } from "@/lib/provider";
import type {
  ProviderProbeFailure,
  ProviderProbeReport,
  ProviderReadiness,
  ProviderTelemetrySummary,
  ProviderUsage,
} from "@/types/telemetry";

const BUILTIN_IDS: ReadonlySet<string> = new Set(["agy", "openai", "anthropic", "gemini", "codex-app-server", "grok-acp"]);

type Flash = { tone: "ok" | "err"; text: string; undoTo?: string };

const READINESS_TONE: Record<ProviderReadiness, Tone> = {
  ready: "ok",
  missing_credentials: "warn",
  disabled: "neutral",
  unknown: "neutral",
};

function KindLine({ p }: { p: ProviderTelemetrySummary }): React.JSX.Element {
  const { m } = useI18n();
  const t = m.providers;
  return (
    <span className="text-[11.5px] text-fg-3" title={p.driver}>
      {driverLabel(p.driver)} · {isStatefulProvider(p) ? t.kind.stateful : t.kind.http}
    </span>
  );
}

function ProviderCard({
  p,
  origin,
  busy,
  probe,
  usage,
  onMakeDefault,
  onTest,
  onEdit,
  onDuplicate,
  onToggle,
}: {
  p: ProviderTelemetrySummary;
  origin: string;
  busy: boolean;
  probe: ProviderProbeReport | ProviderProbeFailure | "running" | undefined;
  usage: ProviderUsage | undefined;
  onMakeDefault: () => void;
  onTest: () => void;
  onEdit: () => void;
  onDuplicate: () => void;
  onToggle: (enabled: boolean) => void;
}): React.JSX.Element {
  const { m } = useI18n();
  const t = m.providers;
  const readiness = providerReadiness(p);
  const meta = providerMeta(p.id);
  const blocked = readiness === "missing_credentials" || readiness === "disabled" ? readiness : null;
  const launch = `lg cx -P ${p.id}`;
  const baseUrl = `${origin}/p/${p.id}/v1`;
  const isolatedLoginCmd =
    p.isolated_state && p.driver === "agy_acp"
      ? `lg provider login ${p.id}`
      : p.isolated_state && p.driver === "codex_app_server"
        ? `lg provider login ${p.id} --cli`
        : null;

  return (
    <section className="lg-card flex min-w-0 flex-col" data-active={p.active || undefined}>
      <header className="lg-card-head">
        <div className="min-w-0">
          <h2 className="lg-card-title flex items-center gap-2">
            <span className="lg-swatch" style={{ background: meta.color }} aria-hidden="true" />
            <span className="truncate">{p.display_name || meta.label}</span>
          </h2>
          <p className="lg-card-sub flex flex-wrap items-center gap-x-2">
            <code className="lg-num">{p.id}</code>
            <KindLine p={p} />
          </p>
        </div>
        <div className="flex flex-wrap items-center gap-1.5">
          {p.active && (
            <Pill tone="accent" icon={<Star className="size-3" />}>
              {t.isDefault}
            </Pill>
          )}
          <Pill tone={READINESS_TONE[readiness]}>{t.status[readiness]}</Pill>
          <Switch
            checked={p.enabled}
            disabled={busy || (p.active && p.enabled)}
            label={t.enabledLabel}
            onChange={onToggle}
          />
        </div>
      </header>

      <div className="lg-card-body flex flex-1 flex-col gap-3">
        <dl className="m-0 grid grid-cols-[auto_minmax(0,1fr)] gap-x-4 gap-y-1.5 text-[12.5px]">
          <dt className="text-fg-3">{t.models}</dt>
          <dd className="lg-num m-0 truncate text-fg">
            {p.default_model}
            {p.fast_model ? <span className="text-fg-3"> / {p.fast_model}</span> : null}
          </dd>
          <dt className="text-fg-3">{t.endpoint}</dt>
          <dd className="lg-num m-0 truncate text-fg-2" title={p.endpoint ?? undefined}>
            {p.endpoint ?? t.localCli}
          </dd>
          <dt className="text-fg-3">{t.credentials}</dt>
          <dd className="lg-num m-0 truncate text-fg-2">{p.auth_source}</dd>
          {p.data_dir && (
            <>
              <dt className="text-fg-3">{t.profileDir}</dt>
              <dd className="lg-num m-0 truncate text-fg-2" title={p.data_dir}>
                {p.data_dir}
              </dd>
            </>
          )}
        </dl>

        {readiness === "missing_credentials" && (
          <p className="lg-hint m-0 [overflow-wrap:anywhere]">
            {t.needsKey(<code>{isolatedLoginCmd ?? `lg provider login ${p.id}`}</code>)}
          </p>
        )}
        {isolatedLoginCmd && readiness !== "missing_credentials" && (
          <div className="lg-hint m-0 flex items-center justify-between gap-2 [overflow-wrap:anywhere]">
            <span>{t.isolatedLoginHint(<code>{isolatedLoginCmd}</code>)}</span>
            <CopyButton value={isolatedLoginCmd} title={isolatedLoginCmd} />
          </div>
        )}
        {readiness === "disabled" && (
          <p className="lg-hint m-0 [overflow-wrap:anywhere]">{t.enableHint(<code>lg provider enable {p.id}</code>)}</p>
        )}

        {probe !== undefined && probe !== "running" && (
          <div
            className="lg-num flex items-start gap-1.5 text-[12px]"
            data-tone={probe.ok ? "ok" : "err"}
            role={probe.ok ? undefined : "alert"}
          >
            {probe.ok ? (
              <>
                <CircleCheck className="size-3.5 shrink-0 text-ok" />
                <span className="text-ok-fg">
                  {t.testOk(Math.round(probe.latency_ms), probe.models_discovered ?? null)}
                </span>
              </>
            ) : (
              <>
                <CircleAlert className="size-3.5 shrink-0 text-err" />
                <span className="min-w-0 break-words text-err-fg" title={probe.error}>
                  {t.testFail(probe.kind)} — {probe.error}
                </span>
              </>
            )}
          </div>
        )}

        <div className="mt-auto flex flex-wrap items-center gap-1.5 pt-1">
          {!p.active && (
            <Button
              size="sm"
              disabled={busy || blocked !== null}
              title={blocked ? t.setDefaultBlocked[blocked] : undefined}
              onClick={onMakeDefault}
            >
              <Star />
              {t.setDefault}
            </Button>
          )}
          <Button size="sm" variant="ghost" disabled={probe === "running" || readiness === "disabled"} onClick={onTest}>
            <Play />
            {probe === "running" ? t.testing : t.test}
          </Button>
          <Button size="sm" variant="ghost" disabled={busy} onClick={onEdit}>
            <Pencil />
            {t.edit}
          </Button>
          <Button size="sm" variant="ghost" disabled={busy} onClick={onDuplicate}>
            <CopyPlus />
            {t.addInstance}
          </Button>
          <span className="ml-auto inline-flex items-center gap-1">
            {usage && usage.calls > 0 && (
              <span className="lg-num mr-1 text-[11.5px] text-fg-3">
                {t.usageLine(formatNumber(usage.calls), formatUsd(usage.cost_usd))}
              </span>
            )}
            <CopyButton value={launch} title={`${t.copyLaunch}: ${launch}`} />
            <CopyButton value={baseUrl} title={`${t.copyBaseUrl}: ${baseUrl}`} />
          </span>
        </div>
      </div>
    </section>
  );
}

export function ProvidersView(): React.JSX.Element {
  const { client, snapshot, refresh } = useGateway();
  const { m } = useI18n();
  const t = m.providers;
  const [flash, setFlash] = useState<Flash | null>(null);
  const [busy, setBusy] = useState(false);
  const [probes, setProbes] = useState<Record<string, ProviderProbeReport | ProviderProbeFailure | "running">>({});
  const [editor, setEditor] = useState<EditorTarget | null>(null);
  const flashTimer = useRef<number | null>(null);

  const providers = useMemo(() => sortProviders(snapshot?.providers ?? []), [snapshot?.providers]);
  const active = providers.find((p) => p.active) ?? null;
  const origin = client.origin;

  useEffect(
    () => () => {
      if (flashTimer.current !== null) window.clearTimeout(flashTimer.current);
    },
    [],
  );

  const showFlash = (next: Flash): void => {
    setFlash(next);
    if (flashTimer.current !== null) window.clearTimeout(flashTimer.current);
    flashTimer.current = window.setTimeout(() => setFlash(null), next.undoTo ? 9000 : 5000);
  };

  const makeDefault = (id: string, undoTo?: string): void => {
    if (busy) return;
    setBusy(true);
    client
      .setActiveProvider(id)
      .then(() => {
        refresh();
        showFlash({ tone: "ok", text: t.switched(id), undoTo });
      })
      .catch((err: unknown) => showFlash({ tone: "err", text: t.failed(errorMessage(err)) }))
      .finally(() => setBusy(false));
  };

  const mutate = (action: () => Promise<unknown>, success: string): void => {
    if (busy) return;
    setBusy(true);
    action()
      .then(() => {
        refresh();
        showFlash({ tone: "ok", text: success });
      })
      .catch((err: unknown) => showFlash({ tone: "err", text: t.failed(errorMessage(err)) }))
      .finally(() => setBusy(false));
  };

  const usageByProvider = new Map((snapshot?.usage?.by_provider ?? []).map((u) => [u.provider_id, u]));

  const runTest = (id: string): void => {
    setProbes((prev) => ({ ...prev, [id]: "running" }));
    client
      .testProvider(id)
      .then((result) => setProbes((prev) => ({ ...prev, [id]: result })))
      .catch((err: unknown) =>
        setProbes((prev) => ({
          ...prev,
          [id]: { ok: false, provider_id: id, kind: "gateway_error", error: errorMessage(err) },
        })),
      );
  };

  if (!snapshot || providers.length === 0) {
    return (
      <Card>
        <EmptyState title={m.shell.views.providers} hint={t.noProviders} />
      </Card>
    );
  }

  const editing = editor?.kind === "edit" ? providers.find((p) => p.id === editor.id) : undefined;
  const editRemoval: RemovalAction | null =
    editing && !editing.active
      ? {
          kind: BUILTIN_IDS.has(editing.id) ? "reset" : "remove",
          onConfirm: () => {
            const id = editing.id;
            setEditor(null);
            mutate(() => client.removeProvider(id), BUILTIN_IDS.has(id) ? t.resetDone(id) : t.removed(id));
          },
        }
      : null;

  return (
    <>
      {flash && (
        <Note tone={flash.tone} icon={flash.tone === "ok" ? <CircleCheck /> : <CircleAlert />}>
          <span className="inline-flex flex-wrap items-center gap-2">
            {flash.text}
            {flash.undoTo && (
              <Button size="sm" variant="ghost" disabled={busy} onClick={() => makeDefault(flash.undoTo ?? "agy")}>
                {t.undo}
              </Button>
            )}
          </span>
        </Note>
      )}

      {active && providerReadiness(active) !== "ready" && (
        <Note tone="warn" icon={<CircleAlert />}>
          <span className="[overflow-wrap:anywhere]">
            {t.defaultNotReady(
            active.id,
            <code>
              {providerReadiness(active) === "disabled"
                ? `lg provider enable ${active.id}`
                : `lg provider login ${active.id}`}
              </code>,
            )}
          </span>
        </Note>
      )}

      <div>
        <div className="mb-2 flex flex-wrap items-center justify-between gap-2 px-0.5">
          <div className="min-w-0">
            <h2 className="m-0 text-[13px] font-semibold text-fg">{t.providersTitle(providers.length)}</h2>
            <p className="lg-hint m-0">{t.providersSub}</p>
          </div>
          <Button variant="primary" disabled={busy} onClick={() => setEditor({ kind: "new" })}>
            <Plus />
            {t.addProvider}
          </Button>
        </div>
        <div className="grid grid-cols-1 gap-4 md:grid-cols-2 2xl:grid-cols-3">
          {providers.map((p) => (
            <ProviderCard
              key={p.id}
              p={p}
              origin={origin}
              busy={busy}
              probe={probes[p.id]}
              usage={usageByProvider.get(p.id)}
              onMakeDefault={() => makeDefault(p.id, active?.id)}
              onTest={() => runTest(p.id)}
              onEdit={() => setEditor({ kind: "edit", id: p.id })}
              onDuplicate={() => setEditor({ kind: "duplicate", sourceId: p.id })}
              onToggle={(enabled) => mutate(() => client.setProviderEnabled(p.id, enabled), t.saved(p.id))}
            />
          ))}
        </div>
      </div>

      <ProviderEditor
        target={editor}
        removal={editRemoval}
        onClose={() => setEditor(null)}
        onSaved={(id) => {
          refresh();
          showFlash({ tone: "ok", text: t.saved(id) });
        }}
      />
    </>
  );
}
