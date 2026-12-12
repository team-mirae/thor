import { useEffect } from "react";
import { api } from "../api/client";
import { InlineError, Placeholder } from "../components/Status";
import { useResource } from "../lib/data";
import { useSettings } from "../lib/settings";

export function PermissionsPage() {
  const { t } = useSettings();
  const perms = useResource(api.permissions);
  const p = perms.data;

  useEffect(() => {
    document.title = `${t("permissions.title")} · thor`;
  }, [t]);

  return (
    <main className="main page" id="content">
      <div>
        <h1>{t("permissions.title")}</h1>
        <p className="lead">{t("permissions.lead")}</p>
      </div>
      <div className="card narrow">
        {perms.loading && !p ? (
          <Placeholder rows={4} />
        ) : perms.error && !p ? (
          <InlineError message={perms.error} onRetry={perms.reload} />
        ) : p && !p.rules.length ? (
          <p className="lead">{t("permissions.empty", { source: p.source })}</p>
        ) : p ? (
          <>
            <p className="lead">{t("permissions.source", { source: p.source })}</p>
            <ol className="rules">
              {p.rules.map((r, i) => (
                <li key={i} className="rule">
                  <span className="k">{i + 1}</span>
                  <span>
                    <span className={r.action === "deny" ? "tag" : "okt"}>{r.action}</span>
                  </span>
                  <span className="mono">{r.pattern}</span>
                </li>
              ))}
            </ol>
          </>
        ) : null}
      </div>
    </main>
  );
}
