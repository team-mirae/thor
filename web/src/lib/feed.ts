// Builds the session feed from thord events (docs/api.md § Events).
// Pure and synchronous so it can be unit-tested and used with useReducer.

import type {
  Decision,
  ElicitAction,
  Session,
  SessionEvent,
  SessionState,
  StopReason,
  SubagentEvent,
  Usage,
} from "../api/types";

export interface ToolRow {
  callId: string;
  tool: string;
  summary: string;
  input: Record<string, unknown>;
  result?: { ok: boolean; summary: string; output: string };
  /** For a `task` call: what its subagent has done so far. */
  sub?: SubRow[];
}

/** One line of subagent activity under its `task` row. */
export interface SubRow {
  key: string;
  /** The subagent's call id; empty for errors. */
  callId: string;
  tool: string;
  summary: string;
  result?: { ok: boolean; summary: string };
}

export type FeedItem =
  | { kind: "user"; key: string; text: string; at: string }
  | { kind: "assistant"; key: string; text: string; done: boolean }
  | { kind: "tools"; key: string; rows: ToolRow[] }
  | {
      kind: "permission";
      key: string;
      requestId: string;
      callId: string;
      tool: string;
      summary: string;
      rule: string | null;
      alwaysPattern: string;
      decision?: Decision;
      /** The turn ended before anyone answered; the request is no longer pending. */
      expired?: boolean;
    }
  | {
      kind: "question";
      key: string;
      requestId: string;
      source: string;
      message: string;
      mode: "form" | "url";
      schema?: Record<string, unknown>;
      url?: string;
      action?: ElicitAction;
      /** The turn ended before anyone answered. */
      expired?: boolean;
    }
  | { kind: "endpoint"; key: string; endpoint: string }
  | { kind: "turn"; key: string; reason: StopReason }
  | { kind: "compacted"; key: string; beforeTokens: number; afterMessages: number; strategy: string }
  /** Something to tell the user that is not part of the conversation. */
  | { kind: "note"; key: string; text: string }
  /** A secret was shown on the holder's screen (never in the feed). */
  | { kind: "secret"; key: string; name: string }
  | { kind: "error"; key: string; message: string };

export interface FileRead {
  path: string;
  /** The read tool's result summary (e.g. `2.1 KB`), once it arrives. */
  detail?: string;
  callId: string;
}

export interface FeedState {
  /** The session as last known: from GET /api/sessions/:id, then updated by events. */
  session: Session | null;
  items: FeedItem[];
  /** Highest seq applied. Events at or below it are ignored (replays after reconnect). */
  lastSeq: number;
  filesRead: FileRead[];
  /** Counts what may have changed the session's secrets: bumps reload the panel. */
  secretsRev: number;
  /** The newest secret the agent asked to show, from a live event only. */
  reveal?: { name: string; seq: number };
}

export const emptyFeed: FeedState = { session: null, items: [], lastSeq: 0, filesRead: [], secretsRev: 0 };

export type FeedAction =
  | { type: "reset" }
  | { type: "init"; session: Session; events: SessionEvent[] }
  | { type: "event"; event: SessionEvent }
  | { type: "session"; session: Session };

export function feedReducer(state: FeedState, action: FeedAction): FeedState {
  switch (action.type) {
    case "reset":
      return emptyFeed;
    case "init": {
      let s: FeedState = { ...emptyFeed, session: action.session };
      for (const ev of action.events) s = applyEvent(s, ev);
      // The server's session object is authoritative for the current state.
      // A value is shown for a live `secret_shown` only, not on every reload.
      return { ...s, session: action.session, reveal: undefined };
    }
    case "event":
      return applyEvent(state, action.event);
    case "session":
      return { ...state, session: action.session };
  }
}

/** Builds a feed from a list of events (used by tests and the initial load). */
export function buildFeed(events: SessionEvent[], session: Session | null = null): FeedState {
  let s: FeedState = { ...emptyFeed, session };
  for (const ev of events) s = applyEvent(s, ev);
  return s;
}

/** Path a read tool call refers to: `input.path`, `input.file_path`, else the summary. */
export function readPath(input: Record<string, unknown>, summary: string): string {
  for (const k of ["path", "file_path", "file"]) {
    const v = input[k];
    if (typeof v === "string" && v) return v;
  }
  return summary;
}

function patchSession(state: FeedState, patch: Partial<Session>): Session | null {
  return state.session ? { ...state.session, ...patch } : null;
}

