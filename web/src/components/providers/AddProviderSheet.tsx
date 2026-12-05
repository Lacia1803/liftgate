import type * as React from "react";
import { Plus } from "lucide-react";
import { ProviderLogo } from "@/components/Brand";
import { Sheet } from "@/components/ui/dialog";
import { useI18n } from "@/lib/i18n";
import type { ProviderDriverKind, ProviderTelemetrySummary } from "@/types/telemetry";
import { API_DRIVERS, CLI_DRIVERS, instanceCount } from "./model";

function Tile({
  driver,
  count,
  disabled,
  onPick,
}: {
  driver: ProviderDriverKind;
  count: number;
  disabled: boolean;
  onPick: () => void;
}): React.JSX.Element {
  const { m } = useI18n();
  const t = m.providers.catalog;
  return (
    <button
      type="button"
      disabled={disabled}
      onClick={onPick}
      className="flex min-w-0 items-center gap-3 rounded-xl border border-line bg-surface px-3.5 py-3 text-left transition-colors hover:border-line-strong hover:bg-hover disabled:opacity-50"
    >
      <ProviderLogo provider={{ id: driver, driver }} size={28} />
      <span className="min-w-0 flex-1">
        <span className="block text-[13.5px] font-medium text-fg">{t.names[driver] ?? driver}</span>
        <span className="block truncate text-[12px] text-fg-3">{t.subs[driver] ?? ""}</span>
      </span>
      {count > 0 && <span className="shrink-0 text-[11.5px] text-fg-4">{t.existing(count)}</span>}
    </button>
  );
}

/**
 * Every kind of provider as a tile. A local CLI is added at once and opened for sign-in; an API
 * provider or a custom URL opens the form for its key.
 */
export function AddProviderSheet({
  open,
  notice,
  onOpenChange,
  providers,
  busy,
  onQuickAdd,
  onForm,
}: {
  open: boolean;
  /** The page's latest result, such as a failed quick add, shown above the tiles. */
  notice?: React.ReactNode;
  onOpenChange: (open: boolean) => void;
  providers: readonly Pick<ProviderTelemetrySummary, "driver">[];
  busy: boolean;
  onQuickAdd: (driver: ProviderDriverKind) => void;
  onForm: (driver: ProviderDriverKind) => void;
}): React.JSX.Element {
  const { m } = useI18n();
  const t = m.providers.catalog;
  const group = (title: string, drivers: readonly ProviderDriverKind[], pick: (driver: ProviderDriverKind) => void) => (
    <section>
      <h3 className="lg-section-title">{title}</h3>
      <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-2">
        {drivers.map((driver) => (
          <Tile key={driver} driver={driver} count={instanceCount(providers, driver)} disabled={busy} onPick={() => pick(driver)} />
        ))}
      </div>
    </section>
  );
  return (
    <Sheet open={open} onOpenChange={onOpenChange} title={t.title} description={t.description} size="wide">
      <div className="flex flex-col gap-6">
        {notice}
        {group(t.cli, CLI_DRIVERS, onQuickAdd)}
        {group(t.api, API_DRIVERS, onForm)}
        <section>
          <h3 className="lg-section-title">{t.custom}</h3>
          <button
            type="button"
            disabled={busy}
            onClick={() => onForm("openai_responses")}
            className="flex w-full items-center gap-3 rounded-xl border border-dashed border-line-strong px-3.5 py-3 text-left transition-colors hover:bg-hover disabled:opacity-50 sm:w-[calc(50%-0.3125rem)]"
          >
            <span className="grid size-7 shrink-0 place-items-center rounded-lg bg-sunken text-fg-3">
              <Plus className="size-4" aria-hidden="true" />
            </span>
            <span className="min-w-0">
              <span className="block text-[13.5px] font-medium text-fg">{t.customName}</span>
              <span className="block truncate text-[12px] text-fg-3">{t.customSub}</span>
            </span>
          </button>
        </section>
      </div>
    </Sheet>
  );
}
