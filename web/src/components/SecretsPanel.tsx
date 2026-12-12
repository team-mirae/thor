import { useCallback, useEffect, useState } from "react";
import { api, errorMessage } from "../api/client";
import type { SecretInfo, SecretList } from "../api/types";
import { useT } from "../lib/settings";
import { InlineError } from "./Status";

/** How a secret came to be, in words. */
export function originLabel(s: SecretInfo, t: ReturnType<typeof useT>): string {
  if (s.by === "generated") return t("secrets.generated", { bits: s.bits ?? 0 });
  return s.by === "user" ? t("secrets.byYou") : t("secrets.byModel");
}

/**
 * The session's secrets: names and metadata for everyone, values and
 * changes for the session's holder only. A value is shown here, in the
 * browser, and nowhere in the conversation.
 */
export function SecretsPanel(props: {
  sessionId: string;
  /** This client holds the session. */
  mayAct: boolean;
  /** Changes when the list may have: a secret tool ran, or one was shown. */
  refreshKey: number;
  /** A secret the agent asked to show (`secret_shown`), revealed once. */
  reveal?: { name: string; seq: number };
  onHolder?: (e: unknown) => void;
}) {
  const { sessionId, mayAct, refreshKey, reveal, onHolder } = props;
  const t = useT();
  const [list, setList] = useState<SecretList | null>(null);
  const [shown, setShown] = useState<{ name: string; value: string } | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [name, setName] = useState("");
  const [value, setValue] = useState("");
  const [busy, setBusy] = useState(false);

  const fail = useCallback(
    (e: unknown) => {
      onHolder?.(e);
      setError(errorMessage(e));
    },
    [onHolder],
  );
  const load = useCallback(() => {
    api.secrets(sessionId).then(setList, fail);
  }, [sessionId, fail]);

  useEffect(load, [load, refreshKey]);
  // Another session's value must not stay on screen.
  useEffect(() => setShown(null), [sessionId]);

  const show = useCallback(
    (n: string) => {
      setError(null);
      api.secret(sessionId, n).then(setShown, fail);
    },
    [sessionId, fail],
  );
  const revealSeq = reveal?.seq;
  const revealName = reveal?.name;
  useEffect(() => {
    if (mayAct && revealName && revealSeq !== undefined) show(revealName);
  }, [mayAct, revealName, revealSeq, show]);

  const save = async () => {
    if (busy || !name.trim() || !value) return;
    setBusy(true);
    setError(null);
    try {
      await api.setSecret(sessionId, name.trim(), value);
      setName("");
      setValue("");
      load();
    } catch (e) {
      fail(e);
    } finally {
      setBusy(false);
    }
  };
  const remove = (n: string) => {
    setError(null);
    if (shown?.name === n) setShown(null);
    api.deleteSecret(sessionId, n).then(load, fail);
  };

  const secrets = list?.secrets ?? [];
  return (
    <section aria-label={t("secrets.title")}>
      <h2>{t("secrets.title")}</h2>
      {secrets.length === 0 ? (
        <span className="k">{t("secrets.none")}</span>
      ) : (
        <ul className="files secrets">
          {secrets.map((s) => (
            <li key={s.name} title={`${originLabel(s, t)} · ${s.uses.map((u) => u.tool).join(", ")}`}>
              <span>{s.name}</span>
              <span>
                {t("secrets.length", { n: s.length })}
                {mayAct && (
                  <>
                    {" "}
                    <button type="button" className="link" onClick={() => show(s.name)}>
                      {t("secrets.show")}
                    </button>{" "}
                    <button type="button" className="link" onClick={() => remove(s.name)}>
                      {t("secrets.delete")}
                    </button>
                  </>
                )}
              </span>
            </li>
          ))}
        </ul>
      )}
      {list?.kept === "memory" && secrets.length > 0 && <p className="k">{t("secrets.memory")}</p>}
      {shown && (
        <div className="secret-shown" role="status">
          <b>{shown.name}</b>
          <code className="ask-cmd">{shown.value}</code>
          <span className="k">{t("secrets.warning")}</span>
          <button type="button" className="btn" onClick={() => setShown(null)}>
            {t("secrets.hide")}
          </button>
        </div>
      )}
      {mayAct && (
        <form
          className="secret-new"
          onSubmit={(e) => {
            e.preventDefault();
            void save();
          }}
        >
          <input
            aria-label={t("secrets.name")}
            placeholder={t("secrets.name")}
            value={name}
            autoComplete="off"
            onChange={(e) => setName(e.target.value)}
          />
          <input
            aria-label={t("secrets.value")}
            placeholder={t("secrets.value")}
            type="password"
            value={value}
            autoComplete="new-password"
            onChange={(e) => setValue(e.target.value)}
          />
          <button type="submit" className="btn" disabled={busy || !name.trim() || !value}>
            {t("secrets.set")}
          </button>
        </form>
      )}
      {error && <InlineError message={error} />}
    </section>
  );
}
