import type * as React from "react";
import { ChevronRight, Star } from "lucide-react";
import { HarnessLogo, ProviderLogo } from "@/components/Brand";
import { Dot, type Tone } from "@/components/ui";
import { harnessMeta } from "@/lib/harness";
import { useI18n } from "@/lib/i18n";
import { providerReadiness } from "@/lib/provider";
import { cn } from "@/lib/utils";
import type { ProviderReadiness, ProviderTelemetrySummary } from "@/types/telemetry";
import { credentialOf, hostOf } from "./model";

export const READINESS_TONE: Record<ProviderReadiness, Tone> = {
  ready: "ok",
  missing_credentials: "warn",
  disabled: "neutral",
  unknown: "neutral",
};

/** A readable name; built-in display names are long, so the id is kept beside them. */
export const titleOf = (p: Pick<ProviderTelemetrySummary, "id" | "display_name">): string => p.display_name || p.id;

/** How the instance signs in, or why it cannot answer. */
export function ProviderStatus({ p, live }: { p: ProviderTelemetrySummary; live: number }): React.JSX.Element {
  const { m } = useI18n();
  const t = m.providers;
  const readiness = providerReadiness(p);
  if (live > 0) {
    return (
      <span className="inline-flex items-center gap-1.5 whitespace-nowrap text-[12px] text-accent">
        <Dot tone="accent" live />
        {t.page.live(live)}
      </span>
    );
  }
  if (readiness !== "ready") {
    return (
      <span className={cn("inline-flex items-center gap-1.5 whitespace-nowrap text-[12px]", readiness === "missing_credentials" ? "text-warn" : "text-fg-4")}>
        <Dot tone={READINESS_TONE[readiness]} />
        {t.status[readiness]}
      </span>
    );
  }
  return (
    <span className="inline-flex items-center gap-1.5 whitespace-nowrap text-[12px] text-fg-3">
      <Dot tone="ok" />
      <CredentialLabel source={p.auth_source} />
    </span>
  );
}

/** How an instance signs in, in words. Environment variable names and unknown sources stay verbatim. */
export function CredentialLabel({ source }: { source: string }): React.ReactNode {
  const { m } = useI18n();
  const credential = credentialOf(source);
  if (credential.kind === "env") return <code className="lg-num">{credential.name}</code>;
  if (credential.kind === "other") return <code className="lg-num">{credential.raw}</code>;
  return m.providers.page.credential[credential.kind];
}

/** Up to three clients that used an instance, overlapped like a stack of chips. */
export function ClientStack({ clients }: { clients: readonly { id: string; count: number }[] }): React.JSX.Element | null {
  const { m } = useI18n();
  if (clients.length === 0) return null;
  const names = clients.map((c) => harnessMeta(c.id).label).join(", ");
  return (
    <span className="flex items-center" title={m.providers.page.usedBy(names)}>
      {clients.slice(0, 3).map((c, i) => (
        <span
          key={c.id}
          className={cn("grid size-6 place-items-center rounded-full border border-line bg-surface", i > 0 && "-ml-1.5")}
        >
          <HarnessLogo id={c.id} size={14} />
        </span>
      ))}
    </span>
  );
}

/** Every instance as one row: mark, name, where it runs and how it signs in. */
export function ProviderRows({
  providers,
  live,
  clients,
  openId,
  onOpen,
}: {
  providers: readonly ProviderTelemetrySummary[];
  live: ReadonlyMap<string, number>;
  clients: ReadonlyMap<string, readonly { id: string; count: number }[]>;
  openId: string | null;
  onOpen: (id: string) => void;
}): React.JSX.Element {
  const { m } = useI18n();
  const t = m.providers;
  return (
    <section className="lg-card overflow-hidden" aria-label={m.shell.views.providers}>
      <ul className="m-0 list-none p-0">
        {providers.map((p) => {
          const where = hostOf(p.endpoint) ?? t.localCli;
          return (
            <li key={p.id} className="border-t border-line first:border-t-0">
              <button
                type="button"
                aria-current={p.id === openId ? "true" : undefined}
                onClick={() => onOpen(p.id)}
                className={cn(
                  "grid w-full grid-cols-[auto_minmax(0,1fr)_auto_auto] items-center gap-x-4 px-5 py-3 text-left transition-colors hover:bg-hover aria-[current=true]:bg-hover",
                  !p.enabled && "text-fg-3",
                )}
              >
                <ProviderLogo provider={p} size={30} className={cn(!p.enabled && "opacity-50 grayscale")} />
                <span className="min-w-0">
                  <span className="flex min-w-0 items-center gap-2">
                    <span className={cn("truncate text-[14px] font-medium", p.enabled ? "text-fg" : "text-fg-3")}>{titleOf(p)}</span>
                    {p.active && (
                      <span className="lg-pill shrink-0" data-tone="accent">
                        <Star className="size-3" aria-hidden="true" />
                        {t.isDefault}
                      </span>
                    )}
                  </span>
                  <span className="mt-0.5 block truncate text-[12px] text-fg-3">
                    <span className="lg-num">{p.id}</span> · {where} · <span className="lg-num">{p.default_model}</span>
                  </span>
                </span>
                <span className="hidden items-center gap-4 sm:flex">
                  <ClientStack clients={clients.get(p.id) ?? []} />
                  <ProviderStatus p={p} live={live.get(p.id) ?? 0} />
                </span>
                <ChevronRight className="size-4 text-fg-4" aria-hidden="true" />
              </button>
            </li>
          );
        })}
      </ul>
    </section>
  );
}
