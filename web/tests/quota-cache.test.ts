import { expect, spyOn, test } from "bun:test";
import { HttpGatewayClient } from "../src/lib/api";

test("a periodic quota read cannot request a forced CLI refresh", async () => {
  const fetch = spyOn(globalThis, "fetch").mockResolvedValue(Response.json({ providers: [] }));
  try {
    const client = new HttpGatewayClient("http://127.0.0.1:8787", "");
    await client.quota({ provider: "codex-work", cacheOnly: true, refresh: true });
    const [address, options] = fetch.mock.calls[0];
    const query = new URL(String(address)).searchParams;
    expect(query.get("provider")).toBe("codex-work");
    expect(query.get("cache_only")).toBe("1");
    expect(query.has("refresh")).toBe(false);
    expect(new Headers(options.headers).get("x-liftgate-client")).toBe("dashboard");
  } finally {
    fetch.mockRestore();
  }
});
