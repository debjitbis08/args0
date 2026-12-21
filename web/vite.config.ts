import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { defineConfig, type Plugin } from "vite";
import solid from "vite-plugin-solid";
import { VitePWA } from "vite-plugin-pwa";
import {
  extractIconifyCssImports,
  inlineIconifyComponent,
  isIconifySolidComponentId,
} from "./src/utils/inlineIconify";
import { NAVIGATE_FALLBACK_DENYLIST } from "./src/utils/pwaNavigation";

function inlineIconifySolid(): Plugin {
  return {
    name: "inline-iconify-solid",
    enforce: "pre",
    config() {
      return { optimizeDeps: { exclude: ["@iconify-solid/mdi"] } };
    },
    transform(code, id) {
      if (!isIconifySolidComponentId(id) || !code.includes("@iconify/css-solid")) {
        return null;
      }
      const cleanId = id.split("?", 1)[0];
      const cssByImport = new Map<string, string>();
      for (const specifier of extractIconifyCssImports(code)) {
        const cssPath = resolve(dirname(cleanId), specifier);
        this.addWatchFile(cssPath);
        cssByImport.set(specifier, readFileSync(cssPath, "utf8"));
      }
      return {
        code: inlineIconifyComponent(code, cssByImport, cleanId),
        map: null,
      };
    },
  };
}

export default defineConfig({
  plugins: [
    inlineIconifySolid(),
    solid(),
    VitePWA({
      registerType: "autoUpdate",
      includeAssets: ["favicon.svg"],
      manifest: {
        name: "args[0] Workbench",
        short_name: "args[0]",
        description: "Speed-first ACP multi-agent research workbench",
        theme_color: "#181825",
        background_color: "#1e1e2e",
        display: "standalone",
        start_url: "/",
        icons: [
          {
            src: "/favicon.svg",
            sizes: "any",
            type: "image/svg+xml",
            purpose: "any",
          },
        ],
      },
      workbox: {
        globIgnores: ["**/codemirror-*.js", "**/KaTeX_*.ttf", "**/KaTeX_*.woff"],
        // Never answer these navigations with the cached app shell: previews belong to the
        // separate preview origin (SEC-7) and API/WS paths must reach the server.
        navigateFallbackDenylist: NAVIGATE_FALLBACK_DENYLIST,
      },
    }),
  ],
  build: {
    rollupOptions: {
      input: {
        main: resolve(__dirname, "index.html"),
        uiKit: resolve(__dirname, "ui-kit.html"),
      },
      output: {
        manualChunks(id) {
          if (
            id.includes("node_modules/@codemirror/") ||
            id.includes("node_modules/@lezer/") ||
            id.includes("node_modules/style-mod") ||
            id.includes("node_modules/w3c-keyname") ||
            id.includes("node_modules/crelt")
          ) {
            return "codemirror";
          }
          if (id.includes("node_modules/katex/")) {
            return "katex";
          }
        },
      },
    },
  },
  server: {
    port: 5173,
    proxy: {
      "/api": {
        target: "http://127.0.0.1:7420",
        ws: true,
      },
      "/ws": {
        target: "ws://127.0.0.1:7420",
        ws: true,
      },
    },
  },
});
