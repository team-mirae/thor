import { useEffect } from "react";
import { useNavigate } from "react-router-dom";
import { isPlainKey } from "./keys";

/** Two-key navigation: G then S / E / P / , (and N for a new session). */
export const GO_TARGETS: Record<string, string> = {
  s: "/sessions",
  e: "/endpoints",
  p: "/permissions",
  ",": "/settings",
};

export function useGoKeys(onNew: () => void) {
  const navigate = useNavigate();
  useEffect(() => {
    let armedUntil = 0;
    const onKey = (e: KeyboardEvent) => {
      if (!isPlainKey(e) || e.shiftKey) return;
      const k = e.key.toLowerCase();
      if (Date.now() < armedUntil) {
        armedUntil = 0;
        if (k === "n") {
          e.preventDefault();
          onNew();
        } else if (GO_TARGETS[k]) {
          e.preventDefault();
          navigate(GO_TARGETS[k]);
        }
        return;
      }
      if (k === "g") armedUntil = Date.now() + 1500;
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [navigate, onNew]);
}
