// Types for the thord HTTP API (docs/api.md, v0.1).

export type SelftestStatus = "ok" | "warn" | "error";

export interface SelftestResult {
  endpoint: string;
  status: SelftestStatus;
  detail: string;
  ms: number;
}

export interface Status {
  version: string;
  listen: { unix?: string; web?: string };
  auth: string;
  sandbox: string;
  selftest: SelftestResult[];
  selftest_at: string;
}

export interface Endpoint {
  name: string;
  protocol: string;
  base_url: string;
  model: string;
  default: boolean;
}

export type RuleAction = "allow" | "ask" | "deny";

export interface PermissionRule {
  action: RuleAction;
  pattern: string;
}

export interface Permissions {
  source: string;
  rules: PermissionRule[];
}

export type SessionState = "idle" | "running" | "waiting" | "stopped" | "error";

export interface Usage {
  input_tokens: number;
  output_tokens: number;
}

/** Which interface last ran a session: thor in a terminal, this web UI, or an editor over ACP. */
export type SessionInterface = "cli" | "web" | "acp";

export interface Session {
  id: string;
  title: string;
  endpoint: string;
  /** The model the session last used; empty if unknown. */
  model?: string;
  cwd: string;
  state: SessionState;
  created_at: string;
  updated_at: string;
  usage: Usage;
  interface?: SessionInterface;
}

export type Decision = "allow_once" | "allow_always" | "deny";

export type StopReason = "end_turn" | "stopped" | "max_turns";

interface EventBase {
  seq: number;
  at: string;
}

export type SessionEvent = EventBase &
  (
    | { type: "user_message"; text: string }
    | { type: "text_delta"; text: string }
    | {
        type: "tool_call";
        call_id: string;
        tool: string;
        summary: string;
        input: Record<string, unknown>;
      }
    | { type: "tool_result"; call_id: string; ok: boolean; summary: string; output: string }
    | {
        type: "permission_request";
        request_id: string;
        call_id: string;
        tool: string;
        summary: string;
        rule: string | null;
        always_pattern: string;
      }
    | { type: "permission_decision"; request_id: string; decision: Decision }
    | { type: "usage"; input_tokens: number; output_tokens: number }
    | { type: "endpoint_changed"; endpoint: string }
    | { type: "turn_done"; stop_reason: StopReason }
    | { type: "error"; message: string }
    | {
        type: "compacted";
        before_tokens: number;
        after_messages: number;
        strategy: string;
      }
    | { type: "subagent"; call_id: string; event: SubagentEvent }
  );

/** A subagent's own event, carried by a `subagent` event (no seq/at). */
export type SubagentEvent =
  | { type: "tool_call"; call_id: string; tool: string; summary: string; input?: Record<string, unknown> }
  | { type: "tool_result"; call_id: string; ok: boolean; summary: string; output?: string }
  | { type: "error"; message: string }
  | { type: "compacted"; before_tokens: number; after_messages: number; strategy: string };

export type EventOf<T extends SessionEvent["type"]> = Extract<SessionEvent, { type: T }>;

export interface SessionDetail {
  session: Session;
  events: SessionEvent[];
}
