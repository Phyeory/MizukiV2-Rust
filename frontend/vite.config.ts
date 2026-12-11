import { defineConfig } from "vite";

// `npm run dev` proxies the API and sockets to the Rust server.
const backend = process.env.PUMPCHART_BACKEND ?? "http://127.0.0.1:8000";

export default defineConfig({
  server: {
    proxy: {
      "/api": backend,
      "/ws": { target: backend.replace(/^http/, "ws"), ws: true },
    },
  },
  build: { outDir: "dist", emptyOutDir: true },
});
