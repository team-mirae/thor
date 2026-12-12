// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Holder, HolderView } from "../api/types";
import { formatTime } from "../lib/format";
import { resetClientIdForTests } from "../lib/client";
import { canAct } from "../lib/holder";
import { SettingsProvider, useT } from "../lib/settings";
import { useSessionStream } from "../lib/useSessionStream";
import { Composer } from "./Composer";
import { HolderBanner } from "./HolderBanner";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const you: HolderView = {
  client: "me",
  interface: "web",
  since: "2026-12-12T06:00:00Z",
  you: true,
  description: "web UI in this tab",
};
const terminal: HolderView = {
  client: "cli-1",
  interface: "cli",
  pid: 1234,
  host: "mbp",
  label: "thor in ~/Projects/atlas",
  since: "2026-12-12T06:04:00Z",
  heartbeat: "2026-12-12T06:12:31Z",
  you: false,
  description: "thor in ~/Projects/atlas (terminal, pid 1234)",
};

let host: HTMLDivElement;
let root: Root;

beforeEach(() => {
  localStorage.clear();
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
});
afterEach(() => {
  act(() => root.unmount());
  host.remove();
  vi.unstubAllGlobals();
});

const flush = async () => {
  for (let i = 0; i < 5; i++) await act(async () => {});
};

function button(label: string): HTMLButtonElement | undefined {
  return [...host.querySelectorAll("button")].find((b) => b.textContent?.includes(label));
}

describe("HolderBanner", () => {
  function render(holder: Holder, cutOff: boolean, onClaim = vi.fn(async () => {})) {
    act(() => {
      root.render(
        <SettingsProvider>
          <HolderBanner holder={holder} cutOff={cutOff} onClaim={onClaim} />
        </SettingsProvider>,
      );
    });
    return onClaim;
  }

  it("says who holds it and offers Claim this session", () => {
    const onClaim = render(terminal, false);
    const status = host.querySelector('[role="status"]');
    expect(status?.textContent).toBe(
      `HELD BY ${terminal.description} since ${formatTime(terminal.since)} · you are viewing`,
    );
    act(() => button("Claim this session")!.click());
    expect(onClaim).toHaveBeenCalledTimes(1);
  });

  it("says CUT OFF after being cut off and offers Take it back", () => {
    render(terminal, true);
    expect(host.querySelector('[role="status"]')?.textContent).toBe(
      `CUT OFF - claimed by ${terminal.description} at ${formatTime(terminal.since)} · you are viewing`,
    );
    expect(host.querySelector(".tag")?.textContent).toBe("CUT OFF");
    expect(button("Take it back")).toBeTruthy();
  });

  it("shows nothing when the session is free or yours", () => {
    render(null, false);
    expect(host.textContent).toBe("");
    render(you, false);
    expect(host.textContent).toBe("");
  });

  it("shows a failed claim inline", async () => {
    render(terminal, false, vi.fn(async () => Promise.reject(new Error("thord is not reachable"))));
    await act(async () => button("Claim this session")!.click());
    expect(host.querySelector('[role="alert"]')?.textContent).toContain("thord is not reachable");
  });
});

describe("Composer while another client holds the session", () => {
  it("is disabled and says why", () => {
    act(() => {
      root.render(
        <SettingsProvider>
          <Composer sessionId="s1" state="idle" lockedNotice={`Held by ${terminal.description} · claim the session to send messages`} />
        </SettingsProvider>,
      );
    });
    const ta = host.querySelector("textarea")!;
    expect(ta.disabled).toBe(true);
    expect(ta.placeholder).toBe(`Held by ${terminal.description} · claim the session to send messages`);
    expect(button("Send")!.disabled).toBe(true);
  });

  it("is enabled when there is no notice", () => {
    act(() => {
      root.render(
        <SettingsProvider>
          <Composer sessionId="s1" state="idle" />
        </SettingsProvider>,
      );
    });
    expect(host.querySelector("textarea")!.disabled).toBe(false);
  });
});

