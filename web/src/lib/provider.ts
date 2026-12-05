import type { ProviderDriverKind, ProviderReadiness, ProviderTelemetrySummary } from "@/types/telemetry";

export interface ProviderMeta {
  id: string;
  label: string;
  short: string;
  color: string;
}

const DRIVER_LABELS: Readonly<Record<string, string>> = {
  agy_acp: "Antigravity ACP",
  openai_responses: "OpenAI Responses",
  anthropic_messages: "Anthropic Messages",
  google_gemini: "Google Gemini",
  codex_app_server: "Codex App-Server",
  grok_acp: "Grok ACP",
};

const CANONICAL_DRIVER_ORDER: readonly string[] = [
  "agy_acp",
  "openai_responses",
  "anthropic_messages",
  "google_gemini",
  "codex_app_server",
  "grok_acp",
];

const BUILTIN_IDS: ReadonlySet<string> = new Set([
  "agy",
  "openai",
  "anthropic",
  "gemini",
  "codex-app-server",
  "grok-acp",
]);

export function driverLabel(driver: ProviderDriverKind): string {
  return DRIVER_LABELS[driver] ?? driver;
}

const KNOWN_PROVIDERS: Readonly<Record<string, ProviderMeta>> = {
  agy: { id: "agy", label: "Antigravity (agy)", short: "agy", color: "#06b6d4" },
  openai: { id: "openai", label: "OpenAI Platform", short: "openai", color: "#10b981" },
  anthropic: { id: "anthropic", label: "Anthropic Platform", short: "anthropic", color: "#d97706" },
  gemini: { id: "gemini", label: "Google Gemini API", short: "gemini", color: "#3b82f6" },
  "codex-app-server": { id: "codex-app-server", label: "Codex App-Server", short: "codex", color: "#14b8a6" },
  "grok-acp": { id: "grok-acp", label: "Grok ACP", short: "grok", color: "#8b5cf6" },
};

const PROVIDER_ORDER = ["agy", "openai", "anthropic", "gemini", "codex-app-server", "grok-acp"];

/** Fallback swatches for custom providers, picked deterministically from the id. */
const CUSTOM_COLORS = ["#64748b", "#e11d48", "#0ea5e9", "#a855f7", "#84cc16", "#f97316"];

function hashIndex(id: string, modulo: number): number {
  let h = 0;
  for (let i = 0; i < id.length; i += 1) h = (h * 31 + id.charCodeAt(i)) >>> 0;
  return h % modulo;
}

export function providerMeta(id: string | null | undefined): ProviderMeta {
  const clean = (id ?? "agy").trim().toLowerCase() || "agy";
  const known = KNOWN_PROVIDERS[clean];
  if (known) return known;
  return {
    id: clean,
    label: clean,
    short: clean,
    color: CUSTOM_COLORS[hashIndex(clean, CUSTOM_COLORS.length)] ?? "#64748b",
  };
}

export function sortProviderIds(ids: readonly string[]): string[] {
  return [...ids].sort((a, b) => {
    const ia = PROVIDER_ORDER.indexOf(a);
    const ib = PROVIDER_ORDER.indexOf(b);
    if (ia !== -1 && ib !== -1) return ia - ib;
    if (ia !== -1) return -1;
    if (ib !== -1) return 1;
    return a.localeCompare(b);
  });
}

/** Built-in profiles can be reset to their defaults but never removed. */
export function isBuiltinProvider(p: Pick<ProviderTelemetrySummary, "id" | "is_builtin" | "builtin">): boolean {
  return p.is_builtin ?? p.builtin ?? BUILTIN_IDS.has(p.id);
}

export function sortProviders(providers: readonly ProviderTelemetrySummary[]): ProviderTelemetrySummary[] {
  return [...providers].sort((a, b) => {
    const da = CANONICAL_DRIVER_ORDER.indexOf(a.driver);
    const db = CANONICAL_DRIVER_ORDER.indexOf(b.driver);
    if (da !== -1 && db !== -1 && da !== db) return da - db;
    if (da !== -1 && db === -1) return -1;
    if (da === -1 && db !== -1) return 1;
    if (da === -1 && db === -1 && a.driver !== b.driver) return a.driver.localeCompare(b.driver);

    const aBuiltin = isBuiltinProvider(a);
    const bBuiltin = isBuiltinProvider(b);
    if (aBuiltin !== bBuiltin) return aBuiltin ? -1 : 1;
    if (a.active !== b.active) return a.active ? -1 : 1;
    return a.id.localeCompare(b.id);
  });
}

/** Readiness reported by the gateway, derived for gateways that predate the `status` field. */
export function providerReadiness(
  p: Pick<ProviderTelemetrySummary, "status" | "enabled" | "auth_configured">,
): ProviderReadiness {
  if (p.status) return p.status;
  if (!p.enabled) return "disabled";
  return p.auth_configured ? "ready" : "missing_credentials";
}

export function isStatefulProvider(p: ProviderTelemetrySummary): boolean {
  return p.family === "stateful_session";
}

/** Codex --cli opts out of API-key auth and can clear a stored key. Only suggest it for CLI logins. */
export function providerLoginCommand(p: Pick<ProviderTelemetrySummary, "driver" | "id" | "auth_source">): string | null {
  if (p.driver === "agy_acp") return `lg provider login ${p.id}`;
  if (p.driver === "codex_app_server") return `lg provider login ${p.id}${p.auth_source === "cli/none" ? " --cli" : ""}`;
  return null;
}
