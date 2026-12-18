export const API_TOKEN_STORAGE_KEY = "args0.api_token";

type TokenListener = (token: string | null) => void;
const tokenListeners = new Set<TokenListener>();

export function onApiTokenChange(fn: TokenListener): () => void {
  tokenListeners.add(fn);
  return () => {
    tokenListeners.delete(fn);
  };
}

function getStorage(): Storage | null {
  try {
    if (typeof window !== "undefined" && window.localStorage) {
      return window.localStorage;
    }
  } catch {
    // Ignore storage access restrictions (e.g. private browsing / sandboxed frames).
  }
  return null;
}

export function getApiToken(): string | null {
  const storage = getStorage();
  if (!storage) return null;
  try {
    const raw = storage.getItem(API_TOKEN_STORAGE_KEY);
    const trimmed = raw?.trim();
    return trimmed ? trimmed : null;
  } catch {
    return null;
  }
}

export function setApiToken(token: string | null): void {
  const trimmed = token?.trim() || null;
  const storage = getStorage();
  if (storage) {
    try {
      if (trimmed) {
        storage.setItem(API_TOKEN_STORAGE_KEY, trimmed);
      } else {
        storage.removeItem(API_TOKEN_STORAGE_KEY);
      }
    } catch {
      // Ignore storage quota/access errors.
    }
  }
  for (const fn of tokenListeners) {
    try {
      fn(trimmed);
    } catch {
      // Ignore listener errors.
    }
  }
}

function stripTokenFromHash(rawHash: string): {
  token: string | null;
  nextHash: string;
} {
  if (!rawHash || rawHash === "#") {
    return { token: null, nextHash: rawHash };
  }
  const body = rawHash.startsWith("#") ? rawHash.slice(1) : rawHash;
  const qIdx = body.indexOf("?");
  if (qIdx >= 0) {
    const prefix = body.slice(0, qIdx);
    const params = new URLSearchParams(body.slice(qIdx + 1));
    const tok = params.get("token")?.trim() || null;
    if (!tok) return { token: null, nextHash: rawHash };
    params.delete("token");
    const rest = params.toString();
    return { token: tok, nextHash: `#${prefix}${rest ? `?${rest}` : ""}` };
  }
  if (body.includes("=")) {
    const params = new URLSearchParams(body);
    const tok = params.get("token")?.trim() || null;
    if (!tok) return { token: null, nextHash: rawHash };
    params.delete("token");
    const rest = params.toString();
    return { token: tok, nextHash: rest ? `#${rest}` : "" };
  }
  return { token: null, nextHash: rawHash };
}

/** Captures `?token=...` or `#token=...` on startup, stores it, and strips it from the URL. */
export function captureApiTokenFromUrl(): string | null {
  if (typeof window === "undefined" || !window.location) return null;
  const searchParams = new URLSearchParams(window.location.search || "");
  const searchToken = searchParams.get("token")?.trim() || null;
  if (searchToken) {
    searchParams.delete("token");
  }
  const { token: hashToken, nextHash } = stripTokenFromHash(
    window.location.hash || ""
  );
  const captured = searchToken || hashToken;
  if (!captured) return null;

  setApiToken(captured);
  if (typeof window.history?.replaceState === "function") {
    const nextSearch = searchParams.toString();
    const nextUrl = `${window.location.pathname}${
      nextSearch ? `?${nextSearch}` : ""
    }${nextHash}`;
    window.history.replaceState(null, "", nextUrl);
  }
  return captured;
}

export function buildAuthHeaders(
  headers?: HeadersInit,
  tokenOverride?: string | null
): Headers {
  const merged = new Headers(headers);
  const token = (
    tokenOverride !== undefined ? tokenOverride : getApiToken()
  )?.trim();
  if (token && !merged.has("Authorization")) {
    merged.set("Authorization", `Bearer ${token}`);
  }
  return merged;
}

export function authorizedFetch(
  input: RequestInfo | URL,
  init?: RequestInit
): Promise<Response> {
  return fetch(input, {
    ...init,
    headers: buildAuthHeaders(init?.headers),
  });
}

export function buildWsAuthMessage(token?: string | null): string {
  const resolved = (token !== undefined ? token : getApiToken())?.trim() || null;
  return JSON.stringify({ type: "authenticate", token: resolved });
}

/** Whether a WebSocket close explicitly revoked this device's credential. */
export function isDeviceRevocationClose(code: number, reason: string): boolean {
  return code === 1008 && reason === "device revoked";
}

// ---------------------------------------------------------------------------
// Multi-project daemon + remote access (pairing, WS tickets, project scoping)
// ---------------------------------------------------------------------------

export const ACTIVE_PROJECT_STORAGE_KEY = "args0.active_project";
const PENDING_PAIR_CODE_KEY = "args0.pending_pair_code";

