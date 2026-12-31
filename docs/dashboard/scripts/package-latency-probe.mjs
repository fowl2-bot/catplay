// Build-only optional firmware diagnostic bundle. Keep the admin SPA manifest
// untouched: this separate page has its own restrictive CSP and route allowlist.
import { brotliCompressSync, gzipSync, constants as z } from "node:zlib";
import { createHash } from "node:crypto";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { resolve, join } from "node:path";
import { fileURLToPath } from "node:url";

const source = fileURLToPath(new URL("../tools/", import.meta.url));
const files = {
  "latency-route-probe.html": "text/html; charset=utf-8",
  "latency-route-probe.css": "text/css; charset=utf-8",
  "latency-route-probe.js": "text/javascript; charset=utf-8",
};
const digest = (bytes) => createHash("sha256").update(bytes).digest("hex");
// Reviewed digests. Update a pin only after reviewing the diff of that file; the
// last pin missed the reviewed UI-text change in 335a5719 (JS) and left the HTML
// unpinned, so the HTML is pinned here too.
const approved = {
  "latency-route-probe.html": "a2ca507f00cbecfd1669c75609467b7ee93380fc5ff6af76972310e9b0280c9c",
  "latency-route-probe.css": "0d7ea9415717a24f99a3799e6752fc6406d3a7066518c278274be6b19f875dc7",
  "latency-route-probe.js": "fa1d818450bf8e07f999f189433d43d80a4b55ee1c3e6b96a238850b7a162877",
};
const output = process.argv[2];
if (!output || process.argv.length !== 3)
  throw Error("Usage: node scripts/package-latency-probe.mjs NEW_OUTPUT_DIRECTORY");
const root = resolve(output);
const payloads = new Map();
const manifest = { version: 1, assets: {} };
for (const [name, mime] of Object.entries(files)) {
  const original = await readFile(join(source, name));
  if (approved[name] && digest(original) !== approved[name])
    throw Error(`Unreviewed route probe payload: ${name}`);
  const variants = {
    identity: original,
    br: brotliCompressSync(original, {
      params: { [z.BROTLI_PARAM_QUALITY]: 11, [z.BROTLI_PARAM_LGWIN]: 20 },
    }),
    gzip: gzipSync(original, { level: 9 }),
  };
  const row = { mime };
  for (const [encoding, data] of Object.entries(variants)) {
    const extension = encoding === "identity" ? "" : encoding === "gzip" ? ".gz" : ".br";
    payloads.set(name + extension, data);
    row[encoding] = { size: data.length, sha256: digest(data) };
  }
  manifest.assets[`/tools/${name}`] = row;
}
// Require a fresh directory, avoiding clobbering admin dist or peer outputs.
await mkdir(root);
for (const [name, bytes] of payloads) await writeFile(join(root, name), bytes, { flag: "wx" });
await writeFile(
  join(root, "latency-probe-manifest.json"),
  `${JSON.stringify(manifest, null, 2)}\n`,
  {
    flag: "wx",
  },
);
console.log("Packaged three optional Latency Lab assets; no changes to admin SPA.");
