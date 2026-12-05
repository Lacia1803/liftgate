import type * as React from "react";
import { useEffect, useMemo, useRef, useState } from "react";
import { CircleAlert, CircleCheck, Plus } from "lucide-react";
import { type EditorTarget, ProviderEditor, type RemovalAction } from "@/components/ProviderEditor";
import { AddProviderSheet } from "@/components/providers/AddProviderSheet";
import { clientsByProvider, liveRequests, traffic } from "@/components/providers/model";
import { ProviderRows } from "@/components/providers/ProviderRows";
import { ProviderSheet } from "@/components/providers/ProviderSheet";
import { Button, Card, EmptyState, Note } from "@/components/ui";
import { useGateway } from "@/hooks/gateway";
import { errorMessage } from "@/lib/api";
import { useI18n } from "@/lib/i18n";
import { isBuiltinProvider, providerReadiness, sortProviders } from "@/lib/provider";
import type { ProviderDriverKind } from "@/types/telemetry";

type Flash = { tone: "ok" | "err"; text: string; undoTo?: string };

export function ProvidersView({
  selectedId,
  open,
  close,
}: {
  /** Instance named in the URL (`#/providers/<id>`); its sheet is open. */
  selectedId: string | null;
  open: (id: string) => void;
  close: () => void;
}): React.JSX.Element {
  const { client, snapshot, refresh } = useGateway();
  const { m } = useI18n();
  const t = m.providers;
  const [flash, setFlash] = useState<Flash | null>(null);
  const [busy, setBusy] = useState(false);
  const [editor, setEditor] = useState<EditorTarget | null>(null);
  const [adding, setAdding] = useState(false);
  const flashTimer = useRef<number | null>(null);

  const providers = useMemo(() => sortProviders(snapshot?.providers ?? []), [snapshot?.providers]);
  const routed = useMemo(
    () => traffic(snapshot?.active_tasks ?? [], snapshot?.recent_tasks ?? []),
    [snapshot?.active_tasks, snapshot?.recent_tasks],
  );
  const live = useMemo(() => liveRequests(routed), [routed]);
  const clients = useMemo(() => clientsByProvider(routed), [routed]);
  const active = providers.find((p) => p.active) ?? null;
  const selected = selectedId ? providers.find((p) => p.id === selectedId) : undefined;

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

  /** Runs one change at a time, then refreshes and reports it. */
  const run = (action: () => Promise<string>, undoTo?: string): void => {
    if (busy) return;
    setBusy(true);
    action()
      .then((text) => {
        refresh();
        showFlash({ tone: "ok", text, undoTo });
      })
      .catch((err: unknown) => showFlash({ tone: "err", text: t.failed(errorMessage(err)) }))
      .finally(() => setBusy(false));
  };

  const makeDefault = (id: string, undoTo?: string) =>
    run(() => client.setActiveProvider(id).then(() => t.switched(id)), undoTo);
  const addInstance = (driver: ProviderDriverKind) =>
    run(async () => {
      const { provider_id } = await client.addDriverInstance(driver);
      await refresh();
      setAdding(false);
      open(provider_id);
      return t.saved(provider_id);
    });

  if (!snapshot || providers.length === 0) {
    return (
      <Card>
        <EmptyState title={m.shell.views.providers} hint={t.noProviders} />
      </Card>
    );
  }

  const usage = new Map((snapshot.usage?.by_provider ?? []).map((u) => [u.provider_id, u]));
  const editing = editor?.kind === "edit" ? providers.find((p) => p.id === editor.id) : undefined;
  const removal: RemovalAction | null =
    editing && !editing.active
      ? {
          kind: isBuiltinProvider(editing) ? "reset" : "remove",
          onConfirm: () => {
            const { id } = editing;
            const builtin = isBuiltinProvider(editing);
            setEditor(null);
            if (!builtin) close();
            run(() => client.removeProvider(id).then(() => (builtin ? t.resetDone(id) : t.removed(id))));
          },
        }
      : null;

  // Shown on the page and inside an open sheet, which would otherwise cover it.
  const notice = flash && (
    <Note tone={flash.tone} icon={flash.tone === "ok" ? <CircleCheck /> : <CircleAlert />}>
      <span className="inline-flex flex-wrap items-center gap-2">
        {flash.text}
        {flash.undoTo && (
          <Button size="sm" variant="ghost" disabled={busy} onClick={() => flash.undoTo && makeDefault(flash.undoTo)}>
            {t.undo}
          </Button>
        )}
      </span>
    </Note>
  );

  return (
    <>
      {notice}
      {active && providerReadiness(active) !== "ready" && (
        <Note tone="warn" icon={<CircleAlert />}>
          <span className="[overflow-wrap:anywhere]">
            {t.defaultNotReady(
              active.id,
              <code>
                {providerReadiness(active) === "disabled" ? `lg provider enable ${active.id}` : `lg provider login ${active.id}`}
              </code>,
            )}
          </span>
        </Note>
      )}
      {selectedId && !selected && (
        <Note tone="warn" icon={<CircleAlert />}>
          {t.instanceUnavailable(selectedId)} · {t.selectExisting}
        </Note>
      )}

      <div className="flex flex-col gap-2.5">
        <p className="lg-hint m-0 px-1">{t.page.hint}</p>
        <ProviderRows providers={providers} live={live} clients={clients} openId={selected?.id ?? null} onOpen={open} />
        <button
          type="button"
          disabled={busy}
          onClick={() => setAdding(true)}
          className="inline-flex w-fit items-center gap-1.5 px-1 py-1 text-[13px] text-fg-3 transition-colors hover:text-fg disabled:opacity-50"
        >
          <Plus className="size-4" aria-hidden="true" />
          {t.page.add}
        </button>
      </div>

      <ProviderSheet
        p={selected}
        notice={notice}
        onClose={close}
        origin={client.origin}
        busy={busy}
        usage={selected && usage.get(selected.id)}
        clients={(selected && clients.get(selected.id)) ?? []}
        onMakeDefault={() => selected && makeDefault(selected.id, active?.id)}
        onEdit={() => selected && setEditor({ kind: "edit", id: selected.id })}
        onToggle={(enabled) =>
          selected && run(() => client.setProviderEnabled(selected.id, enabled).then(() => t.saved(selected.id)))
        }
        onAddAnother={() => selected && addInstance(selected.driver)}
      />
      <AddProviderSheet
        open={adding}
        notice={notice}
        onOpenChange={setAdding}
        providers={providers}
        busy={busy}
        onQuickAdd={addInstance}
        onForm={(driver) => {
          setAdding(false);
          setEditor({ kind: "new", initialDriver: driver });
        }}
      />
      <ProviderEditor
        target={editor}
        removal={removal}
        onClose={() => setEditor(null)}
        onSaved={(id) => {
          open(id);
          refresh();
          showFlash({ tone: "ok", text: t.saved(id) });
        }}
      />
    </>
  );
}
