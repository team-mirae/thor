import { describe, expect, it } from "vitest";
import type { Session, SessionEvent } from "../api/types";
import { applyEvent, buildFeed, emptyFeed, feedReducer, openPermission } from "./feed";

const at = "2026-12-12T05:04:00Z";
const session: Session = {
  id: "a3f9c2",
  title: "summarise this repo",
  endpoint: "pxpipe",
  cwd: "/Users/me/Projects/atlas",
  state: "idle",
  created_at: at,
  updated_at: at,
  usage: { input_tokens: 0, output_tokens: 0 },
};

let seq = 0;
const ev = (e: Record<string, unknown>): SessionEvent => ({ seq: ++seq, at, ...e }) as SessionEvent;

describe("feed reducer", () => {
  it("concatenates text_delta into one assistant message", () => {
    seq = 0;
    const s = buildFeed(
      [
        ev({ type: "user_message", text: "hi" }),
        ev({ type: "text_delta", text: "Hel" }),
        ev({ type: "text_delta", text: "lo " }),
        ev({ type: "text_delta", text: "world" }),
      ],
      session,
    );
    expect(s.items.map((i) => i.kind)).toEqual(["user", "assistant"]);
    const a = s.items[1];
    expect(a.kind === "assistant" && a.text).toBe("Hello world");
    expect(a.kind === "assistant" && a.done).toBe(false);
    expect(s.session?.state).toBe("running");
    expect(s.lastSeq).toBe(4);
  });

  it("starts a new assistant message after a tool call", () => {
    seq = 0;
    const s = buildFeed([
      ev({ type: "text_delta", text: "Looking." }),
      ev({ type: "tool_call", call_id: "c1", tool: "read", summary: "README.md", input: { path: "README.md" } }),
      ev({ type: "text_delta", text: "Done." }),
    ]);
    expect(s.items.map((i) => i.kind)).toEqual(["assistant", "tools", "assistant"]);
    const first = s.items[0];
    expect(first.kind === "assistant" && first.done).toBe(true);
  });

  it("groups consecutive tool calls and attaches results by call_id", () => {
    seq = 0;
    const s = buildFeed([
      ev({ type: "tool_call", call_id: "c1", tool: "read", summary: "README.md", input: { path: "README.md" } }),
      ev({ type: "tool_call", call_id: "c2", tool: "bash", summary: "cargo test", input: {} }),
      ev({ type: "tool_result", call_id: "c2", ok: false, summary: "1 failed", output: "" }),
      ev({ type: "tool_result", call_id: "c1", ok: true, summary: "2.1 KB", output: "…" }),
    ]);
    expect(s.items).toHaveLength(1);
    const tools = s.items[0];
    if (tools.kind !== "tools") throw new Error("expected tools");
    expect(tools.rows.map((r) => [r.callId, r.result?.ok, r.result?.summary])).toEqual([
      ["c1", true, "2.1 KB"],
      ["c2", false, "1 failed"],
    ]);
    expect(s.filesRead).toEqual([{ path: "README.md", callId: "c1", detail: "2.1 KB" }]);
  });

  it("tracks permission requests and decisions, and the session state", () => {
    seq = 0;
    let s = buildFeed(
      [
        ev({ type: "user_message", text: "test it" }),
        ev({
          type: "permission_request",
          request_id: "r1",
          call_id: "c1",
          tool: "bash",
          summary: "cargo test --workspace",
          rule: "bash(cargo *)",
          always_pattern: "bash(cargo test *)",
        }),
      ],
      session,
    );
    expect(s.session?.state).toBe("waiting");
    expect(openPermission(s)?.requestId).toBe("r1");

    s = applyEvent(s, ev({ type: "permission_decision", request_id: "r1", decision: "allow_once" }));
    expect(openPermission(s)).toBeUndefined();
    expect(s.session?.state).toBe("running");
    const card = s.items[1];
    expect(card.kind === "permission" && card.decision).toBe("allow_once");

    s = applyEvent(s, ev({ type: "turn_done", stop_reason: "end_turn" }));
    expect(s.session?.state).toBe("idle");
    s = applyEvent(s, ev({ type: "turn_done", stop_reason: "stopped" }));
    expect(s.session?.state).toBe("stopped");
    expect(s.items[s.items.length - 1]).toMatchObject({ kind: "turn", reason: "stopped" });
  });

  it("ignores replayed events at or below the last seq", () => {
    seq = 0;
    const e1 = ev({ type: "text_delta", text: "a" });
    const e2 = ev({ type: "text_delta", text: "b" });
    let s = buildFeed([e1, e2]);
    s = applyEvent(s, e1);
    s = applyEvent(s, e2);
    const a = s.items[0];
    expect(a.kind === "assistant" && a.text).toBe("ab");
  });

  it("applies usage, endpoint changes and errors", () => {
    seq = 0;
    const s = buildFeed(
      [
        ev({ type: "usage", input_tokens: 12431, output_tokens: 1208 }),
        ev({ type: "endpoint_changed", endpoint: "Provider" }),
        ev({ type: "error", message: "upstream 500" }),
      ],
      session,
    );
    expect(s.session?.usage).toEqual({ input_tokens: 12431, output_tokens: 1208 });
    expect(s.session?.endpoint).toBe("Provider");
    expect(s.session?.state).toBe("error");
    expect(s.items.map((i) => i.kind)).toEqual(["endpoint", "error"]);
  });

  it("init keeps the server's session as the authority", () => {
    seq = 0;
    const s = feedReducer(emptyFeed, {
      type: "init",
      session: { ...session, state: "idle" },
      events: [ev({ type: "user_message", text: "hi" })],
    });
    expect(s.session?.state).toBe("idle");
    expect(s.items).toHaveLength(1);
    expect(s.lastSeq).toBe(1);
  });
});

