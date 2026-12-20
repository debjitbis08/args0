import { resolve } from "node:path";
import { defineConfig } from "vite";
import solid from "vite-plugin-solid";
import { VitePWA } from "vite-plugin-pwa";
import { NAVIGATE_FALLBACK_DENYLIST } from "./src/utils/pwaNavigation";

export default defineConfig({
  plugins: [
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
