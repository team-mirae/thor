import type {
  Decision,
  Endpoint,
  Permissions,
  Session,
  SessionDetail,
  Status,
} from "./types";

/** An HTTP error from thord, carrying the `{ "error": "..." }` message. */
export class ApiError extends Error {
  readonly status: number;
  constructor(status: number, message: string) {
    super(message);
    this.name = "ApiError";
    this.status = status;
  }
}

async function request<T>(method: string, path: string, body?: unknown): Promise<T> {
  let res: Response;
  try {
    res = await fetch(path, {
      method,
      headers: body === undefined ? { Accept: "application/json" } : {
        Accept: "application/json",
        "Content-Type": "application/json",
      },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
  } catch {
    throw new ApiError(0, "thord is not reachable. Is it running?");
  }
  const text = await res.text();
  if (!res.ok) {
    let message = `${res.status} ${res.statusText}`.trim();
    try {
      const parsed = JSON.parse(text) as { error?: unknown };
      if (typeof parsed.error === "string" && parsed.error) message = parsed.error;
    } catch {
      if (text.trim()) message = text.trim();
    }
    throw new ApiError(res.status, message);
  }
  if (!text) return undefined as T;
  try {
    return JSON.parse(text) as T;
  } catch {
    throw new ApiError(res.status, "thord sent a response that is not JSON.");
  }
}

const sid = (id: string) => `/api/sessions/${encodeURIComponent(id)}`;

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
  stop: (id: string) => request<void>("POST", `${sid(id)}/stop`),
  compact: (id: string) => request<void>("POST", `${sid(id)}/compact`),
  /** GET /readyz: true once the startup self-test has run (200), false on 503. */
  ready: async (): Promise<boolean> => {
    try {
      const res = await fetch("/readyz");
      return res.ok;
    } catch {
      throw new ApiError(0, "thord is not reachable. Is it running?");
    }
  },
  eventsUrl: (id: string, after: number) => `${sid(id)}/events?after=${after}`,
};

export function errorMessage(e: unknown): string {
  if (e instanceof Error) return e.message;
  return String(e);
}