describe("expired permission requests", () => {
  it("a finished turn expires an unanswered request", () => {
    let seq = 0;
    const ev = (o: object) => ({ seq: ++seq, at: "2026-12-12T02:54:00Z", ...o }) as SessionEvent;
    const s = buildFeed(
      [
        ev({ type: "permission_request", request_id: "r1", call_id: "c1", tool: "bash", summary: "ls", rule: null, always_pattern: "bash(ls)" }),
        ev({ type: "turn_done", stop_reason: "stopped" }),
      ],
      null,
    );
    const card = s.items.find((i) => i.kind === "permission");
    expect(card).toMatchObject({ expired: true });
    expect(card && "decision" in card ? card.decision : undefined).toBeUndefined();
    expect(openPermission(s)).toBeUndefined();
  });
});

describe("compaction and subagents", () => {
  let seq = 0;
  const ev = (o: object) => ({ seq: ++seq, at: "2026-12-12T02:54:00Z", ...o }) as SessionEvent;

  it("a compacted event adds a divider row and resets input tokens", () => {
    seq = 0;
    const s = buildFeed(
      [
        ev({ type: "usage", input_tokens: 9000, output_tokens: 40 }),
        ev({ type: "compacted", before_tokens: 9000, after_messages: 5, strategy: "summary" }),
      ],
      { ...session, usage: { input_tokens: 9000, output_tokens: 40 } },
    );
    expect(s.items).toEqual([
      { kind: "compacted", key: "e2", beforeTokens: 9000, afterMessages: 5, strategy: "summary" },
    ]);
    expect(s.session?.usage).toEqual({ input_tokens: 0, output_tokens: 40 });
    expect(s.lastSeq).toBe(2);
  });

  it("subagent events nest under their task row", () => {
    seq = 0;
    const s = buildFeed(
      [
        ev({ type: "tool_call", call_id: "t1", tool: "task", summary: "find uses", input: {} }),
        ev({ type: "tool_call", call_id: "t2", tool: "task", summary: "run tests", input: {} }),
        ev({ type: "subagent", call_id: "t1", event: { type: "tool_call", call_id: "c1", tool: "grep", summary: "foo" } }),
        ev({ type: "subagent", call_id: "t2", event: { type: "tool_call", call_id: "c1", tool: "bash", summary: "cargo test" } }),
        ev({ type: "subagent", call_id: "t2", event: { type: "tool_result", call_id: "c1", ok: false, summary: "exit 101" } }),
        ev({ type: "subagent", call_id: "t1", event: { type: "brand_new_kind" } }),
        ev({ type: "subagent", call_id: "nope", event: { type: "error", message: "lost" } }),
        ev({ type: "tool_result", call_id: "t1", ok: true, summary: "1 tool call", output: "report" }),
      ],
      null,
    );
    expect(s.lastSeq).toBe(8);
    const tools = s.items.find((i) => i.kind === "tools");
    expect(tools && tools.kind === "tools" ? tools.rows : []).toMatchObject([
      {
        callId: "t1",
        result: { ok: true, summary: "1 tool call" },
        sub: [{ key: "e3", callId: "c1", tool: "grep", summary: "foo" }],
      },
      {
        callId: "t2",
        sub: [{ key: "e4", tool: "bash", result: { ok: false, summary: "exit 101" } }],
      },
    ]);
  });
});

