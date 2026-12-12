// Shared server data: status, endpoints and the session list.

import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { api, errorMessage } from "../api/client";
import type { Endpoint, Session, Status } from "../api/types";
import { useSettings } from "./settings";

export interface Resource<T> {
  data: T | undefined;
  error: string | null;
  loading: boolean;
  reload: () => void;
}

/** Fetches once, then every `intervalMs` while the tab is visible (0 = no polling). */
export function useResource<T>(fetcher: () => Promise<T>, intervalMs = 0): Resource<T> {
  const [data, setData] = useState<T | undefined>(undefined);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const fetcherRef = useRef(fetcher);
  fetcherRef.current = fetcher;
  const seq = useRef(0);

  const reload = useCallback(() => {
    const mine = ++seq.current;
    fetcherRef.current().then(
      (d) => {
        if (mine !== seq.current) return;
        setData(d);
        setError(null);
        setLoading(false);
      },
      (e) => {
        if (mine !== seq.current) return;
        setError(errorMessage(e));
        setLoading(false);
      },
    );
  }, []);

  useEffect(() => {
    reload();
    if (!intervalMs) return;
    const id = window.setInterval(() => {
      if (document.visibilityState === "visible") reload();
    }, intervalMs);
    return () => window.clearInterval(id);
  }, [reload, intervalMs]);

  return useMemo(() => ({ data, error, loading, reload }), [data, error, loading, reload]);
}

interface AppData {
  status: Resource<Status>;
  endpoints: Resource<Endpoint[]>;
  sessions: Resource<Session[]>;
  /** The endpoint new sessions use: the user's choice if it still exists, else the operator's default. */
  defaultEndpoint: Endpoint | undefined;
  /** Whether defaultEndpoint comes from the user's own choice. */
  defaultIsUsers: boolean;
}

const DataContext = createContext<AppData | null>(null);

export function DataProvider({ children }: { children: ReactNode }) {
  const status = useResource(api.status, 30_000);
  const endpoints = useResource(api.endpoints);
  const sessions = useResource(api.sessions, 5_000);
  const { settings } = useSettings();

  const value = useMemo<AppData>(() => {
    const list = endpoints.data ?? [];
    const mine = list.find((e) => e.name === settings.defaultEndpoint);
    const fallback = list.find((e) => e.default) ?? list[0];
    return {
      status,
      endpoints,
      sessions,
      defaultEndpoint: mine ?? fallback,
      defaultIsUsers: !!mine,
    };
  }, [status, endpoints, sessions, settings.defaultEndpoint]);

  return <DataContext.Provider value={value}>{children}</DataContext.Provider>;
}

export function useAppData(): AppData {
  const v = useContext(DataContext);
  if (!v) throw new Error("useAppData outside DataProvider");
  return v;
}
