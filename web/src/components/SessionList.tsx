import { Link, useParams } from "react-router-dom";
import type { Session } from "../api/types";
import { useAppData } from "../lib/data";
import { formatDate, formatTime, groupByLocalDate } from "../lib/format";
import { holderListKey } from "../lib/holder";
import { useT } from "../lib/settings";
import { InlineError, Placeholder } from "./Status";
import type { MessageKey } from "../i18n";

export function stateKey(s: Session["state"]): MessageKey {
  return `state.${s}` as MessageKey;
}

/** Sessions grouped by local date, newest first. */
export function SessionList() {
  const { sessions } = useAppData();
  const { id } = useParams();
  const t = useT();
  const today = formatDate(new Date());

  if (sessions.loading && !sessions.data) {
    return (
      <div className="sess-pad">
        <Placeholder rows={4} />
      </div>
    );
  }
  if (sessions.error && !sessions.data) {
    return (
      <div className="sess-pad">
        <InlineError message={sessions.error} onRetry={sessions.reload} />
      </div>
    );
  }
  const list = sessions.data ?? [];
  if (!list.length) return <p className="sess-pad k empty">{t("side.empty")}</p>;

  return (
    <nav className="sess-list" aria-label={t("side.sessionsLabel")}>
      {groupByLocalDate(list, (s) => s.created_at).map((g) => (
        <div key={g.date}>
          <h2 className="h6">{g.date === today ? `${t("side.today")} · ${g.date}` : g.date}</h2>
          <ul className="sess">
            {g.items.map((s) => (
              <li key={s.id}>
                <Link
                  to={`/sessions/${encodeURIComponent(s.id)}`}
                  className={s.id === id ? "on" : undefined}
                  aria-current={s.id === id ? "page" : undefined}
                >
                  <span className="sess-title">{s.title || t("sessions.untitled")}</span>
                  <span className="k">
                    {formatTime(s.created_at)} · {s.endpoint} · {t(stateKey(s.state))}
                    {s.holder !== undefined && <> · {t(holderListKey(s.holder))}</>}
                  </span>
                </Link>
              </li>
            ))}
          </ul>
        </div>
      ))}
      {sessions.error && <InlineError message={sessions.error} onRetry={sessions.reload} />}
    </nav>
  );
}
