import { useEffect } from "react";
import { Link } from "react-router-dom";
import { SelftestBadge } from "../components/SelftestBadge";
import { InlineError, Placeholder } from "../components/Status";
import { useAppData } from "../lib/data";
import { formatDateTime, formatNumber } from "../lib/format";
import { useSettings } from "../lib/settings";

export function EndpointsPage() {
  const { t } = useSettings();
  const { endpoints, status, defaultEndpoint } = useAppData();
  const list = endpoints.data;

  useEffect(() => {
    document.title = `${t("endpoints.title")} · thor`;
  }, [t]);

  const st = status.data;

  return (
    <main className="main page" id="content">
      <div>
        <h1>{t("endpoints.title")}</h1>
        <p className="lead">{t("endpoints.lead")}</p>
      </div>
      <div className="card">
        {endpoints.loading && !list ? (
          <Placeholder rows={3} />
        ) : endpoints.error && !list ? (
          <InlineError message={endpoints.error} onRetry={endpoints.reload} />
        ) : !list?.length ? (
          <p className="lead">{t("endpoints.empty")}</p>
        ) : (
          <>
            <div className="table-scroll">
              <table>
                <thead>
                  <tr>
                    <th scope="col">{t("endpoints.name")}</th>
                    <th scope="col">{t("endpoints.protocol")}</th>
                    <th scope="col">{t("endpoints.model")}</th>
                    <th scope="col">{t("endpoints.baseUrl")}</th>
                    <th scope="col">
                      {t("endpoints.selftest")}
                      {st?.selftest_at && <> · {formatDateTime(st.selftest_at)}</>}
                    </th>
                  </tr>
                </thead>
                <tbody>
                  {list.map((e) => {
                    const r = st?.selftest.find((s) => s.endpoint === e.name);
                    const isDefault = e.name === defaultEndpoint?.name;
                    return (
                      <tr key={e.name}>
                        <th scope="row">
                          <b>{e.name}</b>
                          {isDefault && <span className="k"> · {t("endpoints.isDefault")}</span>}
                        </th>
                        <td className="mono">{e.protocol}</td>
                        <td className="mono">{e.model}</td>
                        <td className="mono wrap">{e.base_url}</td>
                        <td>
                          {status.loading && !st ? (
                            <Placeholder rows={1} />
                          ) : status.error && !st ? (
                            <InlineError message={status.error} onRetry={status.reload} />
                          ) : r ? (
                            <>
                              <SelftestBadge status={r.status} /> {r.detail}{" "}
                              <span className="k">· {formatNumber(r.ms)} ms</span>
                            </>
                          ) : (
                            <span className="k">{t("endpoints.notTested")}</span>
                          )}
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
            <p className="saved" role="status">
              {defaultEndpoint && <>{t("endpoints.defaultIs", { name: defaultEndpoint.name })} </>}
              {t("endpoints.changeDefaults")} <Link to="/settings">{t("endpoints.openSettings")}</Link>
            </p>
          </>
        )}
      </div>
    </main>
  );
}