// A fake EventSource the test can push messages through.
class FakeEventSource {
  static last: FakeEventSource | null = null;
  url: string;
  onopen: (() => void) | null = null;
  onmessage: ((m: MessageEvent<string>) => void) | null = null;
  onerror: (() => void) | null = null;
  closed = false;
  constructor(url: string) {
    this.url = url;
    FakeEventSource.last = this;
  }
  close() {
    this.closed = true;
  }
  emit(data: unknown) {
    this.onmessage?.({ data: JSON.stringify(data) } as MessageEvent<string>);
  }
}

function Harness() {
  const t = useT();
  const s = useSessionStream("s1");
  const notice =
    canAct(s.holder) || !s.holder
      ? null
      : t(s.cutOff ? "holder.composerCutOff" : "holder.composerHeld", { description: s.holder.description });
  return (
    <>
      <HolderBanner
        holder={s.holder}
        cutOff={s.cutOff}
        onClaim={async () => s.setHolder({ ...you, since: "2026-12-12T06:20:00Z" })}
      />
      <p id="items">{s.feed.items.length}</p>
      <Composer sessionId="s1" state={s.feed.session?.state} lockedNotice={notice} onHolder={s.setHolder} />
    </>
  );
}

describe("useSessionStream holder", () => {
  it("is cut off when the holder moves from this tab to someone else, and takes it back", async () => {
    sessionStorage.setItem("thor.client", "me");
    resetClientIdForTests();
    const session = {
      id: "s1",
      title: "t",
      endpoint: "anthropic",
      cwd: "/tmp",
      state: "idle",
      created_at: "2026-12-12T06:00:00Z",
      updated_at: "2026-12-12T06:00:00Z",
      usage: { input_tokens: 0, output_tokens: 0 },
      holder: you,
    };
    vi.stubGlobal("EventSource", FakeEventSource);
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => new Response(JSON.stringify({ session, events: [], holder: you }), { status: 200 })),
    );
    act(() => {
      root.render(
        <SettingsProvider>
          <Harness />
        </SettingsProvider>,
      );
    });
    await flush();
    expect(FakeEventSource.last?.url).toContain("client=me");
    expect(host.querySelector(".holder")).toBeNull();
    expect(host.querySelector("textarea")!.disabled).toBe(false);

    act(() => FakeEventSource.last!.emit({ type: "holder_changed", holder: terminal }));
    expect(host.querySelector(".holder [role=status]")?.textContent).toContain(
      `CUT OFF - claimed by ${terminal.description}`,
    );
    expect(host.querySelector("textarea")!.disabled).toBe(true);
    expect(host.querySelector("textarea")!.placeholder).toBe(
      `Cut off - claimed by ${terminal.description} · take it back to send messages`,
    );
    // holder_changed never reaches the feed.
    expect(host.querySelector("#items")?.textContent).toBe("0");

    await act(async () => button("Take it back")!.click());
    expect(host.querySelector(".holder")).toBeNull();
    expect(host.querySelector("textarea")!.disabled).toBe(false);
  });

  it("shows HELD BY when someone else held it from the start", async () => {
    const session = {
      id: "s1",
      title: "t",
      endpoint: "anthropic",
      cwd: "/tmp",
      state: "idle",
      created_at: "2026-12-12T06:00:00Z",
      updated_at: "2026-12-12T06:00:00Z",
      usage: { input_tokens: 0, output_tokens: 0 },
    };
    vi.stubGlobal("EventSource", FakeEventSource);
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => new Response(JSON.stringify({ session, events: [], holder: terminal }), { status: 200 })),
    );
    act(() => {
      root.render(
        <SettingsProvider>
          <Harness />
        </SettingsProvider>,
      );
    });
    await flush();
    expect(host.querySelector(".holder [role=status]")?.textContent).toContain(`HELD BY ${terminal.description}`);
    expect(button("Claim this session")).toBeTruthy();
    expect(host.querySelector("textarea")!.disabled).toBe(true);
  });
});
