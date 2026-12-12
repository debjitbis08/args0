import { defineConfig } from "vite";
import solid from "vite-plugin-solid";
import { VitePWA } from "vite-plugin-pwa";

export default defineConfig({
  plugins: [
    solid(),
    VitePWA({
      registerType: "autoUpdate",
      manifest: {
        name: "args0 Workbench",
        short_name: "args0",
        description: "Speed-first ACP multi-agent research workbench",
        theme_color: "#0b0e14",
        background_color: "#0b0e14",
        display: "standalone",
        start_url: "/",
      },
    }),
  ],
  server: {
    port: 5173,
    proxy: {
      "/api": "http://127.0.0.1:7420",
      "/ws": {
        target: "ws://127.0.0.1:7420",
        ws: true,
      },
    },
  },
});
