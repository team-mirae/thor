import { useEffect, useState } from "react";
import type { Decision } from "../api/types";
import { errorMessage } from "../api/client";
import { decisionForKey } from "../lib/keys";
import { useT } from "../lib/settings";
import { InlineError } from "./Status";

export interface PermissionCardProps {
  tool: string;
  summary: string;
  rule: string | null;
  alwaysPattern: string;
  decision?: Decision;
  /** The turn ended without an answer. */
  expired?: boolean;
  /** Only the newest open request listens for A / D. */
  keysActive: boolean;
  /** Another client holds the session: the buttons are disabled. */
  readOnly?: boolean;
  onDecide: (d: Decision) => Promise<void>;
}

export function PermissionCard(props: PermissionCardProps) {
  const { tool, summary, rule, alwaysPattern, decision, expired, keysActive, readOnly, onDecide } = props;
  const t = useT();
  const [sending, setSending] = useState<Decision | null>(null);
  const [error, setError] = useState<string | null>(null);

  const decide = async (d: Decision) => {
    if (sending || decision || expired || readOnly) return;
    setSending(d);
    setError(null);
    try {
      await onDecide(d);
    } catch (e) {
      setError(errorMessage(e));
      setSending(null);
    }
  };

  useEffect(() => {
    if (!keysActive || readOnly || decision || expired) return;
    const onKey = (e: KeyboardEvent) => {
      const d = decisionForKey(e);
      if (!d) return;
      e.preventDefault();
      void decide(d);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  });

  const shell = tool === "bash" || tool.startsWith("shell.");
  const title = shell ? t("perm.runCommand") : t("perm.useTool", { tool });
  const ruleText = rule ? t("perm.rule", { rule }) : t("perm.noRule");
  const done = decision
    ? decision === "allow_once"
      ? t("perm.allowedOnce")
      : decision === "allow_always"
        ? t("perm.allowedAlways", { pattern: alwaysPattern })
        : t("perm.denied")
    : expired
      ? t("perm.expired")
      : null;

  return (
    <section className={done ? "ask decided" : "ask"} aria-label={t("perm.label")}>
      <div>
        <b>{title}</b> <span className="k">· {tool} · {ruleText}</span>
      </div>
      <code className="ask-cmd">{summary}</code>
      {done ? (
        <div className="k" role="status">
          {done}
        </div>
      ) : (
        <div className="btns">
          <button
            type="button"
            className="btn p"
            onClick={() => decide("allow_once")}
            disabled={!!sending || readOnly}
            aria-keyshortcuts="A"
          >
            {t("perm.allowOnce")} <span className="k on-red">A</span>
          </button>
          <button
            type="button"
            className="btn"
            onClick={() => decide("allow_always")}
            disabled={!!sending || readOnly}
          >
            {t("perm.alwaysAllow")} <code>{alwaysPattern}</code>
          </button>
          <button
            type="button"
            className="btn"
            onClick={() => decide("deny")}
            disabled={!!sending || readOnly}
            aria-keyshortcuts="D"
          >
            {t("perm.deny")} <span className="k">D</span>
          </button>
          {sending && <span className="k" role="status">{t("perm.sending")}</span>}
        </div>
      )}
      {error && <InlineError message={error} />}
    </section>
  );
}
