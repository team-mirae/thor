import { NavLink, useLocation } from "react-router-dom";
import { api } from "../api/client";
import { useAppData, useResource } from "../lib/data";
import { useNewSession } from "../lib/newSession";
import { useSettings } from "../lib/settings";
import type { MessageKey } from "../i18n";
import { SessionList } from "./SessionList";
import { InlineError } from "./Status";

export const NAV: { to: string; label: MessageKey; keys: string }[] = [
  { to: "/sessions", label: "nav.sessions", keys: "G S" },
  { to: "/endpoints", label: "nav.endpoints", keys: "G E" },
  { to: "/permissions", label: "nav.permissions", keys: "G P" },
  { to: "/settings", label: "nav.settings", keys: "G ," },
];

export function Logo() {
  const { resolvedTheme } = useSettings();
  const src = resolvedTheme === "dark" ? "/thor-lockup-horizontal-on-ink.svg" : "/thor-lockup-horizontal.svg";
  return <img className="logo" src={src} alt="thor by team-mirae" />;
}

export function NewSessionButton({ className = "btn new" }: { className?: string }) {
  const { create, creating, error } = useNewSession();
  const { t } = useSettings();
  return (
    <div className="new-wrap">
      <button
        type="button"
        className={className}
        onClick={create}
        disabled={creating}
        aria-keyshortcuts="G N"
      >
        <span>{creating ? t("side.creating") : t("nav.newSession")}</span>
        <span className="k">G N</span>
      </button>
      {error && <InlineError message={error} />}
    </div>
  );
}

function Footer() {
  const { status } = useAppData();
  const ready = useResource(api.ready, 30_000);
  const { t } = useSettings();
  const s = status.data;

  if (status.loading && !s) {
    return (
      <div className="foot" role="status">
        <span className="sq" aria-hidden="true" />
        {t("foot.checking")}
      </div>
    );
  }
  if (!s) {
    return (
      <div className="foot" role="status">
        <span className="sq bad" aria-hidden="true" />
        {t("foot.unreachable")}
        <br />
        <span className="k">{status.error}</span>
      </div>
    );
  }
  const attention = s.selftest.filter((r) => r.status !== "ok").length;
  const isReady = ready.data !== false && !status.error;
  return (
    <div className="foot" role="status">
      <span className={isReady ? "sq" : "sq bad"} aria-hidden="true" />
      {isReady ? t("foot.ready") : t("foot.notReady")} · v{s.version}
      <br />
      <span className="k">{s.auth === "stub" ? t("foot.authStub") : t("foot.auth", { auth: s.auth })}</span>
      {attention > 0 && (
        <>
          <br />
          <span className="k">{t("foot.selftestWarn", { n: attention })}</span>
        </>
      )}
      {status.error && (
        <>
          <br />
          <span className="k">{status.error}</span>
        </>
      )}
    </div>
  );
}

export function Sidebar() {
  const { t } = useSettings();
  const { pathname } = useLocation();
  const onSessions = pathname === "/" || pathname.startsWith("/sessions");
  return (
    <aside className="side">
      <Logo />
      <nav className="nav" aria-label={t("nav.label")}>
        {NAV.map((n) => (
          <NavLink
            key={n.to}
            to={n.to}
            className={({ isActive }) => (isActive || (n.to === "/sessions" && onSessions) ? "on" : undefined)}
            aria-keyshortcuts={n.keys}
          >
            {t(n.label)} <span className="k">{n.keys}</span>
          </NavLink>
        ))}
      </nav>
      {onSessions && (
        <>
          <div className="side-new">
            <NewSessionButton />
          </div>
          <div className="side-scroll">
            <SessionList />
          </div>
        </>
      )}
      <Footer />
    </aside>
  );
}

/** Below 760px this replaces the sidebar. */
export function TabBar() {
  const { t } = useSettings();
  const { pathname } = useLocation();
  return (
    <nav className="tabbar" aria-label={t("nav.label")}>
      {NAV.map((n) => {
        const on = pathname.startsWith(n.to) || (n.to === "/sessions" && pathname === "/");
        return (
          <NavLink key={n.to} to={n.to} className={on ? "on" : undefined} aria-current={on ? "page" : undefined}>
            {t(n.label)}
          </NavLink>
        );
      })}
    </nav>
  );
}
