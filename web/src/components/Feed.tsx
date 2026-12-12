import { useLayoutEffect, useRef } from "react";
import type { Decision, ElicitAction } from "../api/types";
import type { FeedItem, SubRow, ToolRow } from "../lib/feed";
import { formatNumber } from "../lib/format";
import { useT } from "../lib/settings";
import { Markdown } from "./Markdown";
import { PermissionCard } from "./PermissionCard";
import { QuestionCard } from "./QuestionCard";
import { InlineError } from "./Status";

function ResultCell({ result }: { result?: { ok: boolean; summary: string } }) {
  const t = useT();
  return (
    <span>
      {!result ? (
        <span className="k">{t("sessions.running")}</span>
      ) : result.ok ? (
        result.summary
      ) : (
        <>
          <span className="tag">{t("sessions.toolFailed").toUpperCase()}</span> {result.summary}
        </>
      )}
    </span>
  );
}

/** A subagent's tool calls, indented under its `task` row. */
function SubRows({ rows, label }: { rows: SubRow[]; label: string }) {
  return (
    <ul className="tool sub" aria-label={label}>
      {rows.map((r) => (
        <li key={r.key}>
          <span>{r.tool}</span>
          <b>{r.summary}</b>
          <ResultCell result={r.result} />
        </li>
      ))}
    </ul>
  );
}

function ToolRows({ rows }: { rows: ToolRow[] }) {
  const t = useT();
  return (
    <ul className="tool">
      {rows.map((r) => (
        <li key={r.callId} className={r.sub ? "has-sub" : undefined}>
          <span>{r.tool}</span>
          <b>{r.summary}</b>
          <ResultCell result={r.result} />
          {r.sub && r.sub.length > 0 && (
            <SubRows rows={r.sub} label={t("sessions.subagentLabel", { task: r.summary })} />
          )}
        </li>
      ))}
    </ul>
  );
}

export function Feed(props: {
  items: FeedItem[];
  openRequestId: string | undefined;
  onDecide: (requestId: string, d: Decision) => Promise<void>;
  onAnswer: (requestId: string, action: ElicitAction, content?: Record<string, unknown>) => Promise<void>;
  empty: string;
  /** Another client holds the session: permission buttons are disabled. */
  readOnly?: boolean;
}) {
  const { items, openRequestId, onDecide, onAnswer, empty, readOnly } = props;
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
                keysActive={!readOnly && it.requestId === openRequestId}
                readOnly={readOnly}
                onDecide={(d) => onDecide(it.requestId, d)}
              />
            );
          case "question":
            return (
              <QuestionCard
                key={it.key}
                source={it.source}
                message={it.message}
                mode={it.mode}
                schema={it.schema}
                url={it.url}
                action={it.action}
                expired={it.expired}
                readOnly={readOnly}
                onAnswer={(action, content) => onAnswer(it.requestId, action, content)}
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
          case "note":
            return (
              <p key={it.key} className="k note">
                {it.text}
              </p>
            );
          case "secret":
            return (
              <p key={it.key} className="k note">
                {t("secrets.shownNote", { name: it.name })}
              </p>
            );
          case "error":
            return <InlineError key={it.key} message={it.message} />;
          case "compacted":
            return (
              <p key={it.key} className="k divider" role="separator">
                <span>
                  {t("sessions.compacted", {
                    tokens: formatNumber(it.beforeTokens),
                    messages: it.afterMessages,
                    strategy: it.strategy,
                  })}
                </span>
              </p>
            );
        }
      })}
    </div>
  );
}