function withState(state: FeedState, next: SessionState): Session | null {
  return patchSession(state, { state: next });
}

export function applyEvent(state: FeedState, ev: SessionEvent): FeedState {
  if (typeof ev.seq === "number" && ev.seq <= state.lastSeq) return state;
  const lastSeq = typeof ev.seq === "number" ? ev.seq : state.lastSeq;
  const items = state.items;
  const last = items[items.length - 1];
  const key = `e${ev.seq}`;
  const at = ev.at ? { updated_at: ev.at } : {};

  switch (ev.type) {
    case "user_message":
      return {
        ...state,
        lastSeq,
        items: [...closeAssistant(items), { kind: "user", key, text: ev.text, at: ev.at }],
        session: patchSession(state, { state: "running", ...at }),
      };

    case "text_delta": {
      if (last && last.kind === "assistant" && !last.done) {
        const updated = { ...last, text: last.text + ev.text };
        return { ...state, lastSeq, items: [...items.slice(0, -1), updated] };
      }
      return {
        ...state,
        lastSeq,
        items: [...items, { kind: "assistant", key, text: ev.text, done: false }],
      };
    }

    case "tool_call": {
      const row: ToolRow = {
        callId: ev.call_id,
        tool: ev.tool,
        summary: ev.summary,
        input: ev.input ?? {},
      };
      const filesRead =
        ev.tool === "fs.read" || ev.tool === "read"
          ? addFile(state.filesRead, {
              path: readPath(row.input, ev.summary),
              callId: ev.call_id,
            })
          : state.filesRead;
      const base = closeAssistant(items);
      const tail = base[base.length - 1];
      const next: FeedItem[] =
        tail && tail.kind === "tools"
          ? [...base.slice(0, -1), { ...tail, rows: [...tail.rows, row] }]
          : [...base, { kind: "tools", key, rows: [row] }];
      return { ...state, lastSeq, items: next, filesRead };
    }

    case "tool_result": {
      const result = { ok: ev.ok, summary: ev.summary, output: ev.output };
      const next = items.map((it) =>
        it.kind === "tools" && it.rows.some((r) => r.callId === ev.call_id)
          ? {
              ...it,
              rows: it.rows.map((r) => (r.callId === ev.call_id ? { ...r, result } : r)),
            }
          : it,
      );
      const filesRead = state.filesRead.map((f) =>
        f.callId === ev.call_id ? { ...f, detail: ev.ok ? ev.summary : `failed · ${ev.summary}` } : f,
      );
      // A secret tool finished: the panel's list may be out of date.
      const tool = items
        .flatMap((it) => (it.kind === "tools" ? it.rows : []))
        .find((r) => r.callId === ev.call_id)?.tool;
      const secretsRev = tool?.startsWith("secret.") ? state.secretsRev + 1 : state.secretsRev;
      return { ...state, lastSeq, items: next, filesRead, secretsRev };
    }

    case "secret_shown":
      return {
        ...state,
        lastSeq,
        items: [...closeAssistant(items), { kind: "secret", key, name: ev.name }],
        reveal: { name: ev.name, seq: lastSeq },
      };

    case "notice":
      return { ...state, lastSeq, items: [...closeAssistant(items), { kind: "note", key, text: ev.text }] };

    case "permission_request":
      return {
        ...state,
        lastSeq,
        items: [
          ...closeAssistant(items),
          {
            kind: "permission",
            key,
            requestId: ev.request_id,
            callId: ev.call_id,
            tool: ev.tool,
            summary: ev.summary,
            rule: ev.rule ?? null,
            alwaysPattern: ev.always_pattern,
          },
        ],
        session: withState(state, "waiting"),
      };

    case "permission_decision": {
      const next = items.map((it) =>
        it.kind === "permission" && it.requestId === ev.request_id
          ? { ...it, decision: ev.decision }
          : it,
      );
      return {
        ...state,
        lastSeq,
        items: next,
        session:
          state.session?.state === "waiting" && !stillWaiting(next)
            ? withState(state, "running")
            : state.session,
      };
    }

    case "elicitation":
      return {
        ...state,
        lastSeq,
        items: [
          ...closeAssistant(items),
          {
            kind: "question",
            key,
            requestId: ev.request_id,
            source: ev.source,
            message: ev.message,
            mode: ev.mode,
            schema: ev.schema,
            url: ev.url,
          },
        ],
        session: withState(state, "waiting"),
      };

    case "elicitation_result": {
      const next = items.map((it) =>
        it.kind === "question" && it.requestId === ev.request_id ? { ...it, action: ev.action } : it,
      );
      return {
        ...state,
        lastSeq,
        items: next,
        session:
          state.session?.state === "waiting" && !stillWaiting(next)
            ? withState(state, "running")
            : state.session,
      };
    }

    case "usage": {
      const usage: Usage = { input_tokens: ev.input_tokens, output_tokens: ev.output_tokens };
      return { ...state, lastSeq, session: patchSession(state, { usage }) };
    }

    case "endpoint_changed":
      return {
        ...state,
        lastSeq,
        items: [...closeAssistant(items), { kind: "endpoint", key, endpoint: ev.endpoint }],
        session: patchSession(state, { endpoint: ev.endpoint }),
      };

    case "turn_done": {
      const closed = expirePermissions(closeAssistant(items));
      return {
        ...state,
        lastSeq,
        items: ev.stop_reason === "end_turn" ? closed : [...closed, { kind: "turn", key, reason: ev.stop_reason }],
        session: withState(state, ev.stop_reason === "stopped" ? "stopped" : "idle"),
      };
    }

    case "error":
      return {
        ...state,
        lastSeq,
        items: [...closeAssistant(items), { kind: "error", key, message: ev.message }],
        session: withState(state, "error"),
      };

    case "compacted":
      return {
        ...state,
        lastSeq,
        items: [
          ...closeAssistant(items),
          {
            kind: "compacted",
            key,
            beforeTokens: ev.before_tokens,
            afterMessages: ev.after_messages,
            strategy: ev.strategy,
          },
        ],
        session: patchSession(state, {
          usage: { input_tokens: 0, output_tokens: state.session?.usage.output_tokens ?? 0 },
        }),
      };

    case "subagent":
      return { ...state, lastSeq, items: applySubagent(items, ev.call_id, ev.event, key) };

    default:
      // Unknown event types from a newer thord: remember the seq, show nothing.
      return { ...state, lastSeq };
  }
}

