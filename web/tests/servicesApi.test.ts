import { test } from "node:test";
import assert from "node:assert/strict";
import { parseServicesJson, safePreviewHref } from "../src/utils/servicesApi.ts";
import { isNavigateFallbackDenylisted } from "../src/utils/pwaNavigation.ts";

const WB = "http://127.0.0.1:7420";

test("opens only server-provided preview URLs on a separate origin", () => {
  const ok = {
    status: "ready" as const,
    preview_url: "http://127.0.0.1:7422/preview/p-0123456789ab/thread-a/web/",
  };
  assert.equal(safePreviewHref(ok, WB), ok.preview_url);
  assert.equal(safePreviewHref({ ...ok, status: "starting" }, WB), null);
  assert.equal(safePreviewHref({ ...ok, preview_url: null }, WB), null);
  assert.equal(safePreviewHref(null, WB), null);
  // Never on the workbench origin.
  assert.equal(
    safePreviewHref({ ...ok, preview_url: `${WB}/preview/p/t/web/` }, WB),
    null
  );
  // No credentials, tokens or non-http schemes.
  for (const bad of [
    "javascript:alert(1)",
    "http://user:pw@127.0.0.1:7422/preview/p/t/web/",
    "http://127.0.0.1:7422/preview/p/t/web/?token=abc",
    "http://127.0.0.1:7422/preview/p/t/web/?%74oken=demo",
    "http://127.0.0.1:7422/preview/p/t/web/#token=demo",
    "http://127.0.0.1:7422/preview/p/t/web/?",
    "http://127.0.0.1:7422/preview/p/t/web/#",
    "http://127.0.0.1:7422/not-preview/",
    "/preview/p/t/web/",
  ]) {
    assert.equal(safePreviewHref({ ...ok, preview_url: bad }, WB), null, bad);
  }
});

test("parses the services config editor JSON", () => {
  const specs = parseServicesJson('[{"name":"web","cmd":"pnpm dev","cwd":"web"}]');
  assert.equal(specs[0].name, "web");
  assert.throws(() => parseServicesJson('{"name":"x"}'));
  assert.throws(() => parseServicesJson('[{"name":"x"}]'));
});

test("Workbox navigateFallbackDenylist excludes preview, api, and ws paths", () => {
  const denylistedTarget = (path: string) => {
    const url = new URL(`${WB}${path}`);
    return isNavigateFallbackDenylisted(`${url.pathname}${url.search}`);
  };
  for (const path of [
    "/preview",
    "/preview/",
    "/preview/p/t/web/",
    "/preview?x=1",
    "/PREVIEW/x",
    "/PREVIEW?x=1",
    "//preview/p/t/web/",
    "///preview",
    "//preview?x=1",
    "/api",
    "/api/health",
    "/api?x=1",
    "//api/health",
    "/ws",
    "/ws?token=1",
    "//ws",
  ]) {
    assert.equal(denylistedTarget(path), true, `expected denylisted: ${path}`);
  }
  for (const path of [
    "/",
    "/?token=1",
    "/previews",
    "/previews/1",
    "/preview-docs",
    "/assets/preview.js",
    "/threads/preview",
    "/apis",
    "/workspace",
  ]) {
    assert.equal(denylistedTarget(path), false, `expected allowed: ${path}`);
  }
});
