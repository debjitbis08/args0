import { test } from "node:test";
import assert from "node:assert/strict";
import {
  API_TOKEN_STORAGE_KEY,
  buildAuthHeaders,
  buildWsAuthMessage,
  captureApiTokenFromUrl,
  getApiToken,
  onApiTokenChange,
  setApiToken,
} from "../src/utils/apiAuth.ts";
import { fetchChecksReadiness } from "../src/utils/checksReadiness.ts";

function installMockStorage() {
  const store = new Map<string, string>();
  const localStorage = {
    getItem: (k: string) => store.get(k) ?? null,
    setItem: (k: string, v: string) => {
      store.set(k, v);
    },
    removeItem: (k: string) => {
      store.delete(k);
    },
  };
  return { store, localStorage };
}

test("buildAuthHeaders attaches Bearer token only when configured and preserves existing headers", () => {
  const headers = buildAuthHeaders({ "Content-Type": "application/json" }, "tok-123");
  assert.equal(headers.get("Authorization"), "Bearer tok-123");
  assert.equal(headers.get("Content-Type"), "application/json");

  const explicit = buildAuthHeaders({ Authorization: "Bearer custom" }, "tok-123");
  assert.equal(explicit.get("Authorization"), "Bearer custom");

  const empty = buildAuthHeaders({ "Content-Type": "application/json" }, null);
  assert.equal(empty.has("Authorization"), false);
});

test("captureApiTokenFromUrl stores token from query/hash and strips it via replaceState", () => {
  const origWindow = (globalThis as any).window;
  const { store, localStorage } = installMockStorage();
  const replaced: string[] = [];
  try {
    (globalThis as any).window = {
      localStorage,
      location: {
        pathname: "/",
        search: "?foo=1&token=url-secret",
        hash: "",
      },
      history: {
        replaceState: (_s: unknown, _t: string, url: string) => {
          replaced.push(url);
        },
      },
    };
    assert.equal(captureApiTokenFromUrl(), "url-secret");
    assert.equal(store.get(API_TOKEN_STORAGE_KEY), "url-secret");
    assert.equal(getApiToken(), "url-secret");
    assert.deepEqual(replaced, ["/?foo=1"]);

    setApiToken(null);
    assert.equal(getApiToken(), null);

    (globalThis as any).window.location = {
      pathname: "/review",
      search: "",
      hash: "#token=hash-secret",
    };
    assert.equal(captureApiTokenFromUrl(), "hash-secret");
    assert.equal(getApiToken(), "hash-secret");
    assert.deepEqual(replaced, ["/?foo=1", "/review"]);
  } finally {
    (globalThis as any).window = origWindow;
  }
});

test("fetchChecksReadiness sends Authorization header and fails closed on 401", async () => {
  const origWindow = (globalThis as any).window;
  const origFetch = globalThis.fetch;
  const { localStorage } = installMockStorage();
  localStorage.setItem(API_TOKEN_STORAGE_KEY, "check-secret");

  const calls: { url: string; auth: string | null }[] = [];
  try {
    (globalThis as any).window = { localStorage };
    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const h = new Headers(init?.headers);
      calls.push({ url: String(input), auth: h.get("Authorization") });
      if (h.get("Authorization") === "Bearer check-secret") {
        return new Response("unauthorized", { status: 401 });
      }
      return new Response("unexpected", { status: 500 });
    }) as typeof fetch;

    const readiness = await fetchChecksReadiness("thread-m7");
    assert.deepEqual(calls, [
      { url: "/api/worktrees/thread-m7/checks", auth: "Bearer check-secret" },
    ]);
    assert.equal(readiness.kind, "unavailable");
  } finally {
    (globalThis as any).window = origWindow;
    globalThis.fetch = origFetch;
  }
});

test("buildWsAuthMessage uses explicit or stored token and normalizes empty values", () => {
  const origWindow = (globalThis as any).window;
  const { localStorage } = installMockStorage();
  localStorage.setItem(API_TOKEN_STORAGE_KEY, "  ws-secret \n");
  try {
    (globalThis as any).window = { localStorage };
    assert.equal(
      buildWsAuthMessage(),
      JSON.stringify({ type: "authenticate", token: "ws-secret" })
    );
    assert.equal(
      buildWsAuthMessage("  override-secret "),
      JSON.stringify({ type: "authenticate", token: "override-secret" })
    );
    assert.equal(
      buildWsAuthMessage(null),
      JSON.stringify({ type: "authenticate", token: null })
    );
    assert.equal(
      buildWsAuthMessage("   "),
      JSON.stringify({ type: "authenticate", token: null })
    );
  } finally {
    (globalThis as any).window = origWindow;
  }
});

test("onApiTokenChange notifies subscribers on setApiToken and stops after unsubscribe", () => {
  const origWindow = (globalThis as any).window;
  const { localStorage } = installMockStorage();
  const seen: Array<string | null> = [];
  const unsubscribe = onApiTokenChange((tok) => seen.push(tok));
  try {
    (globalThis as any).window = { localStorage };
    setApiToken("  tok-a  ");
    setApiToken("   ");
    unsubscribe();
    setApiToken("tok-b");
    assert.deepEqual(seen, ["tok-a", null]);
  } finally {
    unsubscribe();
    (globalThis as any).window = origWindow;
  }
});
