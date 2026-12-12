import { defineConfig } from "vitest/config";
import react from "@vitejs/plugin-react";

// thord listens here by default (docs/api.md).
const THORD = "http://127.0.0.1:7420";

export default defineConfig({
  plugins: [react()],
  server: {
    proxy: {
      "/api": { target: THORD },
      "/healthz": { target: THORD },
      "/readyz": { target: THORD },
    },
  },
  build: {
    outDir: "dist",
    emptyOutDir: true,
  },
  test: {
    environment: "node",
    include: ["src/**/*.test.{ts,tsx}"],
  },
});
