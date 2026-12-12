// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Decision } from "../api/types";
import { decisionForKey, isSendKey } from "../lib/keys";
import { SettingsProvider } from "../lib/settings";
import { PermissionCard } from "./PermissionCard";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("decisionForKey", () => {
  it("maps A to allow once and D to deny", () => {
    expect(decisionForKey({ key: "a" })).toBe("allow_once");
    expect(decisionForKey({ key: "A" })).toBe("allow_once");
    expect(decisionForKey({ key: "d" })).toBe("deny");
  });
  it("never maps a key to always allow", () => {
    for (const key of "abcdefghijklmnopqrstuvwxyz") {
      expect(decisionForKey({ key })).not.toBe("allow_always");
    }
  });
  it("ignores modifiers, repeats and typing in fields", () => {
    expect(decisionForKey({ key: "a", metaKey: true })).toBeNull();
    expect(decisionForKey({ key: "d", ctrlKey: true })).toBeNull();
    expect(decisionForKey({ key: "a", repeat: true })).toBeNull();
    const ta = document.createElement("textarea");
    expect(decisionForKey({ key: "a", target: ta })).toBeNull();
    const button = document.createElement("button");
    expect(decisionForKey({ key: "a", target: button })).toBe("allow_once");
  });
});

describe("isSendKey", () => {
  it("follows the Send with setting", () => {
    expect(isSendKey({ key: "Enter", metaKey: true }, "mod-enter")).toBe(true);
    expect(isSendKey({ key: "Enter", ctrlKey: true }, "mod-enter")).toBe(true);
    expect(isSendKey({ key: "Enter" }, "mod-enter")).toBe(false);
    expect(isSendKey({ key: "Enter" }, "enter")).toBe(true);
    expect(isSendKey({ key: "Enter", shiftKey: true }, "enter")).toBe(false);
    expect(isSendKey({ key: "Enter", isComposing: true }, "enter")).toBe(false);
  });
});

describe("PermissionCard", () => {
  let host: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    host = document.createElement("div");
    document.body.appendChild(host);
    root = createRoot(host);
  });
  afterEach(() => {
    act(() => root.unmount());
    host.remove();
  });

  function render(keysActive: boolean, onDecide: (d: Decision) => Promise<void>) {
    act(() => {
      root.render(
        <SettingsProvider>
          <PermissionCard
            tool="bash"
            summary="cargo test --workspace"
            rule="bash(cargo *)"
            alwaysPattern="bash(cargo test *)"
            keysActive={keysActive}
            onDecide={onDecide}
          />
        </SettingsProvider>,
      );
    });
  }

  const press = async (key: string, target: EventTarget = window) => {
    await act(async () => {
      target.dispatchEvent(new KeyboardEvent("keydown", { key, bubbles: true }));
    });
  };

  it("allows once on A and denies on D", async () => {
    const onDecide = vi.fn(() => Promise.resolve());
    render(true, onDecide);
    await press("a");
    expect(onDecide).toHaveBeenLastCalledWith("allow_once");

    const onDeny = vi.fn(() => Promise.resolve());
    act(() => root.unmount());
    root = createRoot(host);
    render(true, onDeny);
    await press("d");
    expect(onDeny).toHaveBeenCalledWith("deny");
  });

  it("ignores keys when not the active request or when typing", async () => {
    const onDecide = vi.fn(() => Promise.resolve());
    render(false, onDecide);
    await press("a");
    expect(onDecide).not.toHaveBeenCalled();

    render(true, onDecide);
    const ta = document.createElement("textarea");
    document.body.appendChild(ta);
    await press("a", ta);
    expect(onDecide).not.toHaveBeenCalled();
    ta.remove();
  });

  it("shows the always-allow pattern and reports errors inline", async () => {
    const onDecide = vi.fn(() => Promise.reject(new Error("request expired")));
    render(true, onDecide);
    expect(host.textContent).toContain("Always allow bash(cargo test *)");
    await press("d");
    expect(host.querySelector('[role="alert"]')?.textContent).toContain("request expired");
  });
});
