// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { SettingsView } from "../api/types";
import { CLIENT_KEY, resetClientIdForTests } from "../lib/client";
import { formatTime } from "../lib/format";
import { SettingsProvider } from "../lib/settings";
import { DefaultsSection } from "./DefaultsSection";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const view: SettingsView = {
  config_path: "/Users/me/.config/thor/thor.toml",
  default_endpoint: "anthropic",
  endpoints: [
    {
      name: "anthropic",
      protocol: "anthropic",
      base_url: "https://api.anthropic.com",
      model: "claude-opus-5-5",
      effort: null,
      fast: false,
      effort_levels: ["low", "medium", "high"],
      fast_supported: true,
    },
    {
      name: "local",
      protocol: "openai",
      base_url: "http://localhost:8080/v1",
      model: "qwen",
      effort: null,
      fast: false,
      effort_levels: [],
      fast_supported: false,
    },
  ],
};

type Call = { url: string; init: RequestInit };
let host: HTMLDivElement;
let root: Root;
let calls: Call[];

function stubFetch(handler: (url: string, init: RequestInit) => Response) {
  calls = [];
  vi.stubGlobal(
    "fetch",
    vi.fn(async (url: string, init: RequestInit) => {
      calls.push({ url, init });
      return handler(url, init);
    }),
  );
}

const json = (body: unknown, status = 200) => new Response(JSON.stringify(body), { status });
const flush = async () => {
  for (let i = 0; i < 5; i++) await act(async () => {});
};

beforeEach(() => {
  localStorage.clear();
  sessionStorage.setItem(CLIENT_KEY, "tab-42");
  resetClientIdForTests();
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
});
afterEach(() => {
  act(() => root.unmount());
  host.remove();
  vi.unstubAllGlobals();
});

async function render(onSaved = vi.fn()) {
  act(() => {
    root.render(
      <SettingsProvider>
        <DefaultsSection onSaved={onSaved} />
      </SettingsProvider>,
    );
  });
  await flush();
  return onSaved;
}

function effortGroup(name: string) {
  return host.querySelector(`[role="group"][aria-label="Default effort: ${name}"]`)!;
}
function buttonIn(el: Element, label: string) {
  return [...el.querySelectorAll("button")].find((b) => b.textContent === label)!;
}

describe("DefaultsSection", () => {
  it("shows the config path and what each endpoint supports", async () => {
    stubFetch(() => json(view));
    await render();
    expect(host.textContent).toContain("Saved to ~/.config/thor/thor.toml.");
    expect(host.textContent).toContain("running sessions keep theirs");
    expect(host.textContent).toContain("Not supported by this endpoint");
    expect(host.textContent).toContain("Not offered for this model");
    expect(buttonIn(effortGroup("anthropic"), "Model decides").getAttribute("aria-pressed")).toBe("true");
  });

  it("saves an effort with PUT /api/endpoints/<name> and says where and when", async () => {
    const savedAt = "2026-12-12T06:12:00Z";
    stubFetch((_url, init) => {
      if (init.method === "PUT") {
        const next = structuredClone(view);
        next.endpoints[0].effort = "high";
        return json({ ...next, saved_at: savedAt });
      }
      return json(view);
    });
    const onSaved = await render();
    await act(async () => buttonIn(effortGroup("anthropic"), "high").click());
    await flush();

    const put = calls.find((c) => c.init.method === "PUT")!;
    expect(put.url).toBe("/api/endpoints/anthropic");
    expect(JSON.parse(put.init.body as string)).toEqual({ effort: "high" });
    expect((put.init.headers as Record<string, string>)["X-Thor-Client"]).toBe("tab-42");

    const status = [...host.querySelectorAll('[role="status"]')].map((s) => s.textContent);
    expect(status).toContain(`Saved to ~/.config/thor/thor.toml at ${formatTime(savedAt)}`);
    expect(buttonIn(effortGroup("anthropic"), "high").getAttribute("aria-pressed")).toBe("true");
    expect(onSaved).toHaveBeenCalledTimes(1);
  });

  it("clears the effort with null when the model decides", async () => {
    const withEffort = structuredClone(view);
    withEffort.endpoints[0].effort = "low";
    stubFetch((_url, init) => json(init.method === "PUT" ? { ...view, saved_at: "2026-12-12T06:12:00Z" } : withEffort));
    await render();
    await act(async () => buttonIn(effortGroup("anthropic"), "Model decides").click());
    await flush();
    const put = calls.find((c) => c.init.method === "PUT")!;
    expect(JSON.parse(put.init.body as string)).toEqual({ effort: null });
  });

  it("shows a 400 inline next to the setting", async () => {
    stubFetch((_url, init) =>
      init.method === "PUT" ? json({ error: "effort \"high\" is not one of low, medium" }, 400) : json(view),
    );
    const onSaved = await render();
    await act(async () => buttonIn(effortGroup("anthropic"), "high").click());
    await flush();
    const alert = host.querySelector('[role="alert"]');
    expect(alert?.textContent).toContain('effort "high" is not one of low, medium');
    expect(onSaved).not.toHaveBeenCalled();
  });

  it("saves the default endpoint with PUT /api/settings", async () => {
    stubFetch((_url, init) =>
      json(init.method === "PUT" ? { ...view, default_endpoint: "local", saved_at: "2026-12-12T06:12:00Z" } : view),
    );
    await render();
    const group = host.querySelector('[role="group"][aria-label="Default endpoint"]')!;
    await act(async () => buttonIn(group, "local").click());
    await flush();
    const put = calls.find((c) => c.init.method === "PUT")!;
    expect(put.url).toBe("/api/settings");
    expect(JSON.parse(put.init.body as string)).toEqual({ default_endpoint: "local" });
    expect(buttonIn(group, "local").getAttribute("aria-pressed")).toBe("true");
  });

  it("loads models and shows a provider error inline", async () => {
    stubFetch((url) =>
      url.endsWith("/models") ? json({ error: "401 invalid x-api-key" }, 502) : json(view),
    );
    await render();
    const load = [...host.querySelectorAll("button")].find((b) => b.textContent === "Load models")!;
    await act(async () => load.click());
    await flush();
    expect(calls.some((c) => c.url === "/api/endpoints/anthropic/models")).toBe(true);
    expect(host.querySelector('[role="alert"]')?.textContent).toContain("401 invalid x-api-key");
  });

  it("shows a load failure with retry", async () => {
    stubFetch(() => json({ error: "boom" }, 500));
    await render();
    expect(host.querySelector('[role="alert"]')?.textContent).toContain("boom");
    expect([...host.querySelectorAll("button")].some((b) => b.textContent === "Retry")).toBe(true);
  });
});
