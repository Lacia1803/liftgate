import type { ProviderDriverKind, ProviderTelemetrySummary, TaskSnapshot } from "@/types/telemetry";

/** Which routing rule chose a turn's provider (`TaskSnapshot.route`). */
export type RouteSource = NonNullable<TaskSnapshot["route"]>;

/** How a provider authenticates, from its `auth_source` label. */
export type Credential =
  | { kind: "cli" }
  | { kind: "env"; name: string }
  | { kind: "stored" }
  | { kind: "none" }
  | { kind: "other"; raw: string };

export function credentialOf(authSource: string): Credential {
  if (authSource.startsWith("cli")) return { kind: "cli" };
  if (authSource.startsWith("env:")) return { kind: "env", name: authSource.slice(4) };
  if (authSource.startsWith("stored")) return { kind: "stored" };
  if (authSource === "none" || authSource === "") return { kind: "none" };
  return { kind: "other", raw: authSource };
}

/** Host of an endpoint URL, or `null` for a local CLI or a malformed URL. */
export function hostOf(endpoint: string | null | undefined): string | null {
  if (!endpoint) return null;
  try {
    return new URL(endpoint).host;
  } catch {
    return null;
  }
}

/** A turn that reached a provider. */
export type Routed = TaskSnapshot & { provider_id: string };

/** Requests a person or agent made, newest first: no gateway side requests, nothing unroutable. */
export function traffic(active: readonly TaskSnapshot[], recent: readonly TaskSnapshot[]): Routed[] {
  const seen = new Set<string>();
  const out: Routed[] = [];
  for (const task of [...active, ...recent]) {
    const { provider_id } = task;
    if (seen.has(task.task_id) || task.auxiliary_task || !provider_id || provider_id === "unresolved") continue;
    seen.add(task.task_id);
    out.push({ ...task, provider_id });
  }
  return out.sort((a, b) => b.started_at_unix_ms - a.started_at_unix_ms);
}

export const isLive = (task: Pick<TaskSnapshot, "finished_at_unix_ms">): boolean => task.finished_at_unix_ms === null;

/** The client a turn came from; turns with no detected client share the empty id, shown as Unknown. */
export const clientOf = (task: Pick<TaskSnapshot, "harness_profile">): string => task.harness_profile ?? "";

export function liveRequests(tasks: ReadonlyArray<Pick<TaskSnapshot, "provider_id" | "finished_at_unix_ms">>): Map<string, number> {
  const counts = new Map<string, number>();
  for (const task of tasks) {
    if (task.provider_id && isLive(task)) counts.set(task.provider_id, (counts.get(task.provider_id) ?? 0) + 1);
  }
  return counts;
}

/** Clients that used each provider, most frequent first. */
export function clientsByProvider(tasks: readonly Routed[]): Map<string, { id: string; count: number }[]> {
  const counts = new Map<string, Map<string, number>>();
  for (const task of tasks) {
    const byClient = counts.get(task.provider_id) ?? new Map<string, number>();
    byClient.set(clientOf(task), (byClient.get(clientOf(task)) ?? 0) + 1);
    counts.set(task.provider_id, byClient);
  }
  return new Map(
    [...counts].map(([provider, byClient]) => [
      provider,
      [...byClient].map(([id, count]) => ({ id, count })).sort((a, b) => b.count - a.count || a.id.localeCompare(b.id)),
    ]),
  );
}

/** One client → provider connection in the routing map. */
export interface Link {
  client: string;
  provider: string;
  count: number;
  /** A request on this connection is in flight. */
  live: boolean;
  /** The newest request on this connection. */
  latest: Routed;
}

/** Connections from newest to oldest; `tasks` must be newest first. */
export function links(tasks: readonly Routed[]): Link[] {
  const byKey = new Map<string, Link>();
  for (const task of tasks) {
    const key = clientOf(task) + "\u0000" + task.provider_id;
    const link = byKey.get(key);
    if (link) {
      link.count += 1;
      link.live ||= isLive(task);
    } else {
      byKey.set(key, { client: clientOf(task), provider: task.provider_id, count: 1, live: isLive(task), latest: task });
    }
  }
  return [...byKey.values()];
}

/** Requests per routing rule, or `null` when the gateway does not report rules. */
export function routeCounts(tasks: readonly TaskSnapshot[]): Record<"explicit" | "session_pin" | "default", number> | null {
  const counts = { explicit: 0, session_pin: 0, default: 0 };
  let reported = false;
  for (const { route } of tasks) {
    if (!route) continue;
    reported = true;
    if (route === "path" || route === "header") counts.explicit += 1;
    else if (route === "session_pin") counts.session_pin += 1;
    else if (route === "default") counts.default += 1;
  }
  return reported ? counts : null;
}

/** Drivers whose instances sign in through their own CLI, so the gateway can add one in a click. */
export const CLI_DRIVERS: readonly ProviderDriverKind[] = ["agy_acp", "codex_app_server", "grok_acp"];
/** Drivers that need an API key and an endpoint. */
export const API_DRIVERS: readonly ProviderDriverKind[] = ["openai_responses", "anthropic_messages", "google_gemini"];

export function instanceCount(providers: readonly Pick<ProviderTelemetrySummary, "driver">[], driver: ProviderDriverKind): number {
  return providers.filter((p) => p.driver === driver).length;
}
