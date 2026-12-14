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
