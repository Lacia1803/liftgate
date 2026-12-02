import * as React from "react";
import { useEffect, useMemo, useState } from "react";
import { CircleAlert, CircleCheck, Play, RotateCcw, Save, Trash2 } from "lucide-react";
import { Modal } from "@/components/ui/dialog";
import { Button, ConfirmButton, Field, Note, Segmented, Select, SwitchRow, Tabs } from "@/components/ui";
import {
  ModelLimitsEditor,
  applyLimitDrafts,
  invalidLimitModel,
  limitDraftsFrom,
  type LimitDefaults,
  type LimitDrafts,
} from "@/components/ProviderModelLimits";
import { useGateway } from "@/hooks/gateway";
import { errorMessage } from "@/lib/api";
import { useI18n } from "@/lib/i18n";
import type {
  OptimizationPolicy,
  ProviderDriverKind,
  ProviderModelEntry,
  ProviderProbeFailure,
  ProviderProbeReport,
  ProviderProfile,
  ProviderTemplate,
} from "@/types/telemetry";

export type EditorTarget =
  | { kind: "new"; initialDriver?: ProviderDriverKind }
  | { kind: "duplicate"; sourceId: string }
  | { kind: "edit"; id: string };

/** Delete (custom provider) or reset (built-in) offered in the editor footer. */
export interface RemovalAction {
  kind: "remove" | "reset";
  onConfirm: () => void;
}

type AuthKind = "none" | "env" | "stored";
type ProxyMode = "inherit" | "direct" | "custom";
type OptChoice = "inherit" | "optimized" | "passthrough";
type EditorTab = "connection" | "models" | "advanced";

interface Draft {
  id: string;
  driver: ProviderDriverKind;
  displayName: string;
  endpoint: string;
  command: string;
  dataDir: string;
  authKind: AuthKind;
  envVar: string;
  apiKey: string;
  clearKey: boolean;
  defaultModel: string;
  fastModel: string;
  titleModel: string;
  proxyMode: ProxyMode;
  proxyUrl: string;
  opt: OptChoice;
  nativeSearch: boolean | undefined;
  freeform: boolean | undefined;
  enabled: boolean;
}

const HTTP_DRIVERS: ReadonlySet<string> = new Set(["openai_responses", "anthropic_messages", "google_gemini"]);
const ID_PATTERN = /^[a-z0-9][a-z0-9_-]{0,63}$/;
const DRIVER_ORDER = [
  "openai_responses",
  "anthropic_messages",
  "google_gemini",
  "codex_app_server",
  "grok_acp",
  "agy_acp",
] as const;

const OPTIMIZED: OptimizationPolicy = {
  prompt_distillation: true,
  tool_virtualization: true,
  code_mode_enhancements: true,
  strip_billing_noise: true,
  spill_truncation: null,
  media_retention: true,
};
const PASSTHROUGH: OptimizationPolicy = {
  prompt_distillation: false,
  tool_virtualization: false,
  code_mode_enhancements: false,
  strip_billing_noise: false,
  spill_truncation: false,
  media_retention: false,
};

/** Built-in model limits keyed by lower-cased id (empty on gateways without `default_catalog`). */
function defaultsOf(list: ProviderModelEntry[] | undefined): LimitDefaults {
  return new Map((list ?? []).map((entry) => [entry.id.toLowerCase(), entry]));
}

function optChoice(policy: OptimizationPolicy | null | undefined): OptChoice {
  if (!policy) return "inherit";
  return policy.prompt_distillation ? "optimized" : "passthrough";
}

function toDraft(profile: ProviderProfile, isNew: boolean): Draft {
  const auth = profile.auth;
  const boolExtra = (key: string): boolean | undefined =>
    typeof profile[key] === "boolean" ? (profile[key] as boolean) : undefined;
  return {
    id: isNew ? "" : profile.id,
    driver: profile.driver,
    displayName: isNew ? "" : profile.display_name,
    endpoint: profile.endpoint ?? "",
    command: profile.command ?? "",
    dataDir: isNew ? "" : (profile.data_dir ?? ""),
    authKind: auth.kind,
    envVar: auth.kind === "env" ? auth.var : "",
    apiKey: "",
    clearKey: false,
    defaultModel: profile.default_model,
    fastModel: profile.fast_model ?? "",
    titleModel: profile.title_model ?? "",
    proxyMode: profile.force_direct_proxy ? "direct" : profile.proxy ? "custom" : "inherit",
    proxyUrl: profile.proxy ?? "",
    opt: optChoice(profile.optimization),
    nativeSearch: boolExtra("supports_native_web_search"),
    freeform: boolExtra("supports_custom_freeform_tools"),
    enabled: profile.enabled,
  };
}

