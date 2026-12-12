import { useEffect } from "react";
import { useSearchParams } from "react-router-dom";
import { Segmented } from "../components/Segmented";
import { SelftestBadge } from "../components/SelftestBadge";
import { InlineError, Placeholder } from "../components/Status";
import { useAppData } from "../lib/data";
import { formatDateTime, formatNumber, formatTime } from "../lib/format";
import { useSettings } from "../lib/settings";

export function EndpointsPage() {
  const { settings, set, t } = useSettings();
  const { endpoints, status, defaultEndpoint, defaultIsUsers } = useAppData();
  const [params, setParams] = useSearchParams();
  const param = params.get("default");
  const list = endpoints.data;

  useEffect(() => {
    document.title = `${t("endpoints.title")} · thor`;
  }, [t]);

  // The URL reproduces the screen: ?default=<name>. A valid name in the URL is
  // the user's choice; otherwise the URL is corrected to the effective default.
  useEffect(() => {
    if (!list) return;
    if (param && param !== defaultEndpoint?.name && list.some((e) => e.name === param)) {
      set("defaultEndpoint", param);
      return;
    }
    if (defaultEndpoint && param !== defaultEndpoint.name) {
      setParams({ default: defaultEndpoint.name }, { replace: true });
    }
  }, [list, param, defaultEndpoint, set, setParams]);

  const choose = (name: string) => {
    set("defaultEndpoint", name);
    setParams({ default: name }, { replace: true });
  };

  const st = status.data;
  const savedAt = settings.savedAt.defaultEndpoint;
  const url = defaultEndpoint ? `/endpoints?default=${encodeURIComponent(defaultEndpoint.name)}` : "/endpoints";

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
                    <th scope="col">{t("endpoints.yourDefault")}</th>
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
                        <td>
                          <Segmented
                            label={`${t("endpoints.yourDefault")}: ${e.name}`}
                            value={isDefault ? e.name : undefined}
                            onChange={choose}
                            options={[
                              {
                                value: e.name,
                                label: isDefault ? t("endpoints.default") : t("endpoints.useAsDefault"),
                              },
                            ]}
                          />
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
            {defaultEndpoint && (
              <p className="saved" role="status">
                {defaultIsUsers && savedAt
                  ? t("endpoints.saved", { time: formatTime(savedAt), name: defaultEndpoint.name, url })
                  : t("endpoints.operatorDefault", { name: defaultEndpoint.name })}
              </p>
            )}
          </>
        )}
      </div>
    </main>
  );
}
