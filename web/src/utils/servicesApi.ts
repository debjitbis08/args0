// Centralized, authenticated client for the M8 services control plane.
//
// Security notes (SEC-3 / SEC-7):
// * Every request goes through `authorizedFetch` (bearer token from localStorage); the token is
//   never placed in URLs.
// * Preview links come only from the server-provided `preview_url`, which points at the
//   separate preview origin. The UI never builds preview URLs from `window.location`, so a
//   misconfiguration can't silently serve untrusted apps on the workbench origin.
import type {
  ServiceInstanceView,
  ServiceLogChunk,
  ServicesConfig,
  ServiceSpec,
  WorktreeServicesView,
} from "../types";
import { authorizedFetch } from "./apiAuth";

export type ServiceAction = "start" | "stop" | "restart";

/** Error carrying the HTTP status so callers can prompt for a token on 401. */
export class ServicesApiError extends Error {
  readonly status: number;
  constructor(status: number, message: string) {
    super(message);
    this.status = status;
    this.name = "ServicesApiError";
  }
}

async function request<T>(path: string, init?: RequestInit): Promise<T> {
  const res = await authorizedFetch(path, init);
  if (!res.ok) {
    const text = (await res.text().catch(() => "")) || `HTTP ${res.status}`;
    throw new ServicesApiError(res.status, text);
  }
  return (await res.json()) as T;
}

const seg = (s: string) => encodeURIComponent(s);

export function fetchServicesConfig(): Promise<ServicesConfig> {
  return request<ServicesConfig>("/api/services");
}

export function saveServicesConfig(services: ServiceSpec[]): Promise<ServicesConfig> {
  return request<ServicesConfig>("/api/services", {
    method: "PUT",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ services }),
  });
}

export function fetchWorktreeServices(slug: string): Promise<WorktreeServicesView> {
  return request<WorktreeServicesView>(`/api/worktrees/${seg(slug)}/services`);
}

export function serviceAction(
  slug: string,
  name: string,
  action: ServiceAction
): Promise<ServiceInstanceView> {
  return request<ServiceInstanceView>(
    `/api/worktrees/${seg(slug)}/services/${seg(name)}/${action}`,
    { method: "POST" }
  );
}

export function fetchServiceLogs(
  slug: string,
  name: string,
  opts: { since?: number; limit?: number } = {}
): Promise<ServiceLogChunk> {
  const q = new URLSearchParams();
  if (opts.since !== undefined) q.set("since", String(opts.since));
  if (opts.limit !== undefined) q.set("limit", String(opts.limit));
  const qs = q.toString();
  return request<ServiceLogChunk>(
    `/api/worktrees/${seg(slug)}/services/${seg(name)}/logs${qs ? `?${qs}` : ""}`
  );
}

/**
 * Returns a safe href for "Open Preview": the server-provided `preview_url` only when it has
 * exactly the shape the server generates — an absolute http(s) URL on an origin other than the
 * workbench, no userinfo, a `/preview/...` path, and **no query string or fragment at all**
 * (so no encoded `?%74oken=` or `#token=` credential can ride along). Otherwise `null` (the
 * link is not rendered).
 */
export function safePreviewHref(
  instance: Pick<ServiceInstanceView, "preview_url" | "status"> | null | undefined,
  workbenchOrigin?: string | null
): string | null {
  if (!instance || instance.status !== "ready" || !instance.preview_url) return null;
  let url: URL;
  try {
    url = new URL(instance.preview_url);
  } catch {
    return null;
  }
  if (url.protocol !== "http:" && url.protocol !== "https:") return null;
  if (url.username || url.password) return null;
  // Generated preview roots never carry a query or fragment; reject any (also catches "?"
  // and "#" with empty bodies, which URL reports as "").
  if (url.search || url.hash || /[?#]/.test(instance.preview_url)) return null;
  if (!url.pathname.startsWith("/preview/")) return null;
  if (workbenchOrigin && url.origin === workbenchOrigin) return null;
  return url.toString();
}

/** Parses the config editor's JSON into specs (light client-side shape check; the server validates fully). */
export function parseServicesJson(raw: string): ServiceSpec[] {
  const parsed: unknown = JSON.parse(raw);
  if (!Array.isArray(parsed)) throw new Error("expected a JSON array of services");
  return parsed.map((item, i) => {
    if (!item || typeof item !== "object") throw new Error(`entry ${i} is not an object`);
    const o = item as Record<string, unknown>;
    if (typeof o.name !== "string" || typeof o.cmd !== "string") {
      throw new Error(`entry ${i} needs string "name" and "cmd"`);
    }
    return o as unknown as ServiceSpec;
  });
}
