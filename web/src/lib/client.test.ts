// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { api } from "../api/client";
import { CLIENT_KEY, clientId, resetClientIdForTests } from "./client";

describe("clientId", () => {
  beforeEach(() => {
    sessionStorage.clear();
    resetClientIdForTests();
  });
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("is generated once and kept in sessionStorage", () => {
    const id = clientId();
    expect(id).toMatch(/^[0-9a-f-]{32,36}$/);
    expect(sessionStorage.getItem(CLIENT_KEY)).toBe(id);
    expect(clientId()).toBe(id);
  });

  it("reuses the id already in sessionStorage (same tab, after a reload)", () => {
    sessionStorage.setItem(CLIENT_KEY, "stored-id");
    expect(clientId()).toBe("stored-id");
  });

  it("falls back to random hex without crypto.randomUUID", () => {
    vi.stubGlobal("crypto", { getRandomValues: (a: Uint8Array) => a.fill(171) });
    expect(clientId()).toBe("ab".repeat(16));
  });

  it("goes on the event stream URL", () => {
    sessionStorage.setItem(CLIENT_KEY, "a b/c");
    expect(api.eventsUrl("s1", 7)).toBe("/api/sessions/s1/events?after=7&client=a%20b%2Fc");
  });

  it("goes in the X-Thor-Client header", async () => {
    sessionStorage.setItem(CLIENT_KEY, "tab-1");
    const fetchMock = vi.fn(async () => new Response("[]", { status: 200 }));
    vi.stubGlobal("fetch", fetchMock);
    await api.sessions();
    const init = (fetchMock.mock.calls[0] as unknown as [string, RequestInit])[1];
    expect((init.headers as Record<string, string>)["X-Thor-Client"]).toBe("tab-1");
  });

  it("keeps the JSON body of an error", async () => {
    const holder = { client: "x", interface: "cli", since: "2026-12-12T06:04:00Z", you: false, description: "thor" };
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => new Response(JSON.stringify({ error: "held by thor", holder }), { status: 409 })),
    );
    await expect(api.stop("s1")).rejects.toMatchObject({ status: 409, message: "held by thor", body: { holder } });
  });
});
