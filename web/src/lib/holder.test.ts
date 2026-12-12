import { describe, expect, it } from "vitest";
import { ApiError } from "../api/client";
import type { HolderView } from "../api/types";
import {
  canAct,
  freeHolder,
  holderBannerKind,
  holderFromError,
  holderListKey,
  isHolderChanged,
  nextHolderState,
} from "./holder";

const you: HolderView = {
  client: "me",
  interface: "web",
  since: "2026-12-12T06:00:00Z",
  you: true,
  description: "web UI (this tab)",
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
const otherTab: HolderView = { ...terminal, client: "tab-2", interface: "web", description: "web UI (another tab)" };

describe("nextHolderState", () => {
  it("holding it yourself is never cut off", () => {
    expect(nextHolderState(freeHolder, you)).toEqual({ holder: you, cutOff: false });
  });
  it("someone else holding it from the start is held, not cut off", () => {
    const s = nextHolderState(freeHolder, terminal);
    expect(s).toEqual({ holder: terminal, cutOff: false });
    expect(holderBannerKind(s)).toBe("held");
  });
  it("you then someone else is cut off", () => {
    const s = nextHolderState(nextHolderState(freeHolder, you), terminal);
    expect(s.cutOff).toBe(true);
    expect(holderBannerKind(s)).toBe("cutOff");
  });
  it("stays cut off when the session passes on to a third client", () => {
    const cut = nextHolderState({ holder: you, cutOff: false }, terminal);
    expect(nextHolderState(cut, otherTab).cutOff).toBe(true);
  });
  it("claiming again clears cut off", () => {
    const cut = nextHolderState({ holder: you, cutOff: false }, terminal);
    const back = nextHolderState(cut, you);
    expect(back).toEqual({ holder: you, cutOff: false });
    expect(holderBannerKind(back)).toBe("none");
  });
  it("a free session (stale lease) shows no banner", () => {
    const cut = nextHolderState({ holder: you, cutOff: false }, terminal);
    const free = nextHolderState(cut, null);
    expect(free).toEqual({ holder: null, cutOff: false });
    expect(holderBannerKind(free)).toBe("none");
  });
});

describe("canAct", () => {
  it("is true when free or yours, false when someone else holds it", () => {
    expect(canAct(null)).toBe(true);
    expect(canAct(undefined)).toBe(true);
    expect(canAct(you)).toBe(true);
    expect(canAct(terminal)).toBe(false);
  });
});

describe("isHolderChanged", () => {
  it("recognises holder_changed and nothing else", () => {
    expect(isHolderChanged({ type: "holder_changed", holder: null })).toBe(true);
    expect(isHolderChanged({ type: "text_delta", seq: 3, text: "x" })).toBe(false);
    expect(isHolderChanged(null)).toBe(false);
  });
});

describe("holderFromError", () => {
  it("reads the holder from a 409 body", () => {
    const e = new ApiError(409, "held by thor in ~/x", { error: "held", holder: terminal });
    expect(holderFromError(e)).toEqual(terminal);
    expect(holderFromError(new ApiError(409, "free now", { error: "x", holder: null }))).toBeNull();
  });
  it("is undefined for other errors", () => {
    expect(holderFromError(new ApiError(400, "bad", { error: "bad" }))).toBeUndefined();
    expect(holderFromError(new ApiError(409, "busy", { error: "busy" }))).toBeUndefined();
    expect(holderFromError(new Error("x"))).toBeUndefined();
  });
});

describe("holderListKey", () => {
  it("says who holds each session in words", () => {
    expect(holderListKey(null)).toBe("holder.listFree");
    expect(holderListKey(you)).toBe("holder.listYou");
    expect(holderListKey(terminal)).toBe("holder.listTerminal");
    expect(holderListKey(otherTab)).toBe("holder.listWeb");
    expect(holderListKey({ ...terminal, interface: "acp" })).toBe("holder.listEditor");
  });
});
