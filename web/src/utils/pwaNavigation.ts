/**
 * Workbox `navigateFallbackDenylist` expressions shared between the Vite PWA build and
 * unit tests. Keep aligned with `args0_server::http_security::is_preview_path` and the
 * server's `/api` + `/ws` routes so the service worker never intercepts preview, API, or
 * WebSocket navigations (including query strings and repeated leading slashes).
 */
export const NAVIGATE_FALLBACK_DENYLIST: RegExp[] = [
  /^\/+preview(?:\/|\?|$)/i,
  /^\/+api(?:\/|\?|$)/,
  /^\/+ws(?:\/|\?|$)/,
];

/** Returns true when Workbox's `NavigationRoute` (`url.pathname + url.search`) skips SPA fallback. */
export function isNavigateFallbackDenylisted(pathnameAndSearch: string): boolean {
  return NAVIGATE_FALLBACK_DENYLIST.some((pattern) => pattern.test(pathnameAndSearch));
}
