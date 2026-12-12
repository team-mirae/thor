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
  /** Who holds the session now; null when it is free. */
  holder?: HolderView | null;
}

/**
 * The client holding a session: one holder per session; a claim cuts the old one off.
 * Sent by thord on session objects, GET /api/sessions/:id, claim and 409 bodies,
 * and `holder_changed` stream messages.
 */
export interface HolderView {
  client: string;
  interface: SessionInterface;
  pid?: number | null;
  host?: string | null;
  label?: string | null;
  since: string;
  heartbeat?: string | null;
  /** True when the holder is this tab. */
  you: boolean;
  /** Ready human description (English, server-built), e.g. "thor in ~/x (terminal, pid 1234)". */
  description: string;
}

export type Holder = HolderView | null;

/** POST /api/sessions/:id/claim. */
export interface ClaimResult {
  holder: HolderView;
}

/** A stream message that is not a sequenced event: the session's holder changed. */
export interface HolderChanged {
  type: "holder_changed";
  holder: Holder;
}

/** One endpoint's defaults in GET/PUT /api/settings and PUT /api/endpoints/:name. */
export interface EndpointDefaults {
  name: string;
  protocol: string;
  base_url: string;
  /** The effective default model id. */
  model: string;
  effort: string | null;
  fast: boolean;
  /** Empty: the endpoint has no effort setting. */
  effort_levels: string[];
  fast_supported: boolean;
}

/** GET /api/settings: defaults saved in thor.toml. */
export interface SettingsView {
  config_path: string;
  default_endpoint: string | null;
  endpoints: EndpointDefaults[];
}

/** PUT /api/settings and PUT /api/endpoints/:name. */
export interface SettingsSaved extends SettingsView {
  saved_at: string;
}

export interface EndpointPatch {
  model?: string;
  effort?: string | null;
  fast?: boolean;
}

/** GET /api/endpoints/:name/models. */
export interface EndpointModels {
  models: string[];
}

export type Decision = "allow_once" | "allow_always" | "deny";

/** A session secret: everything but its value. */
export interface SecretInfo {
  name: string;
  /** Characters in the value. */
  length: number;
  /** `generated` (by the agent), `model` (a value the agent had) or `user`. */
  by: "generated" | "model" | "user";
  alphabet?: string;
  bits?: number;
  created: string;
  uses: { tool: string; at: string }[];
  /** Too short to hide from tool output. */
  short: boolean;
}

/** GET /api/sessions/:id/secrets. */
export interface SecretList {
  /** Where the key lives: `memory` means the secrets are lost when thord stops. */
  kept: "keychain" | "memory";
  secrets: SecretInfo[];
}

/** What the user did with a question from a tool. */
export type ElicitAction = "accept" | "decline" | "cancel";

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
    | {
        type: "elicitation";
        request_id: string;
        call_id: string;
        /** Who asks, e.g. `mcp github`. */
        source: string;
        message: string;
        mode: "form" | "url";
        /** mode `form`: a flat JSON Schema of the fields to fill in. */
        schema?: Record<string, unknown>;
        /** mode `url`: the link the user is asked to open. */
        url?: string;
      }
    | { type: "elicitation_result"; request_id: string; action: ElicitAction }
    /** `secret.show_user`: the holder's client fetches the value for its own screen. */
    | { type: "secret_shown"; call_id: string; name: string }
    /** Something to tell the user that is not part of the conversation. */
    | { type: "notice"; text: string }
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
  holder?: Holder;
}
