import { Link, Navigate, Outlet, Route, Routes } from "react-router-dom";
import { Sidebar, TabBar } from "./components/Sidebar";
import { DataProvider } from "./lib/data";
import { useGoKeys } from "./lib/goKeys";
import { NewSessionProvider, useNewSession } from "./lib/newSession";
import { SettingsProvider, useT } from "./lib/settings";
import { EndpointsPage } from "./pages/EndpointsPage";
import { PermissionsPage } from "./pages/PermissionsPage";
import { SessionsPage } from "./pages/SessionsPage";
import { SettingsPage } from "./pages/SettingsPage";

function Shell() {
  const t = useT();
  const { create } = useNewSession();
  useGoKeys(create);
  return (
    <div className="app">
      <a className="skip" href="#content">
        {t("nav.skip")}
      </a>
      <Sidebar />
      <Outlet />
      <TabBar />
    </div>
  );
}

function NotFound() {
  const t = useT();
  return (
    <main className="main page" id="content">
      <h1>{t("notFound.title")}</h1>
      <p className="lead">
        <Link to="/sessions">{t("notFound.body")}</Link>
      </p>
    </main>
  );
}

export function App() {
  return (
    <SettingsProvider>
      <DataProvider>
        <NewSessionProvider>
          <Routes>
            <Route element={<Shell />}>
              <Route index element={<Navigate to="/sessions" replace />} />
              <Route path="sessions" element={<SessionsPage />} />
              <Route path="sessions/:id" element={<SessionsPage />} />
              <Route path="endpoints" element={<EndpointsPage />} />
              <Route path="permissions" element={<PermissionsPage />} />
              <Route path="settings" element={<SettingsPage />} />
              <Route path="*" element={<NotFound />} />
            </Route>
          </Routes>
        </NewSessionProvider>
      </DataProvider>
    </SettingsProvider>
  );
}
