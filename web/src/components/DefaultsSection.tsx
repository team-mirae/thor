// Settings → Defaults: the default endpoint and each endpoint's default model,
// effort and fast mode. thord writes these to thor.toml; they apply to new
// sessions, while running sessions keep theirs.

import { useCallback, useEffect, useState, type ReactNode } from "react";
import { api, errorMessage } from "../api/client";
import type { EndpointDefaults, SettingsSaved, SettingsView } from "../api/types";
import { formatTime, shortenHome } from "../lib/format";
import { useT } from "../lib/settings";
import { Segmented } from "./Segmented";
import { InlineError, Placeholder } from "./Status";

/** The Segmented value for "no effort set: the model decides". */
const MODEL_DECIDES = "";

interface SaveState {
  saving?: boolean;
  savedAt?: string;
  error?: string;
}

interface ModelsState {
  loading?: boolean;
  models?: string[];
  error?: string;
}

export function DefaultsSection({ onSaved }: { onSaved?: () => void }) {
  const t = useT();
  const [view, setView] = useState<SettingsView | undefined>(undefined);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [saves, setSaves] = useState<Record<string, SaveState>>({});

  const load = useCallback(() => {
    setLoadError(null);
    api.settings().then(setView, (e) => setLoadError(errorMessage(e)));
  }, []);
  useEffect(load, [load]);

  /** Runs one save; `key` names the thing changed, so its result shows next to it. */
  const save = (key: string, run: () => Promise<SettingsSaved>) => {
    setSaves((s) => ({ ...s, [key]: { ...s[key], saving: true, error: undefined } }));
    run().then(
      (res) => {
        setView(res);
        setSaves((s) => ({ ...s, [key]: { savedAt: res.saved_at } }));
        onSaved?.();
      },
      (e) => setSaves((s) => ({ ...s, [key]: { ...s[key], saving: false, error: errorMessage(e) } })),
    );
  };

  const path = view ? shortenHome(view.config_path) : "";
  const result = (key: string) => {
    const st = saves[key];
    if (!st) return null;
    return (
      <div className="def-result">
        {st.saving ? (
          <span className="saved" role="status">
            {t("defaults.saving")}
          </span>
        ) : st.savedAt ? (
          <span className="saved" role="status">
            {t("defaults.savedTo", { path, time: formatTime(st.savedAt) })}
          </span>
        ) : null}
        {st.error && <InlineError message={st.error} />}
      </div>
    );
  };

  return (
    <section className="card narrow" aria-labelledby="defaults-title">
      <h2 id="defaults-title">{t("defaults.title")}</h2>
      {!view ? (
        loadError ? (
          <InlineError message={loadError} onRetry={load} />
        ) : (
          <Placeholder rows={4} />
        )
      ) : (
        <>
          <p className="lead">{t("defaults.lead", { path })}</p>
          <div className="row">
            <span>{t("defaults.endpoint")}</span>
            {view.endpoints.length ? (
              <div className="def-ctl">
                <Segmented
                  label={t("defaults.endpoint")}
                  value={view.default_endpoint ?? undefined}
                  disabled={saves.default?.saving}
                  onChange={(name) => save("default", () => api.saveSettings({ default_endpoint: name }))}
                  options={view.endpoints.map((e) => ({
                    value: e.name,
                    label: e.name,
                    title: `${e.protocol} · ${e.base_url}`,
                  }))}
                />
                {!view.default_endpoint && <span className="k">{t("defaults.endpointNotSet")}</span>}
              </div>
            ) : (
              <span className="k">{t("defaults.noEndpoints")}</span>
            )}
            {result("default")}
          </div>
          {view.endpoints.map((e) => (
            <EndpointBlock key={e.name} ep={e} saves={saves} save={save} result={result} />
          ))}
        </>
      )}
    </section>
  );
}

