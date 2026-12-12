import { useEffect, useState } from "react";
import { DefaultsSection } from "../components/DefaultsSection";
import { Segmented } from "../components/Segmented";
import { LANGS, type Lang } from "../i18n";
import { useAppData } from "../lib/data";
import { formatDateTime, formatTime, timeZoneName } from "../lib/format";
import { sendKeyLabel, useSettings, type SendWith, type SettingKey, type Theme } from "../lib/settings";

function useMinuteClock() {
  const [now, setNow] = useState(() => new Date());
  useEffect(() => {
    const id = window.setInterval(() => setNow(new Date()), 30_000);
    return () => window.clearInterval(id);
  }, []);
  return now;
}

export function SettingsPage() {
  const { settings, set, t } = useSettings();
  const now = useMinuteClock();
  const { endpoints } = useAppData();

  useEffect(() => {
    document.title = `${t("settings.title")} · thor`;
  }, [t]);

  const saved = (key: SettingKey) => {
    const at = settings.savedAt[key];
    return (
      <span className="saved" role="status">
        {at ? t("settings.saved", { time: formatTime(at) }) : t("settings.notChanged")}
      </span>
    );
  };

  return (
    <main className="main page" id="content">
      <div>
        <h1>{t("settings.title")}</h1>
        <p className="lead">{t("settings.lead")}</p>
      </div>
      <section className="card narrow" aria-labelledby="browser-title">
        <h2 id="browser-title">{t("settings.browserTitle")}</h2>
        <div className="row">
          <span>{t("settings.theme")}</span>
          <Segmented<Theme>
            label={t("settings.theme")}
            value={settings.theme}
            onChange={(v) => set("theme", v)}
            options={[
              { value: "dark", label: t("settings.dark") },
              { value: "light", label: t("settings.light") },
              { value: "system", label: t("settings.system") },
            ]}
          />
          {saved("theme")}
        </div>
        <div className="row">
          <span>{t("settings.language")}</span>
          <Segmented<Lang>
            label={t("settings.language")}
            value={settings.lang}
            onChange={(v) => set("lang", v)}
            options={LANGS.map((l) => ({ value: l.value, label: l.label, lang: l.value }))}
          />
          {saved("lang")}
        </div>
        <div className="row">
          <span>{t("settings.sendWith")}</span>
          <Segmented<SendWith>
            label={t("settings.sendWith")}
            value={settings.sendWith}
            onChange={(v) => set("sendWith", v)}
            options={[
              { value: "mod-enter", label: sendKeyLabel("mod-enter"), ariaLabel: "Command or Control + Enter" },
              { value: "enter", label: sendKeyLabel("enter"), ariaLabel: "Enter" },
            ]}
          />
          {saved("sendWith")}
        </div>
        <div className="row">
          <span>{t("settings.dates")}</span>
          <span className="mono">
            {formatDateTime(now)} {timeZoneName(now)} · {t("settings.24h")}
          </span>
          <span className="saved">{t("settings.fixed")}</span>
        </div>
      </section>
      <DefaultsSection onSaved={endpoints.reload} />
    </main>
  );
}
