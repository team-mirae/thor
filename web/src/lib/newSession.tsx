import { createContext, useCallback, useContext, useMemo, useState, type ReactNode } from "react";
import { useNavigate } from "react-router-dom";
import { api, errorMessage } from "../api/client";
import { useAppData } from "./data";

interface NewSession {
  create: () => void;
  creating: boolean;
  error: string | null;
}

const Ctx = createContext<NewSession | null>(null);

/** Creates a session on the user's default endpoint and opens it. */
export function NewSessionProvider({ children }: { children: ReactNode }) {
  const { defaultEndpoint, sessions } = useAppData();
  const navigate = useNavigate();
  const [creating, setCreating] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const endpoint = defaultEndpoint?.name;

  const create = useCallback(() => {
    if (creating) return;
    setCreating(true);
    setError(null);
    api.createSession(endpoint ? { endpoint } : {}).then(
      (s) => {
        setCreating(false);
        sessions.reload();
        navigate(`/sessions/${encodeURIComponent(s.id)}`);
      },
      (e) => {
        setCreating(false);
        setError(errorMessage(e));
      },
    );
  }, [creating, endpoint, sessions, navigate]);

  const value = useMemo(() => ({ create, creating, error }), [create, creating, error]);
  return <Ctx.Provider value={value}>{children}</Ctx.Provider>;
}

export function useNewSession(): NewSession {
  const v = useContext(Ctx);
  if (!v) throw new Error("useNewSession outside NewSessionProvider");
  return v;
}