function EndpointBlock({
  ep,
  saves,
  save,
  result,
}: {
  ep: EndpointDefaults;
  saves: Record<string, SaveState>;
  save: (key: string, run: () => Promise<SettingsSaved>) => void;
  result: (key: string) => ReactNode;
}) {
  const t = useT();
  const [models, setModels] = useState<ModelsState>({});
  const [typed, setTyped] = useState("");
  const k = (what: string) => `${ep.name}.${what}`;

  const loadModels = () => {
    setModels({ loading: true });
    api.endpointModels(ep.name).then(
      (r) => setModels({ models: r.models }),
      (e) => setModels({ error: errorMessage(e) }),
    );
  };
  const saveModel = (model: string) => save(k("model"), () => api.saveEndpoint(ep.name, { model }));

  return (
    <div className="def-ep" role="group" aria-labelledby={`def-ep-${ep.name}`}>
      <h3 id={`def-ep-${ep.name}`}>
        {ep.name} <span className="k">· {ep.protocol} · {ep.base_url}</span>
      </h3>

      <div className="row">
        <span>{t("defaults.model")}</span>
        <div className="def-ctl">
          <div className="btns">
            <span className="mono">{t("defaults.currentModel", { model: ep.model })}</span>
            <button type="button" className="btn sm" onClick={loadModels} disabled={models.loading}>
              {t("defaults.loadModels")}
            </button>
            {models.loading && (
              <span className="k" role="status">
                {t("defaults.loadingModels")}
              </span>
            )}
          </div>
          {models.error && <InlineError message={models.error} onRetry={loadModels} />}
          {models.models &&
            (models.models.length ? (
              <div className={models.models.length > 12 ? "def-models scroll" : "def-models"}>
                <Segmented
                  label={t("defaults.modelsLabel", { name: ep.name })}
                  value={ep.model}
                  disabled={saves[k("model")]?.saving}
                  onChange={saveModel}
                  options={models.models.map((m) => ({ value: m, label: m }))}
                />
              </div>
            ) : (
              <span className="k">{t("defaults.noModels", { name: ep.name })}</span>
            ))}
          <form
            className="btns"
            onSubmit={(ev) => {
              ev.preventDefault();
              const id = typed.trim();
              if (id) saveModel(id);
            }}
          >
            <input
              className="inp mono"
              value={typed}
              onChange={(ev) => setTyped(ev.target.value)}
              placeholder={t("defaults.modelPlaceholder")}
              aria-label={t("defaults.modelInput", { name: ep.name })}
              spellCheck={false}
              autoComplete="off"
            />
            <button type="submit" className="btn sm" disabled={!typed.trim() || saves[k("model")]?.saving}>
              {t("defaults.save")}
            </button>
          </form>
        </div>
        {result(k("model"))}
      </div>

      <div className="row">
        <span>{t("defaults.effort")}</span>
        {ep.effort_levels.length ? (
          <Segmented
            label={`${t("defaults.effort")}: ${ep.name}`}
            value={ep.effort ?? MODEL_DECIDES}
            disabled={saves[k("effort")]?.saving}
            onChange={(v) =>
              save(k("effort"), () => api.saveEndpoint(ep.name, { effort: v === MODEL_DECIDES ? null : v }))
            }
            options={[
              { value: MODEL_DECIDES, label: t("defaults.modelDecides") },
              ...ep.effort_levels.map((l) => ({ value: l, label: l })),
            ]}
          />
        ) : (
          <span className="k">{t("defaults.effortUnsupported")}</span>
        )}
        {result(k("effort"))}
      </div>

      <div className="row">
        <span>{t("defaults.fast")}</span>
        {ep.fast_supported ? (
          <Segmented<"on" | "off">
            label={`${t("defaults.fast")}: ${ep.name}`}
            value={ep.fast ? "on" : "off"}
            disabled={saves[k("fast")]?.saving}
            onChange={(v) => save(k("fast"), () => api.saveEndpoint(ep.name, { fast: v === "on" }))}
            options={[
              { value: "on", label: t("defaults.on") },
              { value: "off", label: t("defaults.off") },
            ]}
          />
        ) : (
          <span className="k">{t("defaults.fastUnsupported")}</span>
        )}
        {result(k("fast"))}
      </div>
    </div>
  );
}
