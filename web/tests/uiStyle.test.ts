import { test } from "node:test";
import assert from "node:assert/strict";
import {
  DEFAULT_UI_STYLE,
  UI_STYLE_STORAGE_KEY,
  activeUiStyle,
  initUiStyle,
  normalizeUiStyle,
  setUiStyle,
  toggleUiStyle,
} from "../src/themes/index.ts";

function installMockDom() {
  const storage = new Map<string, string>();
  const dataset: Record<string, string> = {};
  const prevLocalStorage = (globalThis as Record<string, unknown>).localStorage;
  const prevDocument = (globalThis as Record<string, unknown>).document;

  (globalThis as Record<string, unknown>).localStorage = {
    getItem: (k: string) => storage.get(k) ?? null,
    setItem: (k: string, v: string) => {
      storage.set(k, v);
    },
    removeItem: (k: string) => {
      storage.delete(k);
    },
  };
  (globalThis as Record<string, unknown>).document = {
    documentElement: {
      dataset,
      style: {
        colorScheme: "",
        setProperty: () => {},
      },
    },
    querySelector: () => null,
  };

  return {
    storage,
    dataset,
    restore() {
      (globalThis as Record<string, unknown>).localStorage = prevLocalStorage;
      (globalThis as Record<string, unknown>).document = prevDocument;
    },
  };
}

test("normalizeUiStyle defaults unknown values to flat", () => {
  assert.equal(normalizeUiStyle("tactile"), "tactile");
  assert.equal(normalizeUiStyle("flat"), "flat");
  assert.equal(normalizeUiStyle("bevel"), "flat");
  assert.equal(normalizeUiStyle(""), "flat");
  assert.equal(normalizeUiStyle(null), "flat");
  assert.equal(normalizeUiStyle(undefined), "flat");
});

test("setUiStyle, toggleUiStyle, and initUiStyle sync storage and data-ui-style", () => {
  const env = installMockDom();
  try {
    assert.equal(initUiStyle(), DEFAULT_UI_STYLE);
    assert.equal(env.dataset.uiStyle, "flat");
    assert.equal(activeUiStyle(), "flat");

    assert.equal(setUiStyle("tactile"), "tactile");
    assert.equal(env.dataset.uiStyle, "tactile");
    assert.equal(env.storage.get(UI_STYLE_STORAGE_KEY), "tactile");
    assert.equal(activeUiStyle(), "tactile");

    assert.equal(toggleUiStyle(), "flat");
    assert.equal(env.dataset.uiStyle, "flat");
    assert.equal(env.storage.get(UI_STYLE_STORAGE_KEY), "flat");

    env.storage.set(UI_STYLE_STORAGE_KEY, "tactile");
    assert.equal(initUiStyle(), "tactile");
    assert.equal(env.dataset.uiStyle, "tactile");
  } finally {
    env.restore();
  }
});
