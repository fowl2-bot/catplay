import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { expect, test } from "vite-plus/test";

const root = resolve(import.meta.dirname, "..");

test("build entry remains a framework-free static SPA", () => {
  const entry = readFileSync(resolve(root, "spa-entry.ts"), "utf8");
  const imports = [...entry.matchAll(/import ['"](\.\/[^'"]+)['"];?/g)].map((match) => match[1]);
  expect(imports).toEqual([
    "./settings-catalog.js",
    "./preferences.js",
    "./viewer.js",
    "./overview.js",
    "./troubleshoot.js",
    "./activity.js",
    "./glitch-timeline.js",
    "./device-response.js",
    "./phone-identifiers.js",
    "./device-events.js",
    "./device-features.js",
    "./support.js",
    "./quick-actions.js",
    "./phone-control.js",
    "./deep-tools.js",
    "./wifi-history.js",
    "./audio-pipeline.js",
    "./audio-negotiation.js",
    "./now-playing.js",
    "./video-bridge.js",
    "./diagnostics.js",
    "./bt-metrics.js",
    "./unknown-protocol.js",
    "./firmware-update.js",
    "./admin.js",
  ]);
  expect(entry).not.toMatch(/react|angular|vue|preact|svelte/i);
});

test("single HTML entry has CSP and no external scripts or CDNs", () => {
  const html = readFileSync(resolve(root, "admin.html"), "utf8");
  expect(html).toContain('script type="module" src="./spa-entry.ts"');
  expect(html).toContain("connect-src 'self'");
  expect(html).not.toMatch(/<script[^>]*https?:\/\//);
});
