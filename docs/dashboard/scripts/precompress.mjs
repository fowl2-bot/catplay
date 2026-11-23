// Build-only compression. The firmware only serves immutable byte buffers; it
// never links Brotli/zlib, executes JS/Node, or allocates a compressor.
import { brotliCompressSync, gzipSync, constants as z } from "node:zlib";
import { createHash } from "node:crypto";
import { readdir, readFile, writeFile } from "node:fs/promises";
import { join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const dist = resolve(fileURLToPath(new URL("../dist/", import.meta.url)));
const types = Object.freeze({
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".svg": "image/svg+xml",
});
const sha256 = (data) => createHash("sha256").update(data).digest("hex");

async function walk(dir) {
  const result = [];
  for (const entry of await readdir(dir, { withFileTypes: true })) {
    const path = join(dir, entry.name);
    if (entry.isDirectory()) result.push(...(await walk(path)));
    else if (entry.isFile()) result.push(path);
  }
  return result;
}

const manifest = { version: 1, assets: {} };
for (const path of (await walk(dist)).sort()) {
  const ext = Object.keys(types).find((e) => path.endsWith(e));
  if (!ext) continue; // Do not compress images, binary payloads or maps.
  const name = relative(dist, path).split("\\").join("/");
  const original = await readFile(path);
  const br = brotliCompressSync(original, {
    params: {
      [z.BROTLI_PARAM_QUALITY]: 11,
      [z.BROTLI_PARAM_LGWIN]: 20,
    },
  });
  const gz = gzipSync(original, { level: 9 });
  await Promise.all([writeFile(`${path}.br`, br), writeFile(`${path}.gz`, gz)]);
  manifest.assets[`/${name}`] = {
    mime: types[ext],
    identity: { size: original.length, sha256: sha256(original) },
    br: { size: br.length, sha256: sha256(br) },
    gzip: { size: gz.length, sha256: sha256(gz) },
  };
}
if (Object.keys(manifest.assets).length < 2) throw Error("Expected HTML and a JS entry");
await writeFile(join(dist, "asset-manifest.json"), `${JSON.stringify(manifest, null, 2)}\n`);
const totals = Object.values(manifest.assets).reduce(
  (s, row) => ({
    identity: s.identity + row.identity.size,
    br: s.br + row.br.size,
    gzip: s.gzip + row.gzip.size,
  }),
  { identity: 0, br: 0, gzip: 0 },
);
console.log(
  `CatPlay static assets: ${Object.keys(manifest.assets).length} files; raw ${totals.identity} B; Brotli-11 ${totals.br} B; gzip-9 ${totals.gzip} B`,
);
// A warning, not arbitrary deployment magic; target image budgets are a
// separate, measured firmware gate.
if (totals.br > 24 * 1024)
  console.warn("Brotli frontend >24KiB; review bundle size before firmware embed");
