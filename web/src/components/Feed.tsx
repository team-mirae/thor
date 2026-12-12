import { useLayoutEffect, useRef } from "react";
import type { Decision } from "../api/types";
import type { FeedItem, ToolRow } from "../lib/feed";
import { useT } from "../lib/settings";
import { Markdown } from "./Markdown";
import { PermissionCard } from "./PermissionCard";
import { InlineError } from "./Status";

function ToolRows({ rows }: { rows: ToolRow[] }) {
  const t = useT();
  return (
    <ul className="tool">
      {rows.map((r) => (
        <li key={r.callId}>
          <span>{r.tool}</span>
          <b>{r.summary}</b>
          <span>
            {!r.result ? (
              <span className="k">{t("sessions.running")}</span>
            ) : r.result.ok ? (
              r.result.summary
            ) : (
              <>
                <span className="tag">{t("sessions.toolFailed").toUpperCase()}</span> {r.result.summary}
              </>
            )}
          </span>
        </li>
      ))}
    </ul>
  );
}

export function Feed(props: {
  items: FeedItem[];
  openRequestId: string | undefined;
  onDecide: (requestId: string, d: Decision) => Promise<void>;
  empty: string;
}) {
  const { items, openRequestId, onDecide, empty } = props;
  const t = useT();
  const ref = useRef<HTMLDivElement>(null);
  const stick = useRef(true);

  // Follow new output only while the reader is at the bottom.
  useLayoutEffect(() => {
    const el = ref.current;
    if (el && stick.current) el.scrollTop = el.scrollHeight;
  }, [items]);

  return (
    <div
      ref={ref}
      className="feed"
      role="log"
      aria-live="polite"
      aria-relevant="additions text"
      aria-label={t("sessions.feedLabel")}
      tabIndex={0}
      onScroll={(e) => {
        const el = e.currentTarget;
        stick.current = el.scrollHeight - el.scrollTop - el.clientHeight < 48;
      }}
    >
      {items.length === 0 && <p className="k empty">{empty}</p>}
      {items.map((it) => {
        switch (it.kind) {
          case "user":
            return (
              <div key={it.key} className="you">
                {it.text}
              </div>
            );
          case "assistant":
            return (
              <div key={it.key} className="ans" aria-busy={!it.done}>
                <Markdown text={it.text} />
              </div>
            );
          case "tools":
            return <ToolRows key={it.key} rows={it.rows} />;
          case "permission":
            return (
              <PermissionCard
                key={it.key}
                tool={it.tool}
                summary={it.summary}
                rule={it.rule}
                alwaysPattern={it.alwaysPattern}
                decision={it.decision}
                expired={it.expired}
                keysActive={it.requestId === openRequestId}
                onDecide={(d) => onDecide(it.requestId, d)}
              />
            );
          case "endpoint":
            return (
              <p key={it.key} className="k note">
                {t("sessions.endpointChanged", { endpoint: it.endpoint })}
              </p>
            );
          case "turn":
            return (
              <p key={it.key} className="k note">
                {it.reason === "max_turns" ? t("sessions.maxTurns") : t("sessions.stoppedTurn")}
              </p>
            );
          case "error":
            return <InlineError key={it.key} message={it.message} />;
        }
      })}
    </div>
  );
}