describe("questions from tools", () => {
  let seq = 0;
  const ev = (o: object) => ({ seq: ++seq, at: "2026-12-12T02:54:00Z", ...o }) as SessionEvent;
  const ask = {
    type: "elicitation",
    request_id: "e1",
    call_id: "c1",
    source: "mcp github",
    message: "Which repo?",
    mode: "form",
    schema: { type: "object", properties: { repo: { type: "string" } } },
  };

  it("an elicitation waits as a question card until it is answered", () => {
    seq = 0;
    let s = buildFeed([ev(ask)], { ...session, state: "running" });
    expect(s.session?.state).toBe("waiting");
    expect(s.items.at(-1)).toMatchObject({ kind: "question", requestId: "e1", source: "mcp github", mode: "form" });
    s = applyEvent(s, ev({ type: "elicitation_result", request_id: "e1", action: "accept" }));
    expect(s.items.at(-1)).toMatchObject({ kind: "question", action: "accept" });
    expect(s.session?.state).toBe("running");
  });

  it("stays waiting while a permission request is still open", () => {
    seq = 0;
    let s = buildFeed(
      [
        ev({ type: "permission_request", request_id: "r1", call_id: "c0", tool: "bash", summary: "ls", rule: null, always_pattern: "bash(ls)" }),
        ev(ask),
      ],
      { ...session, state: "running" },
    );
    s = applyEvent(s, ev({ type: "elicitation_result", request_id: "e1", action: "decline" }));
    expect(s.session?.state).toBe("waiting");
  });

  it("a finished turn expires an unanswered question", () => {
    seq = 0;
    const s = buildFeed([ev(ask), ev({ type: "turn_done", stop_reason: "stopped" })], null);
    expect(s.items.find((i) => i.kind === "question")).toMatchObject({ expired: true });
  });
});

describe("secrets", () => {
  let seq = 0;
  const ev = (o: object) => ({ seq: ++seq, at: "2026-12-12T02:54:00Z", ...o }) as SessionEvent;
  const call = (id: string, tool: string) => [
    ev({ type: "tool_call", call_id: id, tool, summary: "db", input: {} }),
    ev({ type: "tool_result", call_id: id, ok: true, summary: "ok", output: "" }),
  ];

  it("a finished secret tool asks the panel to reload; other tools do not", () => {
    seq = 0;
    let s = buildFeed(call("c1", "fs.read"), session);
    expect(s.secretsRev).toBe(0);
    for (const e of call("c2", "secret.generate")) s = applyEvent(s, e);
    expect(s.secretsRev).toBe(1);
  });

  it("a live secret_shown reveals once and leaves a note without the value", () => {
    seq = 0;
    const shown = ev({ type: "secret_shown", call_id: "c1", name: "db" });
    const live = applyEvent({ ...emptyFeed, session }, shown);
    expect(live.reveal).toEqual({ name: "db", seq: 1 });
    expect(live.items.at(-1)).toEqual({ kind: "secret", key: "e1", name: "db" });
    // Loaded as history, it is a note only: nothing pops up on a reload.
    const loaded = feedReducer(emptyFeed, { type: "init", session, events: [shown] });
    expect(loaded.reveal).toBeUndefined();
    expect(loaded.items.at(-1)).toMatchObject({ kind: "secret", name: "db" });
  });

  it("a notice is shown as a note", () => {
    seq = 0;
    const s = buildFeed([ev({ type: "notice", text: "1 secret removed from your message" })], session);
    expect(s.items).toEqual([{ kind: "note", key: "e1", text: "1 secret removed from your message" }]);
  });
});