function fromDraft(base: ProviderProfile, d: Draft): ProviderProfile {
  const isHttp = HTTP_DRIVERS.has(d.driver);
  const out: ProviderProfile = {
    ...base,
    id: d.id.trim(),
    driver: d.driver,
    display_name: d.displayName.trim(),
    enabled: d.enabled,
    endpoint: isHttp ? d.endpoint.trim() || null : null,
    command: !isHttp ? d.command.trim() || null : null,
    data_dir: !isHttp ? d.dataDir.trim() || null : null,
    auth:
      d.authKind === "env"
        ? { kind: "env", var: d.envVar.trim() }
        : d.authKind === "stored"
          ? { kind: "stored" }
          : { kind: "none" },
    proxy: d.proxyMode === "custom" ? d.proxyUrl.trim() || null : null,
    force_direct_proxy: d.proxyMode === "direct",
    default_model: d.defaultModel.trim(),
    fast_model: d.fastModel.trim() || null,
    title_model: d.titleModel.trim() || null,
    optimization: d.opt === "inherit" ? null : d.opt === "optimized" ? OPTIMIZED : PASSTHROUGH,
  };
  if (d.nativeSearch === undefined) delete out.supports_native_web_search;
  else out.supports_native_web_search = d.nativeSearch;
  delete out.gateway_web_search; // Retire the legacy local-search opt-in when saving.
  if (d.freeform === undefined) delete out.supports_custom_freeform_tools;
  else out.supports_custom_freeform_tools = d.freeform;
  return out;
}

/** An absent override follows endpoint detection; it is not an explicit “off”. */
function CapabilityOverride({ title, hint, value, change }: {
  title: string; hint?: string; value: boolean | undefined; change: (value: boolean | undefined) => void;
}): React.JSX.Element {
  const { m } = useI18n();
  const t = m.providers.editor;
  return (
    <div className="flex flex-col gap-1">
      <span className="lg-label">{title}</span>
      <Segmented<"auto" | "on" | "off">
        ariaLabel={title}
        value={value === undefined ? "auto" : value ? "on" : "off"}
        onChange={(choice) => change(choice === "auto" ? undefined : choice === "on")}
        options={[
          { value: "auto", label: t.capAuto }, { value: "on", label: t.capOn }, { value: "off", label: t.capOff },
        ]}
      />
      {hint && <p className="lg-hint m-0">{hint}</p>}
    </div>
  );
}

