// Per-browser preferences, stored in localStorage under "thor.settings".
// Defaults for new sessions live in thor.toml instead (Settings → Defaults).
// index.html reads theme and lang from the same key before first paint.

import { createContext, useCallback, useContext, useEffect, useMemo, useState, type ReactNode } from "react";
import { isLang, translate, type Lang, type MessageKey, type Vars } from "../i18n";

export type Theme = "dark" | "light" | "system";
export type SendWith = "mod-enter" | "enter";

export interface Settings {
  theme: Theme;
  lang: Lang;
  sendWith: SendWith;
  /** When each setting was last saved (ISO strings). */
  savedAt: Partial<Record<SettingKey, string>>;
}

export type SettingKey = "theme" | "lang" | "sendWith";

export const STORAGE_KEY = "thor.settings";

export const defaultSettings: Settings = {
  theme: "dark",
  lang: "en",
  sendWith: "mod-enter",
  savedAt: {},
};

const SETTING_KEYS: SettingKey[] = ["theme", "lang", "sendWith"];

/** Keeps only known keys, so values from older versions (e.g. defaultEndpoint) are ignored. */
function pickSavedAt(v: unknown): Settings["savedAt"] {
  if (!v || typeof v !== "object") return {};
  const out: Settings["savedAt"] = {};
  for (const k of SETTING_KEYS) {
    const at = (v as Record<string, unknown>)[k];
    if (typeof at === "string") out[k] = at;
  }
  return out;
}

export function parseSettings(raw: string | null): Settings {
  if (!raw) return defaultSettings;
  try {
    const v = JSON.parse(raw) as Partial<Settings>;
    return {
      theme: v.theme === "light" || v.theme === "system" ? v.theme : "dark",
      lang: isLang(v.lang) ? v.lang : "en",
      sendWith: v.sendWith === "enter" ? "enter" : "mod-enter",
      savedAt: pickSavedAt(v.savedAt),
    };
  } catch {
    return defaultSettings;
  }
}

function load(): Settings {
  try {
    return parseSettings(localStorage.getItem(STORAGE_KEY));
  } catch {
    return defaultSettings;
  }
}

function systemTheme(): "dark" | "light" {
  return typeof matchMedia === "function" && matchMedia("(prefers-color-scheme: light)").matches
    ? "light"
    : "dark";
}

interface SettingsContextValue {
  settings: Settings;
  resolvedTheme: "dark" | "light";
  set: <K extends SettingKey>(key: K, value: Settings[K]) => void;
  t: (key: MessageKey, vars?: Vars) => string;
}

const SettingsContext = createContext<SettingsContextValue | null>(null);

export function SettingsProvider({ children }: { children: ReactNode }) {
  const [settings, setSettings] = useState<Settings>(load);
  const [system, setSystem] = useState<"dark" | "light">(systemTheme);

  useEffect(() => {
    if (typeof matchMedia !== "function") return;
    const mq = matchMedia("(prefers-color-scheme: light)");
    const on = () => setSystem(mq.matches ? "light" : "dark");
    mq.addEventListener("change", on);
    return () => mq.removeEventListener("change", on);
  }, []);

  // Keep tabs in step with each other.
  useEffect(() => {
    const on = (e: StorageEvent) => {
      if (e.key === STORAGE_KEY) setSettings(parseSettings(e.newValue));
    };
    window.addEventListener("storage", on);
    return () => window.removeEventListener("storage", on);
  }, []);

  const resolvedTheme = settings.theme === "system" ? system : settings.theme;

  useEffect(() => {
    document.documentElement.dataset.theme = resolvedTheme;
  }, [resolvedTheme]);

  useEffect(() => {
    document.documentElement.lang = settings.lang;
  }, [settings.lang]);

  const set = useCallback(<K extends SettingKey>(key: K, value: Settings[K]) => {
    setSettings((prev) => {
      const next: Settings = {
        ...prev,
        [key]: value,
        savedAt: { ...prev.savedAt, [key]: new Date().toISOString() },
      };
      try {
        localStorage.setItem(STORAGE_KEY, JSON.stringify(next));
      } catch {
        // Storage can be unavailable (private mode); the choice still applies for this visit.
      }
      return next;
    });
  }, []);

  const t = useCallback(
    (key: MessageKey, vars?: Vars) => translate(settings.lang, key, vars),
    [settings.lang],
  );

  const value = useMemo(
    () => ({ settings, resolvedTheme, set, t }),
    [settings, resolvedTheme, set, t],
  );
  return <SettingsContext.Provider value={value}>{children}</SettingsContext.Provider>;
}

export function useSettings(): SettingsContextValue {
  const v = useContext(SettingsContext);
  if (!v) throw new Error("useSettings outside SettingsProvider");
  return v;
}

/** Shortcut for components that only need strings. */
export function useT() {
  return useSettings().t;
}

/** The send-key label shown on buttons and in settings. */
export function sendKeyLabel(sendWith: SendWith): string {
  if (sendWith === "enter") return "↵";
  const mac = typeof navigator !== "undefined" && /Mac|iPhone|iPad/.test(navigator.platform || navigator.userAgent);
  return mac ? "⌘↵" : "Ctrl+↵";
}
