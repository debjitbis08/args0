import { test } from "node:test";
import assert from "node:assert/strict";
import {
  API_TOKEN_STORAGE_KEY,
  buildAuthHeaders,
  buildWsAuthMessage,
  captureApiTokenFromUrl,
  getApiToken,
  isDeviceRevocationClose,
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

test("WebSocket shutdown closes preserve credentials; explicit revocation does not", () => {
  assert.equal(isDeviceRevocationClose(1008, "device revoked"), true);
  assert.equal(isDeviceRevocationClose(1008, "server shutting down"), false);
  assert.equal(isDeviceRevocationClose(1001, "device revoked"), false);
  assert.equal(isDeviceRevocationClose(1006, ""), false);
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

test("scopeApiPath prefixes project routes and leaves daemon routes alone", async () => {
  const { scopeApiPath, setActiveProjectId } = await import("../src/utils/apiAuth.ts");
  const origWindow = (globalThis as any).window;
  const { localStorage } = installMockStorage();
  try {
    (globalThis as any).window = { localStorage, location: { search: "", hash: "" } };
    setActiveProjectId(null);
    assert.equal(scopeApiPath("/api/conversations"), "/api/conversations");
    setActiveProjectId("alpha-0123456789ab");
    assert.equal(
      scopeApiPath("/api/conversations"),
      "/api/p/alpha-0123456789ab/conversations"
    );
    assert.equal(
      scopeApiPath("/api/project/profile"),
      "/api/p/alpha-0123456789ab/project/profile"
    );
    for (const p of [
      "/api/health",
      "/api/auth/status",
      "/api/pair/exchange",
      "/api/projects",
      "/api/projects/browse",
      "/api/projects/x",
      "/api/devices/dev_1",
      "/api/ws-ticket",
      "/api/p/beta-0123456789ab/files",
      "/assets/app.js",
    ]) {
      assert.equal(scopeApiPath(p), p, p);
    }
  } finally {
    (globalThis as any).window = origWindow;
  }
});

test("capturePairCodeFromUrl stashes #pair= for the unlock screen and strips it", async () => {
  const { capturePairCodeFromUrl, takePendingPairCode } = await import(
    "../src/utils/apiAuth.ts"
  );
  const origWindow = (globalThis as any).window;
  const { localStorage } = installMockStorage();
  const replaced: string[] = [];
  try {
    (globalThis as any).window = {
      localStorage,
      location: { pathname: "/", search: "?x=1", hash: "#pair=ABCD-EFGH&tab=stream" },
      history: {
        replaceState: (_s: unknown, _t: string, url: string) => replaced.push(url),
      },
    };
    assert.equal(capturePairCodeFromUrl(), "ABCD-EFGH");
    assert.deepEqual(replaced, ["/?x=1#tab=stream"]);
    assert.equal(takePendingPairCode(), "ABCD-EFGH");
    assert.equal(takePendingPairCode(), null);
  } finally {
    (globalThis as any).window = origWindow;
  }
});

test("project selection survives reload even when the page was opened with ?project=", async () => {
  const origWindow = (globalThis as any).window;
  const { store, localStorage } = installMockStorage();
  const location = { pathname: "/", search: "?project=alpha&x=1", hash: "#tab=stream" };
  (globalThis as any).window = {
    localStorage,
    location,
    history: {
      replaceState: (_s: unknown, _t: string, url: string) => {
        const u = new URL(url, "http://h");
        location.pathname = u.pathname;
        location.search = u.search;
        location.hash = u.hash;
      },
    },
  };
  // Each "page load" gets a fresh module instance, like a browser reload.
  let loads = 0;
  const load = () => import(`../src/utils/apiAuth.ts?reload=${++loads}`);
  try {
    const first = await load();
    assert.equal(first.getActiveProjectId(), "alpha");
    assert.equal(location.pathname, "/p/alpha", "?project= upgrades to /p/<id>");
    assert.equal(location.search, "?x=1", "one-shot ?project= is stripped");
    assert.equal(location.hash, "#tab=stream");
    first.setActiveProjectId("beta");
    assert.equal(location.pathname, "/p/beta");
    const second = await load();
    assert.equal(second.getActiveProjectId(), "beta");

    // Switching before the query was ever read must also win after reload.
    location.pathname = "/";
    location.search = "?project=alpha";
    const third = await load();
    third.setActiveProjectId("gamma");
    assert.equal(location.pathname, "/p/gamma");
    assert.equal(location.search, "");
    const fourth = await load();
    assert.equal(fourth.getActiveProjectId(), "gamma");
    assert.equal(store.get("args0.active_project"), "gamma");

    // A tab pinned to /p/alpha stays on alpha on reload even after another tab writes beta to localStorage.
    store.set("args0.active_project", "beta");
    location.pathname = "/p/alpha";
    location.search = "";
    const fifth = await load();
    assert.equal(fifth.getActiveProjectId(), "alpha");
    assert.equal(location.pathname, "/p/alpha");

    // Clearing the active project returns /p/<id> back to /.
    fifth.setActiveProjectId(null);
    assert.equal(location.pathname, "/");
    assert.equal(store.get("args0.active_project"), undefined);
  } finally {
    (globalThis as any).window = origWindow;
  }
});
