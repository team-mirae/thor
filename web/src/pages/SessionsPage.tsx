import { useEffect, useState } from "react";
import { useParams } from "react-router-dom";
import { api, errorMessage } from "../api/client";
import type { Decision, ElicitAction } from "../api/types";
import { Composer } from "../components/Composer";
import { Feed } from "../components/Feed";
import { HolderBanner } from "../components/HolderBanner";
import { Rail } from "../components/Rail";
import { SecretsPanel } from "../components/SecretsPanel";
import { Segmented } from "../components/Segmented";
import { SessionList } from "../components/SessionList";
import { NewSessionButton } from "../components/Sidebar";
import { InlineError, Placeholder } from "../components/Status";
import { useAppData } from "../lib/data";
import { openPermission } from "../lib/feed";
import { shortenHome } from "../lib/format";
import { canAct, holderFromError } from "../lib/holder";
import { useSettings } from "../lib/settings";
import { useSessionStream } from "../lib/useSessionStream";

export function SessionsPage() {
  const { id } = useParams();
  return id ? <SessionView key={id} id={id} /> : <SessionsIndex />;
}

function SessionsIndex() {
  const { t } = useSettings();
  useEffect(() => {
    document.title = `${t("nav.sessions")} · thor`;
  }, [t]);
  return (
    <main className="main page" id="content">
      <h1 className="vh">{t("nav.sessions")}</h1>
      <p className="lead desk-only">{t("sessions.pick")}</p>
      <p className="lead mobile-only">{t("sessions.pickMobile")}</p>
      <div>
        <NewSessionButton className="btn p new" />
      </div>
      <div className="mobile-only">
        <SessionList />
      </div>
    </main>
  );
}

function SessionView({ id }: { id: string }) {
  const { t } = useSettings();
  const { endpoints, status, sessions } = useAppData();
  const { feed, connection, loadError, setSession, retry, holder, cutOff, setHolder } = useSessionStream(id);
  const session = feed.session;
  // Another client holds the session: this tab only watches.
  const mayAct = canAct(holder);
  const lockedNotice = mayAct || !holder
    ? null
    : t(cutOff ? "holder.composerCutOff" : "holder.composerHeld", { description: holder.description });
  const [switching, setSwitching] = useState(false);
  const [switchError, setSwitchError] = useState<string | null>(null);
  const [stopError, setStopError] = useState<string | null>(null);
  const active = session?.state === "running" || session?.state === "waiting";

  useEffect(() => {
    document.title = `${session?.title || t("sessions.untitled")} · thor`;
  }, [session?.title, t]);

  // Esc stops the running turn.
  useEffect(() => {
    if (!active || !mayAct) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape" || e.isComposing) return;
      e.preventDefault();
      stop();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  });

  const stop = () => {
    setStopError(null);
    api.stop(id).catch((e) => {
      noteHolder(e);
      setStopError(errorMessage(e));
    });
  };

  /** A 409 from a mutating call carries who holds the session now. */
  const noteHolder = (e: unknown) => {
    const h = holderFromError(e);
    if (h !== undefined) setHolder(h);
  };

  const claim = async () => {
    const res = await api.claim(id);
    setHolder(res.holder);
    sessions.reload();
  };

  const switchTo = (name: string) => {
    setSwitching(true);
    setSwitchError(null);
    api.switchEndpoint(id, name).then(
      (s) => {
        setSwitching(false);
        setSession(s);
        sessions.reload();
      },
      (e) => {
        setSwitching(false);
        noteHolder(e);
        setSwitchError(errorMessage(e));
      },
    );
  };

  const decide = (requestId: string, d: Decision) =>
    api.decide(id, requestId, d).catch((e: unknown) => {
      noteHolder(e);
      throw e;
    });

  const answer = (requestId: string, action: ElicitAction, content?: Record<string, unknown>) =>
    api.answer(id, requestId, action, content).catch((e: unknown) => {
      noteHolder(e);
      throw e;
    });

  if (loadError) {
    return (
      <main className="main page" id="content">
        {loadError.status === 404 ? (
          <p className="lead">{t("sessions.notFound")}</p>
        ) : (
          <InlineError message={loadError.message} onRetry={retry} />
        )}
      </main>
    );
  }

  const eps = endpoints.data ?? [];
  const endpoint = eps.find((e) => e.name === session?.endpoint);
  const open = openPermission(feed);

  return (
    <>
      <main className="main session" id="content">
        <header className="head">
          <div className="head-title">
            {session ? (
              <>
                <h1>{session.title || t("sessions.untitled")}</h1>
                <span className="k">
                  {shortenHome(session.cwd)} · /sessions/{session.id}
                </span>
              </>
            ) : (
              <Placeholder rows={2} />
            )}
          </div>
          <div className="head-ep">
            <span className="k" aria-hidden="true">
              {t("sessions.endpoint")}
            </span>
            {endpoints.error && !endpoints.data ? (
              <InlineError message={endpoints.error} onRetry={endpoints.reload} />
            ) : (
              <Segmented
                label={t("sessions.endpointsLabel")}
                value={session?.endpoint}
                disabled={switching || !session || !mayAct}
                onChange={switchTo}
                options={eps.map((e) => ({
                  value: e.name,
                  label: e.name,
                  title: `${e.protocol} · ${e.base_url}`,
                }))}
              />
            )}
          </div>
          <button
            type="button"
            className="btn"
            onClick={stop}
            disabled={!active || !mayAct}
            aria-keyshortcuts="Escape"
            title={t("sessions.stopLabel")}
          >
            {t("sessions.stop")} <span className="k">Esc</span>
          </button>
          {(switchError || stopError) && (
            <div className="head-err">
              {switchError && <InlineError message={switchError} />}
              {stopError && <InlineError message={stopError} />}
            </div>
          )}
        </header>
        <HolderBanner holder={holder} cutOff={cutOff} onClaim={claim} />
        {connection === "loading" ? (
          <div className="feed">
            <Placeholder rows={5} />
          </div>
        ) : (
          <Feed
            items={feed.items}
            openRequestId={mayAct ? open?.requestId : undefined}
            onDecide={decide}
            onAnswer={answer}
            readOnly={!mayAct}
            empty={t("sessions.emptyFeed", { endpoint: session?.endpoint ?? "" })}
          />
        )}
        {connection === "reconnecting" && (
          <p className="k conn" role="status">
            {t("sessions.reconnecting")}
          </p>
        )}
        <Composer sessionId={id} state={session?.state} lockedNotice={lockedNotice} onHolder={setHolder} />
      </main>
      <Rail session={session} endpoint={endpoint} status={status.data} files={feed.filesRead}>
        <SecretsPanel
          sessionId={id}
          mayAct={mayAct}
          refreshKey={feed.secretsRev}
          reveal={feed.reveal}
          onHolder={noteHolder}
        />
      </Rail>
    </>
  );
}