/** Daemon-level endpoints that are never project-prefixed. */
const DAEMON_API_PREFIXES = [
  "/api/health",
  "/api/auth/",
  "/api/pair/",
  "/api/projects",
  "/api/devices",
  "/api/ws-ticket",
  "/api/p/",
];

function readStorage(key: string): string | null {
  const storage = getStorage();
  try {
    return storage?.getItem(key)?.trim() || null;
  } catch {
    return null;
  }
}

function writeStorage(key: string, value: string | null): void {
  const storage = getStorage();
  try {
    if (!storage) return;
    if (value) storage.setItem(key, value);
    else storage.removeItem(key);
  } catch {
    // Ignore storage quota/access errors.
  }
}

let activeProjectId: string | null | undefined;

/** Parses `/p/<id>` (or `/p/<id>/...`) from a URL pathname. */
export function parseProjectPath(pathname: string): string | null {
  const match = /^\/p\/([^/?#]+)(?:\/|$)/.exec(pathname || "");
  if (!match) return null;
  try {
    const id = decodeURIComponent(match[1]).trim();
    return id || null;
  } catch {
    return null;
  }
}

/** Updates the browser URL path to `/p/<id>` (or `/` when cleared) without reloading. */
function syncProjectUrl(id: string | null, searchOverride?: string): void {
  if (typeof window === "undefined" || !window.location) return;
  if (typeof window.history?.replaceState !== "function") return;
  const pathname = window.location.pathname || "/";
  const nextPath = id
    ? `/p/${encodeURIComponent(id)}`
    : parseProjectPath(pathname)
      ? "/"
      : pathname;
  const search = searchOverride !== undefined ? searchOverride : window.location.search || "";
  const hash = window.location.hash || "";
  const nextUrl = `${nextPath}${search}${hash}`;
  const currentUrl = `${pathname}${window.location.search || ""}${hash}`;
  if (nextUrl !== currentUrl) {
    window.history.replaceState(null, "", nextUrl);
  }
}

/**
 * Consumes a one-shot `?project=<id>` selection, stripping it from the query string.
 */
function consumeProjectQuery(): string | null {
  if (typeof window === "undefined" || !window.location) return null;
  const params = new URLSearchParams(window.location.search || "");
  if (!params.has("project")) return null;
  const id = params.get("project")?.trim() || null;
  params.delete("project");
  const rest = params.toString();
  const nextSearch = rest ? `?${rest}` : "";
  if (id) {
    writeStorage(ACTIVE_PROJECT_STORAGE_KEY, id);
    syncProjectUrl(id, nextSearch);
  } else if (typeof window.history?.replaceState === "function") {
    window.history.replaceState(
      null,
      "",
      `${window.location.pathname || "/"}${nextSearch}${window.location.hash || ""}`
    );
  }
  return id;
}

/** Active project (`/p/<id>` path, else one-shot `?project=`, else `localStorage`). */
export function getActiveProjectId(): string | null {
  if (activeProjectId !== undefined) return activeProjectId;
  const fromPath =
    typeof window !== "undefined" && window.location
      ? parseProjectPath(window.location.pathname || "")
      : null;
  if (fromPath) {
    // Strip any redundant `?project=` query without overriding the path.
    if (typeof window !== "undefined" && window.location?.search) {
      const params = new URLSearchParams(window.location.search);
      if (params.has("project")) {
        params.delete("project");
        const rest = params.toString();
        syncProjectUrl(fromPath, rest ? `?${rest}` : "");
      }
    }
    activeProjectId = fromPath;
    writeStorage(ACTIVE_PROJECT_STORAGE_KEY, fromPath);
    return activeProjectId;
  }
  const fromQuery = consumeProjectQuery();
  if (fromQuery) {
    activeProjectId = fromQuery;
    return activeProjectId;
  }
  const fromStorage = readStorage(ACTIVE_PROJECT_STORAGE_KEY);
  activeProjectId = fromStorage;
  if (fromStorage) {
    syncProjectUrl(fromStorage);
  }
  return activeProjectId;
}

export function setActiveProjectId(id: string | null): void {
  // Drop any pending `?project=` so it can't win over this choice after a reload.
  let searchOverride: string | undefined;
  if (typeof window !== "undefined" && window.location?.search) {
    const params = new URLSearchParams(window.location.search);
    if (params.has("project")) {
      params.delete("project");
      const rest = params.toString();
      searchOverride = rest ? `?${rest}` : "";
    }
  }
  activeProjectId = id?.trim() || null;
  writeStorage(ACTIVE_PROJECT_STORAGE_KEY, activeProjectId);
  syncProjectUrl(activeProjectId, searchOverride);
}

/** Rewrites a same-origin `/api/...` path to `/api/p/{project}/...` for project routes. */
export function scopeApiPath(path: string): string {
  const project = getActiveProjectId();
  if (!project || !path.startsWith("/api/")) return path;
  if (DAEMON_API_PREFIXES.some((p) => path === p || path.startsWith(p))) {
    return path;
  }
  return `/api/p/${encodeURIComponent(project)}/${path.slice("/api/".length)}`;
}

type UnauthorizedListener = () => void;
const unauthorizedListeners = new Set<UnauthorizedListener>();

export function onUnauthorized(fn: UnauthorizedListener): () => void {
  unauthorizedListeners.add(fn);
  return () => {
    unauthorizedListeners.delete(fn);
  };
}

function notifyUnauthorized(): void {
  for (const fn of unauthorizedListeners) {
    try {
      fn();
    } catch {
      // Ignore listener errors.
    }
  }
}

let interceptorInstalled = false;

/**
 * Wraps `window.fetch` so every same-origin `/api/...` call is scoped to the active project,
 * carries the stored bearer token, and reports `401` to auth-lock listeners.
 */
export function installApiFetchInterceptor(): void {
  if (interceptorInstalled || typeof window === "undefined" || !window.fetch) {
    return;
  }
  interceptorInstalled = true;
  const original = window.fetch.bind(window);
  window.fetch = async (input: RequestInfo | URL, init?: RequestInit) => {
    let url: URL | null = null;
    try {
      const raw =
        typeof input === "string"
          ? input
          : input instanceof URL
            ? input.href
            : input.url;
      url = new URL(raw, window.location.href);
    } catch {
      url = null;
    }
    if (!url || url.origin !== window.location.origin || !url.pathname.startsWith("/api/")) {
      return original(input, init);
    }
    const scoped = scopeApiPath(url.pathname);
    const target = `${scoped}${url.search}`;
    const baseHeaders =
      init?.headers ?? (input instanceof Request ? input.headers : undefined);
    const headers = buildAuthHeaders(baseHeaders);
    const nextInput: RequestInfo | URL =
      input instanceof Request ? new Request(target, input) : target;
    const resp = await original(nextInput, { ...init, headers });
    if (resp.status === 401 && !url.pathname.startsWith("/api/pair/")) {
      notifyUnauthorized();
    }
    return resp;
  };
}

export interface AuthStatus {
  auth_required: boolean;
  authenticated: boolean;
  principal?: { kind: string; id?: string; name?: string } | null;
  default_project_id?: string | null;
}

export async function fetchAuthStatus(): Promise<AuthStatus | null> {
  try {
    const resp = await fetch("/api/auth/status");
    if (!resp.ok) return null;
    return (await resp.json()) as AuthStatus;
  } catch {
    return null;
  }
}

/** Captures `#pair=<code>` (kept for the unlock screen) and strips it from the URL. */
export function capturePairCodeFromUrl(): string | null {
  if (typeof window === "undefined" || !window.location) return null;
  const hash = window.location.hash || "";
  const body = hash.startsWith("#") ? hash.slice(1) : hash;
  if (!body.includes("pair=")) return null;
  const params = new URLSearchParams(body);
  const code = params.get("pair")?.trim() || null;
  if (!code) return null;
  params.delete("pair");
  writeStorage(PENDING_PAIR_CODE_KEY, code);
  if (typeof window.history?.replaceState === "function") {
    const rest = params.toString();
    window.history.replaceState(
      null,
      "",
      `${window.location.pathname}${window.location.search}${rest ? `#${rest}` : ""}`
    );
  }
  return code;
}

export function takePendingPairCode(): string | null {
  const code = readStorage(PENDING_PAIR_CODE_KEY);
  writeStorage(PENDING_PAIR_CODE_KEY, null);
  return code;
}

/** Exchanges a pairing code for a device token and stores it. */
export async function exchangePairingCode(
  code: string,
  deviceName: string
): Promise<void> {
  const resp = await fetch("/api/pair/exchange", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ code, device_name: deviceName }),
  });
  if (resp.status === 429) {
    throw new Error("Too many attempts. Wait a minute and try again.");
  }
  if (!resp.ok) {
    throw new Error("Invalid or expired pairing code.");
  }
  const data = (await resp.json()) as { token: string };
  setApiToken(data.token);
}

/**
 * WebSocket URL for the active project. With a stored token, a short-lived single-use
 * ticket is minted first so long-lived tokens never appear in URLs.
 */
export async function buildWorkbenchSocketUrl(): Promise<string> {
  const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
  const project = getActiveProjectId();
  const path = project ? `/api/p/${encodeURIComponent(project)}/ws` : "/ws";
  let query = "";
  if (getApiToken()) {
    try {
      const resp = await fetch("/api/ws-ticket", { method: "POST" });
      if (resp.ok) {
        const data = (await resp.json()) as { ticket?: string };
        if (data.ticket) query = `?ticket=${encodeURIComponent(data.ticket)}`;
      }
    } catch {
      // Fall back to an unauthenticated socket (local loopback mode).
    }
  }
  return `${proto}//${window.location.host}${path}${query}`;
}
