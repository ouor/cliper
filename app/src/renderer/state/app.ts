// App-level UI state: engine status, settings, navigation, overlays, toasts, dialogs.
import { create } from "zustand";
import type { EngineStatus } from "../../shared/bridge";
import { DEFAULT_SETTINGS, type AppSettings } from "../../shared/settings";
import type { SystemInfo } from "@ipc/generated/SystemInfo";

export type WorkspaceMode = "review" | "talk" | "export";
export type Route = { name: "home" } | { name: "workspace"; projectId: string; mode: WorkspaceMode };
export type SettingsTab = "general" | "detect" | "video" | "storage" | "talk" | "export" | "keys" | "advanced";

export interface Toast {
  id: number;
  kind: "ok" | "info" | "warn" | "error";
  text: string;
  action?: { label: string; run: () => void };
  ttl?: number;
}

export interface DialogButton {
  id: string;
  label: string;
  kind?: "primary" | "danger" | "ghost" | "subtle";
  hotkey?: string;
}
export interface DialogSpec {
  title: string;
  body?: string | string[];
  icon?: "warn" | "info" | "error" | "question";
  buttons: DialogButton[];
  detail?: string;
}

interface AppStore {
  engine: EngineStatus;
  system: SystemInfo | null;
  settings: AppSettings;
  settingsLoaded: boolean;
  route: Route;
  overlay: null | "settings" | "help" | "cookies" | "setlist";
  settingsTab: SettingsTab;
  jobsOpen: boolean;
  toasts: Toast[];
  dialog: (DialogSpec & { resolve: (id: string) => void }) | null;
  /** open the storage screen with these projects selected (and this cleanup level) */
  storageFocus: { ids: string[]; level: "unused" | "stems" | "video" | "audio" | null } | null;
}

export const useApp = create<AppStore>(() => ({
  engine: { state: "starting", system: null, restarts: 0, projectsRoot: null },
  system: null,
  settings: DEFAULT_SETTINGS,
  settingsLoaded: false,
  route: { name: "home" },
  overlay: null,
  settingsTab: "general",
  jobsOpen: false,
  toasts: [],
  dialog: null,
  storageFocus: null,
}));

let settingsSeq = 0;
/** false = refused; what was stored before is shown again. */
export async function updateSettings(patch: Partial<AppSettings>): Promise<boolean> {
  const seq = ++settingsSeq;
  useApp.setState((s) => ({ settings: { ...s.settings, ...patch } }));
  let ok = true;
  let saved: AppSettings;
  try {
    saved = await window.cliper.setSettings(patch);
  } catch {
    ok = false;
    saved = await window.cliper.getSettings();
    toast("이 설정은 저장할 수 없어요.", { kind: "error" });
  }
  // an older answer must not undo what was typed since
  if (seq === settingsSeq) useApp.setState({ settings: saved });
  return ok;
}

let toastId = 0;
export function toast(text: string, opts: Partial<Omit<Toast, "id" | "text">> = {}) {
  const t: Toast = { id: ++toastId, kind: opts.kind ?? "info", text, action: opts.action, ttl: opts.ttl ?? (opts.action ? 8000 : 4000) };
  // identical text replaces the previous toast instead of stacking
  useApp.setState((s) => ({ toasts: [...s.toasts.filter((x) => x.text !== text).slice(-2), t] }));
  setTimeout(() => dismissToast(t.id), t.ttl);
}
export function dismissToast(id: number) {
  useApp.setState((s) => ({ toasts: s.toasts.filter((t) => t.id !== id) }));
}

export function ask(spec: DialogSpec): Promise<string> {
  // a dialog already open is answered "cancel" first, so its caller never hangs (L9)
  const open = useApp.getState().dialog;
  if (open) open.resolve("cancel");
  return new Promise((resolve) => {
    useApp.setState({
      dialog: {
        ...spec,
        resolve: (id) => {
          useApp.setState({ dialog: null });
          resolve(id);
        },
      },
    });
  });
}

export function go(route: Route) {
  useApp.setState({ route });
}

export function setMode(mode: WorkspaceMode) {
  const r = useApp.getState().route;
  if (r.name === "workspace") useApp.setState({ route: { ...r, mode } });
}

export function openSettings(tab: SettingsTab = "general") {
  useApp.setState({ overlay: "settings", settingsTab: tab });
}

export function applyTheme(theme: AppSettings["theme"]) {
  const dark = theme === "dark" || (theme === "system" && window.matchMedia("(prefers-color-scheme: dark)").matches);
  document.documentElement.dataset.theme = dark ? "dark" : "light";
}
