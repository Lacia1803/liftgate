import { readFileSync } from "node:fs";
import { fileURLToPath, URL } from "node:url";
import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

const gatewayTarget = process.env.VITE_GATEWAY_PROXY ?? "http://127.0.0.1:8787";
const notices = readFileSync(fileURLToPath(new URL("./THIRD_PARTY_NOTICES.txt", import.meta.url)), "utf8");

export default defineConfig({
  plugins: [react(), tailwindcss()],
  build: {
    // One bundle (both UI languages included) embedded in the gateway binary and served
    // from loopback, so the default 500 kB warning is noise here.
    chunkSizeWarningLimit: 850,
    // Minification drops comments, so the notices for vendored material go in after it, once.
    rolldownOptions: { output: { postBanner: (chunk) => (chunk.isEntry ? `/*!\n${notices}*/` : "") } },
  },
  resolve: {
    alias: {
      "@": fileURLToPath(new URL("./src", import.meta.url)),
    },
  },
  server: {
    host: "127.0.0.1",
    port: 5173,
    proxy: {
      "/api": {
        target: gatewayTarget,
        changeOrigin: true,
      },
      "/v1": {
        target: gatewayTarget,
        changeOrigin: true,
      },
      "/healthz": {
        target: gatewayTarget,
        changeOrigin: true,
      },
    },
  },
});
