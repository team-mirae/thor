// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import type { FeedItem } from "../lib/feed";
import { SettingsProvider } from "../lib/settings";
import { Feed } from "./Feed";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("Feed", () => {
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

  function render(items: FeedItem[]) {
    act(() => {
      root.render(
        <SettingsProvider>
          <Feed items={items} openRequestId={undefined} onDecide={() => Promise.resolve()} onAnswer={() => Promise.resolve()} empty="empty" />
        </SettingsProvider>,
      );
    });
  }

  it("renders a compaction divider row", () => {
    render([
      { kind: "user", key: "e1", text: "hi", at: "2026-12-12T02:54:00Z" },
      { kind: "compacted", key: "e2", beforeTokens: 102400, afterMessages: 5, strategy: "summary" },
    ]);
    const row = host.querySelector('[role="separator"]');
    expect(row?.classList.contains("divider")).toBe(true);
    expect(row?.textContent).toBe("context compacted (summary) · 102,400 tokens → 5 messages");
  });

  it("renders subagent activity under its task row", () => {
    render([
      {
        kind: "tools",
        key: "e1",
        rows: [
          {
            callId: "t1",
            tool: "task",
            summary: "run tests",
            input: {},
            sub: [{ key: "e2", callId: "c1", tool: "bash", summary: "cargo test", result: { ok: false, summary: "exit 101" } }],
          },
        ],
      },
    ]);
    const sub = host.querySelector('ul.sub[aria-label="Subagent activity: run tests"]');
    expect(sub?.textContent).toContain("bash");
    expect(sub?.textContent).toContain("cargo test");
    expect(sub?.textContent).toContain("exit 101");
  });
});
