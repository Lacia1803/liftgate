import type * as React from "react";
import { useId, useMemo } from "react";
import { BRAND_SVG, type Brand, ID_SUFFIX } from "@/lib/brands";
import { harnessMeta } from "@/lib/harness";
import { providerMeta } from "@/lib/provider";
import { cn } from "@/lib/utils";
import type { ProviderDriverKind } from "@/types/telemetry";

/** Drivers whose mark identifies them whatever the profile is called. */
const DRIVER_BRAND: Partial<Record<ProviderDriverKind, Brand>> = {
  agy_acp: "antigravity",
  codex_app_server: "codex",
  grok_acp: "grok",
};

/** HTTP drivers show the vendor mark only for the vendor's own endpoint. */
const HTTP_BRAND: Partial<Record<ProviderDriverKind, readonly [Brand, RegExp]>> = {
  openai_responses: ["openai", /(^|\.)openai\.com$/],
  anthropic_messages: ["anthropic", /(^|\.)anthropic\.com$/],
  google_gemini: ["gemini", /(^|\.)googleapis\.com$/],
};

const HARNESS_BRAND: Readonly<Record<string, Brand>> = {
  codex: "codex",
  "claude-code": "claudecode",
  opencode: "opencode",
  omp: "omp",
};

/** The vendor mark for a provider, or `null` for a custom or self-hosted endpoint. */
export function providerBrand(p: { driver: ProviderDriverKind; endpoint?: string | null }): Brand | null {
  const fixed = DRIVER_BRAND[p.driver];
  if (fixed) return fixed;
  const http = HTTP_BRAND[p.driver];
  if (!http) return null;
  if (!p.endpoint) return http[0];
  try {
    return http[1].test(new URL(p.endpoint).hostname) ? http[0] : null;
  } catch {
    return null;
  }
}

export function harnessBrand(id: string | null | undefined): Brand | null {
  return (id && HARNESS_BRAND[id]) || null;
}

/** One or two letters standing in for a mark. */
export function monogram(name: string): string {
  const parts = name.split(/[^\p{L}\p{N}]+/u).filter(Boolean);
  const [first = "?", second] = parts;
  // Two words give two capital initials (my-vllm → MV); one word gives its first two letters (Generic → Ge).
  if (second) return (first.charAt(0) + second.charAt(0)).toUpperCase();
  return first.charAt(0).toUpperCase() + first.slice(1, 2);
}

function Mark({
  brand,
  fallback,
  color,
  size,
  className,
}: {
  brand: Brand | null;
  fallback: string;
  color: string;
  size: number;
  className?: string;
}): React.JSX.Element {
  const box = { width: size, height: size };
  const scope = useId().replace(/[^\w-]/g, "");
  const html = useMemo(() => (brand ? BRAND_SVG[brand].split(ID_SUFFIX).join(scope) : null), [brand, scope]);
  if (html !== null) {
    return (
      <span
        aria-hidden="true"
        className={cn("inline-grid shrink-0 place-items-center text-fg [&>svg]:size-full", className)}
        style={box}
        // Static, vendored markup (src/lib/brands.ts), never user input.
        dangerouslySetInnerHTML={{ __html: html }}
      />
    );
  }
  return (
    <span
      aria-hidden="true"
      className={cn("inline-grid shrink-0 place-items-center rounded-[28%] font-semibold leading-none", className)}
      style={{
        ...box,
        fontSize: Math.round(size * 0.42),
        color,
        background: `color-mix(in srgb, ${color} 14%, var(--lg-surface))`,
      }}
    >
      {monogram(fallback)}
    </span>
  );
}

export function ProviderLogo({
  provider,
  size = 24,
  className,
}: {
  provider: { id: string; driver: ProviderDriverKind; endpoint?: string | null };
  size?: number;
  className?: string;
}): React.JSX.Element {
  return (
    <Mark
      brand={providerBrand(provider)}
      fallback={provider.id}
      color={providerMeta(provider.id).color}
      size={size}
      className={className}
    />
  );
}

export function HarnessLogo({
  id,
  size = 20,
  className,
}: {
  id: string | null | undefined;
  size?: number;
  className?: string;
}): React.JSX.Element {
  const meta = harnessMeta(id);
  return <Mark brand={harnessBrand(id)} fallback={meta.label} color={meta.color} size={size} className={className} />;
}

/** The Liftgate mark: a gate whose lintel lifts, in the theme's own colours. */
export function LiftgateMark({ size = 26, className }: { size?: number; className?: string }): React.JSX.Element {
  return <Mark brand="liftgate" fallback="Liftgate" color="var(--lg-fg)" size={size} className={className} />;
}
