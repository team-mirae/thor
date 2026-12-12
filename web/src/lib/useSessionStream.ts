// Loads a session, then follows its SSE stream. On any stream error it closes
// the EventSource and reconnects with `?after=<last seq>` (with backoff), so
// replays never duplicate and gaps never appear.

import { useEffect, useReducer, useRef, useState } from "react";
import { api, ApiError, errorMessage } from "../api/client";
import type { Session, SessionEvent } from "../api/types";
import { emptyFeed, feedReducer, type FeedState } from "./feed";

/** loading: GET /api/sessions/:id pending. connecting: stream opening. */
export type Connection = "loading" | "connecting" | "live" | "reconnecting" | "closed";

export interface SessionStream {
  feed: FeedState;
  connection: Connection;
  loadError: { status: number; message: string } | null;
  /** Replace the session object (after POST /endpoint returns it). */
  setSession: (s: Session) => void;
  retry: () => void;
}

export function useSessionStream(id: string | undefined): SessionStream {
  const [feed, dispatch] = useReducer(feedReducer, emptyFeed);
  const [connection, setConnection] = useState<Connection>("loading");
  const [loadError, setLoadError] = useState<SessionStream["loadError"]>(null);
  const [attemptKey, setAttemptKey] = useState(0);
  const lastSeq = useRef(0);

  useEffect(() => {
    dispatch({ type: "reset" });
    setLoadError(null);
    lastSeq.current = 0;
    if (!id) {
      setConnection("closed");
      return;
    }
    setConnection("loading");

    let cancelled = false;
    let es: EventSource | null = null;
    let timer: number | undefined;
    let failures = 0;

    const connect = () => {
      if (cancelled) return;
      es = new EventSource(api.eventsUrl(id, lastSeq.current));
      es.onopen = () => {
        failures = 0;
        setConnection("live");
      };
      es.onmessage = (m: MessageEvent<string>) => {
        let ev: SessionEvent;
        try {
          ev = JSON.parse(m.data) as SessionEvent;
        } catch {
          return;
        }
        if (typeof ev.seq === "number") {
          if (ev.seq <= lastSeq.current) return;
          lastSeq.current = ev.seq;
        }
        dispatch({ type: "event", event: ev });
      };
      es.onerror = () => {
        es?.close();
        es = null;
        if (cancelled) return;
        setConnection("reconnecting");
        const delay = Math.min(500 * 2 ** failures, 10_000);
        failures++;
        timer = window.setTimeout(connect, delay);
      };
    };

    api.session(id).then(
      (detail) => {
        if (cancelled) return;
        dispatch({ type: "init", session: detail.session, events: detail.events });
        setConnection("connecting");
        for (const ev of detail.events) {
          if (typeof ev.seq === "number" && ev.seq > lastSeq.current) lastSeq.current = ev.seq;
        }
        connect();
      },
      (e) => {
        if (cancelled) return;
        setLoadError({ status: e instanceof ApiError ? e.status : 0, message: errorMessage(e) });
        setConnection("closed");
      },
    );

    return () => {
      cancelled = true;
      es?.close();
      window.clearTimeout(timer);
    };
  }, [id, attemptKey]);

  return {
    feed,
    connection,
    loadError,
    setSession: (s) => dispatch({ type: "session", session: s }),
    retry: () => setAttemptKey((k) => k + 1),
  };
}
