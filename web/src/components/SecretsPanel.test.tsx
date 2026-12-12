// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { SecretInfo } from "../api/types";
import { SettingsProvider } from "../lib/settings";
import { SecretsPanel } from "./SecretsPanel";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const db: SecretInfo = {
  name: "db",
  length: 32,
  by: "generated",
  alphabet: "alnum",
  bits: 190,
  created: "2026-12-12T15:00:00Z",
  uses: [{ tool: "fs.write", at: "2026-12-12T15:01:00Z" }],
  short: false,
};

describe("SecretsPanel", () => {
  let host: HTMLDivElement;
  let root: Root;
  let calls: { method: string; url: string; body?: string }[];
  let secrets: SecretInfo[];

  beforeEach(() => {
    host = document.createElement("div");
    document.body.appendChild(host);
    root = createRoot(host);
    calls = [];
    secrets = [db];
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: string, init?: RequestInit) => {
        const method = init?.method ?? "GET";
        calls.push({ method, url, body: init?.body as string | undefined });
        const json = (v: unknown) => new Response(JSON.stringify(v), { status: 200 });
        if (url.endsWith("/secrets")) return json({ kept: "memory", secrets });
        if (method === "GET") return json({ name: "db", value: "s3cr3t-value-123" });
        if (method === "PUT") {
          secrets = [...secrets, { ...db, name: "api", by: "user", bits: undefined }];
          return json(secrets[1]);
        }
        secrets = [];
        return new Response(null, { status: 204 });
      }),
    );
  });
  afterEach(() => {
    act(() => root.unmount());
    host.remove();
    vi.unstubAllGlobals();
  });

  async function render(props: { mayAct: boolean; reveal?: { name: string; seq: number }; refreshKey?: number }) {
    await act(async () => {
      root.render(
        <SettingsProvider>
          <SecretsPanel sessionId="s1" refreshKey={props.refreshKey ?? 0} mayAct={props.mayAct} reveal={props.reveal} />
        </SettingsProvider>,
      );
    });
  }
  const button = (label: string) => [...host.querySelectorAll("button")].find((b) => b.textContent === label);
  const click = async (label: string) => {
    await act(async () => button(label)?.click());
  };

  it("lists names and metadata, and says when they will not survive a restart", async () => {
    await render({ mayAct: true });
    expect(host.querySelector(".secrets li")?.textContent).toContain("db");
    expect(host.textContent).toContain("32 chars");
    expect(host.textContent).toContain("lost when thord stops");
    expect(host.textContent).not.toContain("s3cr3t");
    expect(calls.map((c) => c.url)).toEqual(["/api/sessions/s1/secrets"]);
  });

  it("shows a value only when asked, and hides it again", async () => {
    await render({ mayAct: true });
    await click("show");
    expect(calls.at(-1)).toMatchObject({ method: "GET", url: "/api/sessions/s1/secrets/db" });
    expect(host.querySelector(".secret-shown code")?.textContent).toBe("s3cr3t-value-123");
    expect(host.textContent).toContain("Do not paste this into the message box");
    await click("Hide");
    expect(host.textContent).not.toContain("s3cr3t");
  });

  it("offers nothing but the list to a client that does not hold the session", async () => {
    await render({ mayAct: false, reveal: { name: "db", seq: 7 } });
    expect(host.querySelectorAll("button").length).toBe(0);
    expect(host.querySelector("form")).toBeNull();
    expect(calls.every((c) => c.url.endsWith("/secrets"))).toBe(true);
  });

  it("reveals what the agent asked to show, once per event", async () => {
    await render({ mayAct: true, reveal: { name: "db", seq: 7 } });
    expect(host.querySelector(".secret-shown code")?.textContent).toBe("s3cr3t-value-123");
    await click("Hide");
    // The same event again (a re-render) does not bring it back.
    await render({ mayAct: true, reveal: { name: "db", seq: 7 }, refreshKey: 1 });
    expect(host.querySelector(".secret-shown")).toBeNull();
  });

  it("sets and deletes", async () => {
    await render({ mayAct: true });
    const type = (el: HTMLInputElement, text: string) => {
      const set = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
      act(() => {
        set?.call(el, text);
        el.dispatchEvent(new Event("input", { bubbles: true }));
      });
    };
    const [name, value] = [...host.querySelectorAll<HTMLInputElement>(".secret-new input")];
    expect(value.type).toBe("password");
    type(name, "api");
    type(value, "sk-test-123456");
    await act(async () => {
      host.querySelector("form")?.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    });
    const put = calls.find((c) => c.method === "PUT");
    expect(put).toMatchObject({ url: "/api/sessions/s1/secrets/api", body: JSON.stringify({ value: "sk-test-123456" }) });
    expect(host.querySelectorAll(".secrets li").length).toBe(2);
    expect(value.value).toBe("");

    await click("delete");
    expect(calls.at(-2)).toMatchObject({ method: "DELETE", url: "/api/sessions/s1/secrets/db" });
    expect(host.textContent).toContain("None in this session");
  });
});
