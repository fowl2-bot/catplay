// Build-only toolchain. Neither Vite+ nor Node runs in CatPlay firmware.
import { fileURLToPath } from "node:url";
import { defineConfig } from "vite-plus";

export default defineConfig({
  base: "./",
  publicDir: false,
  // Legacy *.test.cjs use node:test; Vitest runs only new build/tooling tests.
  test: {
    include: ["tests/**/*.test.ts"],
  },
  lint: {
    options: { typeAware: true, typeCheck: true },
  },
  fmt: {
    // Incremental migration: keep original verified JS/HTML/test fixtures stable.
    ignorePatterns: [
      "**/*.md",
      "*.html",
      "*.js",
      "*.test.cjs",
      "*.json",
      "dist/**",
      "node_modules/**",
    ],
  },
  build: {
    outDir: "dist",
    emptyOutDir: true,
    sourcemap: false,
    assetsInlineLimit: 0,
    rollupOptions: {
      input: fileURLToPath(new URL("./admin.html", import.meta.url)),
    },
  },
});