export function ProviderEditor({
  target,
  removal,
  onClose,
  onSaved,
}: {
  target: EditorTarget | null;
  /** `null` when the provider cannot be removed (the active default). */
  removal?: RemovalAction | null;
  onClose: () => void;
  onSaved: (id: string) => void;
}): React.JSX.Element {
  const { client } = useGateway();
  const { m } = useI18n();
  const t = m.providers.editor;
  const [templates, setTemplates] = useState<ProviderTemplate[]>([]);
  const [base, setBase] = useState<ProviderProfile | null>(null);
  const [draft, setDraft] = useState<Draft | null>(null);
  const [hasStoredKey, setHasStoredKey] = useState(false);
  const [catalog, setCatalog] = useState<ProviderModelEntry[]>([]);
  const [limitDrafts, setLimitDrafts] = useState<LimitDrafts>({});
  const [limitDefaults, setLimitDefaults] = useState<LimitDefaults>(new Map());
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [probe, setProbe] = useState<ProviderProbeReport | ProviderProbeFailure | null>(null);
  const [tab, setTab] = useState<EditorTab>("connection");
  const [resolvedDataDir, setResolvedDataDir] = useState<string | null>(null);
  const [idTouched, setIdTouched] = useState(false);
  const [nameTouched, setNameTouched] = useState(false);
  const isNew = target?.kind === "new" || target?.kind === "duplicate";

  useEffect(() => {
    if (!target) return;
    let cancelled = false;
    setError(null);
    setProbe(null);
    setDraft(null);
    setResolvedDataDir(null);
    setIdTouched(false);
    setNameTouched(false);
    setTab("connection");
    const load = async (): Promise<void> => {
      try {
        if (target.kind === "edit") {
          const detail = await client.providerDetail(target.id);
          if (cancelled) return;
          setBase(detail.profile);
          setDraft(toDraft(detail.profile, false));
          setResolvedDataDir(detail.resolved_data_dir ?? null);
          setHasStoredKey(detail.has_stored_key);
          const defaults = defaultsOf(detail.default_catalog);
          setCatalog(detail.catalog);
          setLimitDefaults(defaults);
          setLimitDrafts(limitDraftsFrom(detail.catalog, defaults));
        } else if (target.kind === "duplicate") {
          const [detail, { templates: list }] = await Promise.all([
            client.providerDetail(target.sourceId),
            client.providerTemplates(),
          ]);
          if (cancelled) return;
          setTemplates(list);
          const tpl = list.find((x) => x.driver === detail.profile.driver);
          setBase(detail.profile);
          setDraft({
            ...toDraft(detail.profile, true),
            id: tpl?.suggested_id ?? "",
            displayName: tpl?.suggested_display_name ?? "",
            dataDir: "",
            apiKey: "",
            clearKey: false,
          });
          setHasStoredKey(false);
          setCatalog([]);
          setLimitDefaults(new Map());
          setLimitDrafts({});
        } else {
          const { templates: list } = await client.providerTemplates();
          if (cancelled) return;
          setTemplates(list);
          const first =
            list.find((x) => x.driver === (target.initialDriver ?? "openai_responses")) ?? list[0];
          if (first) {
            setBase(first.profile);
            setDraft({
              ...toDraft(first.profile, true),
              id: first.suggested_id ?? first.profile.id,
              displayName: first.suggested_display_name ?? first.profile.display_name,
              authKind: HTTP_DRIVERS.has(first.driver) ? "stored" : "none",
            });
          }
          setHasStoredKey(false);
          setCatalog([]);
          setLimitDefaults(new Map());
          setLimitDrafts({});
        }
      } catch (err) {
        if (!cancelled) setError(errorMessage(err));
      }
    };
    void load();
    return () => {
      cancelled = true;
    };
  }, [target, client]);

  const patch = (p: Partial<Draft>): void => setDraft((prev) => (prev ? { ...prev, ...p } : prev));

  const pickTemplate = (driver: string): void => {
    const tpl = templates.find((x) => x.driver === driver);
    if (!tpl || !draft) return;
    setBase(tpl.profile);
    setDraft({
      ...toDraft(tpl.profile, true),
      id: idTouched ? draft.id : (tpl.suggested_id ?? tpl.profile.id),
      displayName: nameTouched ? draft.displayName : (tpl.suggested_display_name ?? tpl.profile.display_name),
      authKind: HTTP_DRIVERS.has(tpl.driver) ? "stored" : "none",
    });
  };

  const issue = useMemo((): { tab: EditorTab; text: string } | null => {
    if (!draft) return null;
    if (!ID_PATTERN.test(draft.id.trim())) return { tab: "connection", text: t.invalidId };
    if (HTTP_DRIVERS.has(draft.driver) && !draft.endpoint.trim()) return { tab: "connection", text: t.needEndpoint };
    if (!draft.defaultModel.trim()) return { tab: "models", text: t.needModel };
    const badLimit = invalidLimitModel(catalog, limitDefaults, limitDrafts);
    if (badLimit) return { tab: "models", text: t.limitsInvalid(badLimit) };
    return null;
  }, [draft, t, catalog, limitDefaults, limitDrafts]);
  const validation = issue?.text ?? null;

  const save = async (andTest: boolean): Promise<void> => {
    if (!draft || !base || validation) return;
    setBusy(true);
    setError(null);
    setProbe(null);
    try {
      const profile = fromDraft(base, draft);
      if (catalog.length > 0) profile.custom_models = applyLimitDrafts(base, catalog, limitDefaults, limitDrafts);
      const key =
        draft.authKind === "stored" && draft.apiKey.trim()
          ? draft.apiKey.trim()
          : draft.clearKey || draft.authKind !== "stored"
            ? hasStoredKey
              ? ""
              : undefined
            : undefined;
      await client.upsertProvider(profile, key, isNew);
      onSaved(profile.id);
      if (andTest) {
        setProbe(await client.testProvider(profile.id));
        const detail = await client.providerDetail(profile.id).catch(() => null);
        if (detail) {
          const defaults = defaultsOf(detail.default_catalog);
          setCatalog(detail.catalog);
          setLimitDefaults(defaults);
          setLimitDrafts(limitDraftsFrom(detail.catalog, defaults));
          setHasStoredKey(detail.has_stored_key);
        }
      } else {
        onClose();
      }
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  const isHttp = draft ? HTTP_DRIVERS.has(draft.driver) : true;
  const activeTemplate = draft ? templates.find((x) => x.driver === draft.driver) : undefined;
  const modelListId = "lg-provider-models";
  const modalTitle =
    target?.kind === "duplicate"
      ? t.titleDuplicate(target.sourceId)
      : isNew
        ? t.titleNew
        : t.titleEdit(target?.kind === "edit" ? target.id : "");

  return (
    <Modal
      open={target !== null}
      onOpenChange={(open) => !open && onClose()}
      title={modalTitle}
      description={t.description}
      className="max-w-[760px]"
    >
      {!draft ? (
        error ? (
          <Note tone="err" icon={<CircleAlert />}>
            {error}
          </Note>
        ) : (
          <div className="py-6 text-center text-[12.5px] text-fg-3">…</div>
        )
      ) : (
        <form
          className="mt-3 flex max-h-[72vh] flex-col gap-4 overflow-y-auto pr-1"
          onSubmit={(ev) => {
            ev.preventDefault();
            void save(false);
          }}
        >
          <Tabs<EditorTab>
            ariaLabel={t.tabsLabel}
            value={tab}
            onChange={setTab}
            tabs={[
              { value: "connection", label: t.tabConnection },
              { value: "models", label: t.tabModels, count: catalog.length > 0 ? catalog.length : undefined },
              { value: "advanced", label: t.tabAdvanced },
            ]}
          />
          {tab === "connection" && (
          <>
          {target?.kind === "new" && (
            <Field label={t.kind} htmlFor="pe-kind">
              <Select
                ariaLabel={t.kind}
                className="w-full"
                value={draft.driver}
                onChange={pickTemplate}
                options={DRIVER_ORDER.filter((d) => templates.some((x) => x.driver === d)).map((d) => ({
                  value: d,
                  label: t.kinds[d] ?? d,
                }))}
              />
            </Field>
          )}
          <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
            <Field label={t.id} htmlFor="pe-id" hint={isNew ? t.idHint : undefined}>
              <input
                id="pe-id"
                className="lg-input lg-num w-full"
                value={draft.id}
                disabled={!isNew}
                placeholder="my-llm"
                autoComplete="off"
                onChange={(ev) => {
                  setIdTouched(true);
                  patch({ id: ev.target.value.toLowerCase() });
                }}
              />
            </Field>
            <Field label={t.name} htmlFor="pe-name">
              <input
                id="pe-name"
                className="lg-input w-full"
                value={draft.displayName}
                placeholder={base?.display_name}
                onChange={(ev) => {
                  setNameTouched(true);
                  patch({ displayName: ev.target.value });
                }}
              />
            </Field>
          </div>

          {isHttp ? (
            <Field label={t.endpoint} htmlFor="pe-endpoint" hint={t.endpointHint}>
              <input
                id="pe-endpoint"
                className="lg-input lg-num w-full"
                value={draft.endpoint}
                placeholder="https://…"
                autoComplete="off"
                onChange={(ev) => patch({ endpoint: ev.target.value })}
              />
            </Field>
          ) : (
            <>
              <Field label={t.command} htmlFor="pe-command" hint={t.commandHint}>
                <input
                  id="pe-command"
                  className="lg-input lg-num w-full"
                  value={draft.command}
                  placeholder={draft.driver === "grok_acp" ? "grok" : draft.driver === "agy_acp" ? "agy" : "codex"}
                  autoComplete="off"
                  onChange={(ev) => patch({ command: ev.target.value })}
                />
              </Field>
              <Field label={t.dataDir} htmlFor="pe-data-dir" hint={t.dataDirHint}>
                <input
                  id="pe-data-dir"
                  className="lg-input lg-num w-full"
                  value={draft.dataDir}
                  placeholder={
                    resolvedDataDir ??
                    (draft.id.trim() && draft.id.trim() !== activeTemplate?.suggested_id
                      ? `~/.liftgate/providers/${draft.id.trim()}`
                      : (activeTemplate?.default_data_dir ?? "~/.liftgate/providers/<id>"))
                  }
                  autoComplete="off"
                  onChange={(ev) => patch({ dataDir: ev.target.value })}
                />
              </Field>
              {(draft.driver === "agy_acp" || draft.driver === "codex_app_server") &&
                (draft.dataDir.trim() !== "" ||
                  resolvedDataDir !== null ||
                  (isNew && (activeTemplate?.uses_isolated_state_dir ?? false))) && (
                  <Note>
                    <span className="[overflow-wrap:anywhere]">
                      {t.isolatedSignInHint(
                        <code>
                          {`lg provider login ${draft.id.trim() || "<id>"}${draft.driver === "codex_app_server" ? " --cli" : ""}`}
                        </code>,
                      )}
                    </span>
                  </Note>
                )}
            </>
          )}

          <div className="flex flex-col gap-2">
            <span className="lg-label">{t.auth}</span>
            <Segmented<AuthKind>
              ariaLabel={t.auth}
              value={draft.authKind}
              onChange={(authKind) => patch({ authKind })}
              options={[
                { value: "stored", label: t.authStored },
                { value: "env", label: t.authEnv },
                { value: "none", label: t.authNone },
              ]}
            />
            {draft.authKind === "stored" && (
              <>
                <input
                  type="password"
                  className="lg-input lg-num w-full"
                  value={draft.apiKey}
                  autoComplete="new-password"
                  placeholder={hasStoredKey ? t.apiKeyKeep : t.apiKeyNew}
                  aria-label={t.authStored}
                  onChange={(ev) => patch({ apiKey: ev.target.value, clearKey: false })}
                />
                {hasStoredKey && (
                  <label className="flex items-center gap-2 text-[12px] text-fg-3">
                    <input
                      type="checkbox"
                      checked={draft.clearKey}
                      onChange={(ev) => patch({ clearKey: ev.target.checked, apiKey: "" })}
                    />
                    {t.clearKey}
                  </label>
                )}
              </>
            )}
            {draft.authKind === "env" && (
              <input
                className="lg-input lg-num w-full"
                value={draft.envVar}
                placeholder="OPENAI_API_KEY"
                aria-label={t.envVar}
                autoComplete="off"
                onChange={(ev) => patch({ envVar: ev.target.value })}
              />
            )}
          </div>

          <SwitchRow title={t.enabled} checked={draft.enabled} onChange={(enabled) => patch({ enabled })} />
          </>
          )}

          {tab === "models" && (
          <>
          <div className="flex flex-col gap-2">
            <datalist id={modelListId}>
              {catalog.map((model) => (
                <option key={model.id} value={model.id}>
                  {model.display_name}
                </option>
              ))}
            </datalist>
            <div className="grid grid-cols-1 gap-3 sm:grid-cols-3">
              {(
                [
                  ["defaultModel", t.defaultModel],
                  ["fastModel", t.fastModel],
                  ["titleModel", t.titleModel],
                ] as const
              ).map(([key, label]) => (
                <Field key={key} label={label} htmlFor={`pe-${key}`}>
                  <input
                    id={`pe-${key}`}
                    className="lg-input lg-num w-full"
                    list={modelListId}
                    value={draft[key]}
                    autoComplete="off"
                    onChange={(ev) => patch({ [key]: ev.target.value } as Partial<Draft>)}
                  />
                </Field>
              ))}
            </div>
            <p className="lg-hint m-0">{t.modelsHint(catalog.length)}</p>
          </div>
          <div className="flex flex-col gap-2">
            <span className="lg-label">{t.limitsTitle}</span>
            <ModelLimitsEditor
              catalog={catalog}
              defaults={limitDefaults}
              drafts={limitDrafts}
              onChange={(id, p) =>
                setLimitDrafts((prev) => {
                  const cur = prev[id];
                  return cur ? { ...prev, [id]: { ...cur, ...p } } : prev;
                })
              }
              t={t}
            />
          </div>
          </>
          )}

          {tab === "advanced" && (
          <>
          <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
            <div className="flex flex-col gap-2">
              <span className="lg-label">{t.proxy}</span>
              <Segmented<ProxyMode>
                ariaLabel={t.proxy}
                value={draft.proxyMode}
                onChange={(proxyMode) => patch({ proxyMode })}
                options={[
                  { value: "inherit", label: t.proxyInherit },
                  { value: "direct", label: t.proxyDirect },
                  { value: "custom", label: t.proxyCustom },
                ]}
              />
              {draft.proxyMode === "custom" && (
                <input
                  className="lg-input lg-num w-full"
                  value={draft.proxyUrl}
                  placeholder="http://127.0.0.1:7890"
                  aria-label={t.proxyCustom}
                  onChange={(ev) => patch({ proxyUrl: ev.target.value })}
                />
              )}
            </div>
            <div className="flex flex-col gap-2">
              <span className="lg-label">{t.optimization}</span>
              <Segmented<OptChoice>
                ariaLabel={t.optimization}
                value={draft.opt}
                onChange={(opt) => patch({ opt })}
                options={[
                  { value: "inherit", label: t.optInherit },
                  { value: "optimized", label: m.providers.optModes.optimized },
                  { value: "passthrough", label: m.providers.optModes.passthrough },
                ]}
              />
            </div>
          </div>

          {isHttp && (
            <div className="flex flex-col gap-2.5">
              <span className="lg-label">{t.capabilities}</span>
              <CapabilityOverride
                title={t.nativeSearch}
                hint={t.nativeSearchHint}
                value={draft.nativeSearch}
                change={(nativeSearch) => patch({ nativeSearch })}
              />
              {draft.driver === "openai_responses" && (
                <CapabilityOverride
                  title={t.freeform}
                  value={draft.freeform}
                  change={(freeform) => patch({ freeform })}
                />
              )}
            </div>
          )}

          {!isHttp && <p className="lg-hint m-0">{t.capabilitiesCli}</p>}
          </>
          )}

          {(issue || error) && (
            <Note tone="err" icon={<CircleAlert />}>
              <span className="inline-flex flex-wrap items-center gap-2">
                {error ?? issue?.text}
                {!error && issue && issue.tab !== tab && (
                  <Button size="sm" variant="ghost" onClick={() => setTab(issue.tab)}>
                    {t.goFix}
                  </Button>
                )}
              </span>
            </Note>
          )}
          {probe && (
            <Note tone={probe.ok ? "ok" : "err"} icon={probe.ok ? <CircleCheck /> : <CircleAlert />}>
              {probe.ok
                ? m.providers.testOk(Math.round(probe.latency_ms), probe.models_discovered ?? null)
                : `${m.providers.testFail(probe.kind)} — ${probe.error}`}
            </Note>
          )}

          <div className="sticky bottom-0 flex flex-wrap justify-end gap-2 bg-surface pt-2">
            {!isNew && removal && (
              <span className="mr-auto">
                <ConfirmButton
                  label={removal.kind === "reset" ? m.providers.resetBuiltin : m.providers.remove}
                  confirmLabel={removal.kind === "reset" ? m.providers.confirmReset : m.providers.confirmRemove}
                  icon={removal.kind === "reset" ? <RotateCcw /> : <Trash2 />}
                  disabled={busy}
                  onConfirm={removal.onConfirm}
                />
              </span>
            )}
            <Button type="button" variant="ghost" onClick={onClose}>
              {t.cancel}
            </Button>
            <Button type="button" disabled={busy || validation !== null} onClick={() => void save(true)}>
              <Play />
              {busy ? t.saving : t.saveAndTest}
            </Button>
            <Button type="submit" variant="primary" disabled={busy || validation !== null}>
              <Save />
              {busy ? t.saving : t.save}
            </Button>
          </div>
        </form>
      )}
    </Modal>
  );
}