/** Adds a subagent's event to the rows of the `task` call that started it. */
function applySubagent(items: FeedItem[], taskId: string, sub: SubagentEvent, key: string): FeedItem[] {
  // Unknown nested types from a newer thord are ignored.
  const update = (rows: SubRow[]): SubRow[] => {
    switch (sub?.type) {
      case "tool_call":
        return [...rows, { key, callId: sub.call_id, tool: sub.tool, summary: sub.summary }];
      case "tool_result":
        return rows.map((r) =>
          r.callId === sub.call_id ? { ...r, result: { ok: sub.ok, summary: sub.summary } } : r,
        );
      case "error":
        return [...rows, { key, callId: "", tool: "error", summary: sub.message, result: { ok: false, summary: "" } }];
      default:
        return rows;
    }
  };
  return items.map((it) =>
    it.kind === "tools" && it.rows.some((r) => r.callId === taskId)
      ? {
          ...it,
          rows: it.rows.map((r) => (r.callId === taskId ? { ...r, sub: update(r.sub ?? []) } : r)),
        }
      : it,
  );
}

function closeAssistant(items: FeedItem[]): FeedItem[] {
  const last = items[items.length - 1];
  if (last && last.kind === "assistant" && !last.done) {
    return [...items.slice(0, -1), { ...last, done: true }];
  }
  return items;
}

/** A permission request or a tool's question that nobody has answered yet. */
function unanswered(it: FeedItem): boolean {
  return (
    (it.kind === "permission" && !it.decision && !it.expired) ||
    (it.kind === "question" && !it.action && !it.expired)
  );
}

function stillWaiting(items: FeedItem[]): boolean {
  return items.some(unanswered);
}

/** A finished turn leaves nothing waiting: unanswered cards become expired. */
function expirePermissions(items: FeedItem[]): FeedItem[] {
  if (!stillWaiting(items)) return items;
  return items.map((it) => (unanswered(it) ? { ...it, expired: true } : it));
}

function addFile(files: FileRead[], f: FileRead): FileRead[] {
  const rest = files.filter((x) => x.path !== f.path);
  return [...rest, f];
}

/** The newest permission request that has no decision yet, if any. */
export function openPermission(state: FeedState) {
  for (let i = state.items.length - 1; i >= 0; i--) {
    const it = state.items[i];
    if (it.kind === "permission" && !it.decision && !it.expired) return it;
  }
  return undefined;
}
