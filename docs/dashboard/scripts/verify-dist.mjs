import { brotliDecompressSync, gunzipSync } from "node:zlib";
import { createHash } from "node:crypto";
import { readFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const dist = resolve(fileURLToPath(new URL("../dist/", import.meta.url)));
const data = JSON.parse(await readFile(join(dist, "asset-manifest.json"), "utf8"));
if (data.version !== 1 || !data.assets || Object.keys(data.assets).length < 2)
  throw Error("Missing asset manifest");
const digest = (bytes) => createHash("sha256").update(bytes).digest("hex");
for (const [name, variants] of Object.entries(data.assets)) {
  if (!/^\/[A-Za-z0-9._/-]+$/.test(name) || name.includes("..")) throw Error("Unsafe asset path");
  const path = join(dist, name.slice(1));
  const original = await readFile(path);
  for (const [encoding, extension, decompress] of [
    ["identity", "", (x) => x],
    ["br", ".br", brotliDecompressSync],
    ["gzip", ".gz", gunzipSync],
  ]) {
    const raw = await readFile(`${path}${extension}`);
    const entry = variants[encoding];
    if (
      !entry ||
      raw.length !== entry.size ||
      digest(raw) !== entry.sha256 ||
      !decompress(raw).equals(original)
    )
      throw Error(`Invalid ${encoding} asset ${name}`);
  }
  if (!/^(text\/|application\/javascript)/.test(variants.mime)) throw Error("Invalid MIME");
}
const names = Object.keys(data.assets);
if (!names.includes("/admin.html") || !names.some((n) => n.endsWith(".js")))
  throw Error("No firmware entrypoint");
console.log(
  `PASS: ${names.length} firmware assets have exact identity, Brotli and gzip round trips and integrity hashes`,
);
