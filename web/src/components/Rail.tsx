import type { ReactNode } from "react";
import type { Endpoint, Session, Status } from "../api/types";
import type { FileRead } from "../lib/feed";
import { formatNumber, stripScheme } from "../lib/format";
import { useT } from "../lib/settings";
import { SelftestBadge } from "./SelftestBadge";

function basename(p: string) {
  const parts = p.split("/").filter(Boolean);
  return parts[parts.length - 1] ?? p;
}

export function Rail(props: {
  session: Session | null;
  endpoint: Endpoint | undefined;
  status: Status | undefined;
  files: FileRead[];
  /** Extra sections, shown after the files (the session's secrets). */
  children?: ReactNode;
}) {
  const { session, endpoint, status, files, children } = props;
  const t = useT();
  const selftest = status?.selftest.find((s) => s.endpoint === endpoint?.name);
  return (
    <aside className="rail" aria-label={t("rail.label")}>
      <section>
        <h2>{t("rail.context")}</h2>
        {session ? (
          <div className="kv">
            <span>{t("rail.input")}</span>
            <span className="mono">{formatNumber(session.usage.input_tokens)}</span>
            <span>{t("rail.output")}</span>
            <span className="mono">{formatNumber(session.usage.output_tokens)}</span>
          </div>
        ) : (
          <span className="k">–</span>
        )}
      </section>
      <section>
        <h2>{t("rail.endpoint")}</h2>
        <div className="kv">
          <span>{t("rail.name")}</span>
          <span>{session?.endpoint ?? "–"}</span>
          {session?.interface && (
            <>
              <span>{t("rail.lastRun")}</span>
              <span>{t(`interface.${session.interface}`)}</span>
            </>
          )}
          {endpoint && (
            <>
              <span>{t("rail.protocol")}</span>
              <span>{endpoint.protocol}</span>
              <span>{t("rail.model")}</span>
              <span className="mono">{endpoint.model}</span>
              <span>{t("rail.baseUrl")}</span>
              <span className="mono wrap">{stripScheme(endpoint.base_url)}</span>
            </>
          )}
          {selftest && (
            <>
              <span>{t("rail.selftest")}</span>
              <span>
                <SelftestBadge status={selftest.status} /> {selftest.detail}
              </span>
            </>
          )}
        </div>
      </section>
      <section>
        <h2>{t("rail.filesRead")}</h2>
        {files.length ? (
          <ul className="files">
            {files.map((f) => (
              <li key={f.path} title={f.path}>
                <span>{basename(f.path)}</span>
                <span>{f.detail ?? ""}</span>
              </li>
            ))}
          </ul>
        ) : (
          <span className="k">{t("rail.noFiles")}</span>
        )}
      </section>
      {children}
      <section>
        <h2>{t("rail.sandbox")}</h2>
        <span>{status?.sandbox ?? "–"}</span>
      </section>
    </aside>
  );
}
