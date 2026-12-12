import { useState } from "react";
import { api, ApiError, errorMessage } from "../api/client";
import type { Holder, SessionState } from "../api/types";
import { holderFromError } from "../lib/holder";
import { isSendKey } from "../lib/keys";
import { sendKeyLabel, useSettings } from "../lib/settings";
import { InlineError } from "./Status";

export function Composer({
  sessionId,
  state,
  lockedNotice,
  onHolder,
}: {
  sessionId: string;
  state: SessionState | undefined;
  /** Set while another client holds the session: the composer is disabled and says why. */
  lockedNotice?: string | null;
  /** A 409 told us who holds the session now. */
  onHolder?: (h: Holder) => void;
}) {
  const { settings, t } = useSettings();
  const [text, setText] = useState("");
  const [sending, setSending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const key = sendKeyLabel(settings.sendWith);

  const send = () => {
    const body = text.trim();
    if (!body || sending || lockedNotice) return;
    setSending(true);
    setError(null);
    // `/compact` compacts the history instead of being sent to the model.
    const compact = body === "/compact";
    (compact ? api.compact(sessionId) : api.sendMessage(sessionId, body)).then(
      () => {
        setSending(false);
        setText("");
      },
      (e) => {
        setSending(false);
        // 409: another client holds the session; thord says who, in words and in `holder`.
        const h = holderFromError(e);
        if (h !== undefined) onHolder?.(h);
        setError(
          compact && e instanceof ApiError && e.status === 400 ? t("composer.tooShort") : errorMessage(e),
        );
      },
    );
  };

  const placeholder = lockedNotice
    ? lockedNotice
    : state === "waiting"
      ? t("composer.waiting")
      : state === "running"
        ? t("composer.running")
        : t("composer.placeholder", { key });
  const rows = Math.min(8, Math.max(2, text.split("\n").length));

  return (
    <form
      className="comp"
      onSubmit={(e) => {
        e.preventDefault();
        send();
      }}
    >
      <div className="comp-field">
        <textarea
          className="ta"
          rows={rows}
          value={text}
          placeholder={placeholder}
          disabled={!!lockedNotice}
          aria-label={t("composer.label")}
          aria-keyshortcuts={settings.sendWith === "enter" ? "Enter" : "Meta+Enter Control+Enter"}
          onChange={(e) => setText(e.target.value)}
          onKeyDown={(e) => {
            if (isSendKey(e.nativeEvent, settings.sendWith)) {
              e.preventDefault();
              send();
            }
          }}
        />
        {lockedNotice && (
          <span className="k" role="status">
            {lockedNotice}
          </span>
        )}
        {error && <InlineError message={error} />}
      </div>
      <button type="submit" className="btn p" disabled={sending || !text.trim() || !!lockedNotice}>
        {t("composer.send")} <span className="k on-red">{key}</span>
      </button>
    </form>
  );
}
