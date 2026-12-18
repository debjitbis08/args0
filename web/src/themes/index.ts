import { createMemo, createSignal } from "solid-js";
import { BUILTIN_THEMES } from "./presets";
import type { ThemeDefinition, UiStyle } from "./types";

export type {
  ThemeDefinition,
  ThemeMode,
  ThemePalette,
  UiStyle,
} from "./types";
export { BUILTIN_THEMES } from "./presets";

export const THEME_STORAGE_KEY = "args0.theme";
export const DEFAULT_THEME_ID = "catppuccin-mocha";
export const UI_STYLE_STORAGE_KEY = "args0.uiStyle";
export const DEFAULT_UI_STYLE: UiStyle = "flat";

const [registeredThemes, setRegisteredThemes] =
  createSignal<ThemeDefinition[]>(BUILTIN_THEMES);
const [activeThemeIdSignal, setActiveThemeIdSignal] =
  createSignal<string>(DEFAULT_THEME_ID);
const [activeUiStyleSignal, setActiveUiStyleSignal] =
  createSignal<UiStyle>(DEFAULT_UI_STYLE);

export const activeThemeId = activeThemeIdSignal;
export const activeUiStyle = activeUiStyleSignal;

export const activeTheme = createMemo<ThemeDefinition>(() => {
  const list = registeredThemes();
  const id = activeThemeIdSignal();
  return (
    list.find((t) => t.id === id) ??
    list.find((t) => t.id === DEFAULT_THEME_ID) ??
    list[0]
  );
});

export function listThemes(): ThemeDefinition[] {
  return registeredThemes();
}

export function getThemeById(id: string): ThemeDefinition | undefined {
  return registeredThemes().find((t) => t.id === id);
}

/**
 * Registers or updates a theme in the extensible registry. If the registered theme
 * matches the currently active theme ID, it re-applies its CSS variables immediately.
 */
export function registerTheme(theme: ThemeDefinition): void {
  setRegisteredThemes((prev) => {
    const idx = prev.findIndex((t) => t.id === theme.id);
    if (idx >= 0) {
      return prev.map((t, i) => (i === idx ? theme : t));
    }
    return [...prev, theme];
  });
  if (activeThemeIdSignal() === theme.id) {
    applyTheme(theme);
  }
}

export function applyTheme(theme: ThemeDefinition): void {
  if (typeof document === "undefined") return;
  const root = document.documentElement;
  const p = theme.palette;

  root.dataset.theme = theme.id;
  root.dataset.themeMode = theme.mode;
  root.style.colorScheme = theme.mode;

  const vars: Record<string, string> = {
    "--bg": p.bg,
    "--surface": p.surface,
    "--surface-alt": p.surfaceAlt,
    "--border": p.border,
    "--text": p.text,
    "--muted": p.muted,
    "--accent": p.accent,
    "--on-accent": p.onAccent,
    "--ok": p.ok,
    "--warn": p.warn,
    "--danger": p.danger,
    "--purple": p.purple,
    "--syn-keyword": p.synKeyword,
    "--syn-variable": p.synVariable,
    "--syn-function": p.synFunction,
    "--syn-string": p.synString,
    "--syn-number": p.synNumber,
    "--syn-type": p.synType,
    "--syn-operator": p.synOperator,
    "--syn-bracket": p.synBracket,
    "--syn-comment": p.synComment,
    "--cm-selection":
      p.selection ?? `color-mix(in srgb, ${p.accent} 24%, transparent)`,
    "--cm-cursor": p.cursor ?? p.accent,
    "--cm-active-line":
      p.activeLine ?? `color-mix(in srgb, ${p.accent} 8%, transparent)`,
  };

  for (const [k, v] of Object.entries(vars)) {
    root.style.setProperty(k, v);
  }

  const meta = document.querySelector('meta[name="theme-color"]');
  if (meta) {
    meta.setAttribute("content", p.surface);
  }
}

export function setTheme(id: string): ThemeDefinition {
  const target =
    getThemeById(id) ??
    getThemeById(DEFAULT_THEME_ID) ??
    registeredThemes()[0];
  setActiveThemeIdSignal(target.id);
  try {
    if (typeof localStorage !== "undefined") {
      localStorage.setItem(THEME_STORAGE_KEY, target.id);
    }
  } catch {
    // ignore storage errors
  }
  applyTheme(target);
  return target;
}

export function initTheme(): ThemeDefinition {
  let savedId: string | null = null;
  try {
    if (typeof localStorage !== "undefined") {
      savedId = localStorage.getItem(THEME_STORAGE_KEY);
    }
  } catch {
    savedId = null;
  }
  const resolved =
    (savedId ? getThemeById(savedId) : undefined) ??
    getThemeById(DEFAULT_THEME_ID) ??
    registeredThemes()[0];
  setActiveThemeIdSignal(resolved.id);
  applyTheme(resolved);
  initUiStyle();
  return resolved;
}

export function normalizeUiStyle(raw: string | null | undefined): UiStyle {
  return raw === "tactile" ? "tactile" : "flat";
}

export function applyUiStyle(style: UiStyle): void {
  if (typeof document === "undefined") return;
  document.documentElement.dataset.uiStyle = style;
}

export function setUiStyle(style: UiStyle): UiStyle {
  const normalized = normalizeUiStyle(style);
  setActiveUiStyleSignal(normalized);
  try {
    if (typeof localStorage !== "undefined") {
      localStorage.setItem(UI_STYLE_STORAGE_KEY, normalized);
    }
  } catch {
    // ignore storage errors
  }
  applyUiStyle(normalized);
  return normalized;
}

export function toggleUiStyle(): UiStyle {
  return setUiStyle(activeUiStyleSignal() === "tactile" ? "flat" : "tactile");
}

export function initUiStyle(): UiStyle {
  let saved: string | null = null;
  try {
    if (typeof localStorage !== "undefined") {
      saved = localStorage.getItem(UI_STYLE_STORAGE_KEY);
    }
  } catch {
    saved = null;
  }
  const resolved = normalizeUiStyle(saved);
  setActiveUiStyleSignal(resolved);
  applyUiStyle(resolved);
  return resolved;
}
