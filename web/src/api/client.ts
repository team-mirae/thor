import { clientId } from "../lib/client";
import type {
  ClaimResult,
  Decision,
  ElicitAction,
  Endpoint,
  EndpointModels,
  EndpointPatch,
  Permissions,
  SecretInfo,
  SecretList,
  Session,
  SessionDetail,
  SettingsSaved,
  SettingsView,
  Status,
} from "./types";

/** An HTTP error from thord, carrying the `{ "error": "..." }` message and the parsed body. */
export class ApiError extends Error {
  readonly status: number;
  /** The parsed JSON body, if the response had one (e.g. `{ error, holder }` on 409). */
  readonly body?: unknown;
  constructor(status: number, message: string, body?: unknown) {
    super(message);
    this.name = "ApiError";
    this.status = status;
    this.body = body;
  }
}

async function request<T>(method: string, path: string, body?: unknown): Promise<T> {
  const headers: Record<string, string> = {
    Accept: "application/json",
    "X-Thor-Client": clientId(),
  };
  if (body !== undefined) headers["Content-Type"] = "application/json";
  let res: Response;
  try {
    res = await fetch(path, {
      method,
      headers,
      body: body === undefined ? undefined : JSON.stringify(body),
    });
  } catch {
    throw new ApiError(0, "thord is not reachable. Is it running?");
  }
  const text = await res.text();
  if (!res.ok) {
    let message = `${res.status} ${res.statusText}`.trim();
    let parsed: unknown;
    try {
      parsed = JSON.parse(text);
      const err = (parsed as { error?: unknown } | null)?.error;
      if (typeof err === "string" && err) message = err;
    } catch {
      if (text.trim()) message = text.trim();
    }
    throw new ApiError(res.status, message, parsed);
  }
  if (!text) return undefined as T;
  try {
    return JSON.parse(text) as T;
  } catch {
    throw new ApiError(res.status, "thord sent a response that is not JSON.");
  }
}

const sid = (id: string) => `/api/sessions/${encodeURIComponent(id)}`;
const eid = (name: string) => `/api/endpoints/${encodeURIComponent(name)}`;

export const api = {
  status: () => request<Status>("GET", "/api/status"),
  endpoints: () => request<Endpoint[]>("GET", "/api/endpoints"),
  permissions: () => request<Permissions>("GET", "/api/permissions"),
  sessions: () => request<Session[]>("GET", "/api/sessions"),
  createSession: (body: { endpoint?: string; cwd?: string }) =>
    request<Session>("POST", "/api/sessions", body),
  session: (id: string) => request<SessionDetail>("GET", sid(id)),
  sendMessage: (id: string, text: string) =>
    request<void>("POST", `${sid(id)}/messages`, { text }),
  switchEndpoint: (id: string, endpoint: string) =>
    request<Session>("POST", `${sid(id)}/endpoint`, { endpoint }),
  decide: (id: string, requestId: string, decision: Decision) =>
    request<void>("POST", `${sid(id)}/permissions/${encodeURIComponent(requestId)}`, { decision }),
  /** Answer a question a tool put to the user (an `elicitation` event). */
  answer: (id: string, requestId: string, action: ElicitAction, content?: Record<string, unknown>) =>
    request<void>("POST", `${sid(id)}/questions/${encodeURIComponent(requestId)}`, { action, content }),
  /** Names and metadata of the session's secrets; never values. */
  secrets: (id: string) => request<SecretList>("GET", `${sid(id)}/secrets`),
  /** A secret's value, for the holder's screen only. */
  secret: (id: string, name: string) =>
    request<{ name: string; value: string }>("GET", `${sid(id)}/secrets/${encodeURIComponent(name)}`),
  setSecret: (id: string, name: string, value: string) =>
    request<SecretInfo>("PUT", `${sid(id)}/secrets/${encodeURIComponent(name)}`, { value }),
  deleteSecret: (id: string, name: string) =>
    request<void>("DELETE", `${sid(id)}/secrets/${encodeURIComponent(name)}`),
  stop: (id: string) => request<void>("POST", `${sid(id)}/stop`),
  compact: (id: string) => request<void>("POST", `${sid(id)}/compact`),
  /** Take the session from whoever holds it; the old holder is cut off. */
  claim: (id: string) => request<ClaimResult>("POST", `${sid(id)}/claim`),
  settings: () => request<SettingsView>("GET", "/api/settings"),
  saveSettings: (body: { default_endpoint: string }) =>
    request<SettingsSaved>("PUT", "/api/settings", body),
  saveEndpoint: (name: string, patch: EndpointPatch) =>
    request<SettingsSaved>("PUT", eid(name), patch),
  endpointModels: (name: string) => request<EndpointModels>("GET", `${eid(name)}/models`),
  /** GET /readyz: true once the startup self-test has run (200), false on 503. */
  ready: async (): Promise<boolean> => {
    try {
      const res = await fetch("/readyz");
      return res.ok;
    } catch {
      throw new ApiError(0, "thord is not reachable. Is it running?");
    }
  },
  eventsUrl: (id: string, after: number) =>
    `${sid(id)}/events?after=${after}&client=${encodeURIComponent(clientId())}`,
};

export function errorMessage(e: unknown): string {
  if (e instanceof Error) return e.message;
  return String(e);
}
