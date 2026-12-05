import { expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import { HarnessLogo, ProviderLogo, providerBrand } from "../src/components/Brand";
import { links, liveRequests, routeCounts, traffic, clientsByProvider } from "../src/components/providers/model";
import { ProviderRows } from "../src/components/providers/ProviderRows";
import { I18nProvider } from "../src/lib/i18n";
import { providerLoginCommand } from "../src/lib/provider";
import type { ProviderTelemetrySummary, TaskSnapshot } from "../src/types/telemetry";

const profile = (id: string, driver: ProviderTelemetrySummary["driver"], extra: Partial<ProviderTelemetrySummary> = {}) =>
  ({
    id,
    display_name: "",
    driver,
    family: driver.endsWith("_acp") || driver === "codex_app_server" ? "stateful_session" : "stateless_http",
    wire_protocol: "acp_session",
    tool_wire_mode: "native_api_tools",
    enabled: true,
    active: false,
    status: "ready",
    auth_configured: true,
    auth_source: "cli/none",
    default_model: "m",
    spill_enabled: false,
    ...extra,
  }) as ProviderTelemetrySummary;

const task = (id: string, provider: string, extra: Partial<TaskSnapshot> = {}) =>
  ({ task_id: id, provider_id: provider, harness_profile: "codex", started_at_unix_ms: Number(id), finished_at_unix_ms: 1, ...extra }) as TaskSnapshot;

test("rows show live requests, recent clients and the default on the right instance", () => {
  const agy = profile("agy", "agy_acp", { active: true });
  const work = profile("agy-work", "agy_acp");
  const vllm = profile("my-vllm", "openai_responses", { endpoint: "http://127.0.0.1:8000/v1", auth_source: "none" });
  const routed = traffic([task("3", "agy-work", { finished_at_unix_ms: null })], [task("2", "agy-work"), task("1", "agy", { harness_profile: "claude-code" })]);
  const html = renderToStaticMarkup(
    <I18nProvider>
      <ProviderRows providers={[agy, work, vllm]} live={liveRequests(routed)} clients={clientsByProvider(routed)} openId="agy-work" onOpen={() => {}} />
    </I18nProvider>,
  );
  expect(html.match(/data-live="true"/g)).toHaveLength(1);
  expect(html).toMatch(/aria-current="true"[^]*?agy-work[^]*?Answering · 1/);
  expect(html.match(/data-tone="accent"/g)?.length).toBeGreaterThanOrEqual(1);
  expect(html).toContain("Recently used by Claude Code");
  expect(html).toContain("No key needed");
  // A self-hosted OpenAI-compatible endpoint gets a monogram, not the vendor's mark.
  expect(html).toMatch(/>MV<\/span>/);
});

test("each copy of a mark owns its gradient ids", () => {
  const html = renderToStaticMarkup(
    <>
      <ProviderLogo provider={{ id: "codex-app-server", driver: "codex_app_server" }} />
      <HarnessLogo id="codex" />
    </>,
  );
  const ids = [...html.matchAll(/id="([^"]+)"/g)].map((m) => m[1]);
  expect(ids).toHaveLength(2);
  expect(new Set(ids).size).toBe(2);
  for (const id of ids) expect(html).toContain(`url(#${id})`);
});

test("vendor marks only for the vendor's own endpoint", () => {
  expect(providerBrand({ driver: "openai_responses" })).toBe("openai");
  expect(providerBrand({ driver: "openai_responses", endpoint: "https://api.openai.com/v1" })).toBe("openai");
  expect(providerBrand({ driver: "openai_responses", endpoint: "http://127.0.0.1:8000/v1" })).toBeNull();
  expect(providerBrand({ driver: "anthropic_messages", endpoint: "https://kiro.example/api" })).toBeNull();
  expect(providerBrand({ driver: "agy_acp" })).toBe("antigravity");
});

test("traffic keeps each routed turn once, newest first, and wires clients to instances", () => {
  const live = task("5", "agy", { finished_at_unix_ms: null, route: "session_pin" });
  const routed = traffic(
    [live],
    [
      live,
      task("4", "unresolved"),
      task("3", "agy", { auxiliary_task: "session_title_or_topic" } as Partial<TaskSnapshot>),
      task("2", "openai", { harness_profile: null, route: "path" }),
      task("1", "agy", { route: "default" }),
    ],
  );
  expect(routed.map((t) => t.task_id)).toEqual(["5", "2", "1"]);
  expect(links(routed).map((l) => [l.client, l.provider, l.count, l.live])).toEqual([
    ["codex", "agy", 2, true],
    ["", "openai", 1, false],
  ]);
  expect(routeCounts(routed)).toEqual({ explicit: 1, session_pin: 1, default: 1 });
  expect(routeCounts([task("9", "agy")])).toBeNull();
});

test("Codex key-based profiles are not prompted to clear their key by switching to CLI auth", () => {
  const p = { id: "codex-work", driver: "codex_app_server" as const };
  for (const auth_source of ["stored:vault", "env:OPENAI_API_KEY"]) {
    expect(providerLoginCommand({ ...p, auth_source })).toBe("lg provider login codex-work");
  }
  expect(providerLoginCommand({ ...p, auth_source: "cli/none" })).toBe("lg provider login codex-work --cli");
});
