// Optional developer-only benchmark, not a client/server protocol decision.
// CBOR here is standard CBOR maps (no shared record tables or custom codec).
import { readFile } from "node:fs/promises";
import { fileURLToPath } from "node:url";
import { brotliCompressSync, gzipSync, constants } from "node:zlib";
import { Encoder, Decoder } from "cbor-x";

const sample = fileURLToPath(new URL("../sample-status-v1.json", import.meta.url));
const object = JSON.parse(await readFile(sample, "utf8"));
const json = Buffer.from(JSON.stringify(object));
const cbor = Buffer.from(new Encoder({ useRecords: false }).encode(object));
if (JSON.stringify(new Decoder({ useRecords: false }).decode(cbor)) !== JSON.stringify(object)) {
  throw Error("CBOR round trip failed");
}
const br = (x) =>
  brotliCompressSync(x, { params: { [constants.BROTLI_PARAM_QUALITY]: 11 } }).length;
const gz = (x) => gzipSync(x, { level: 9 }).length;
for (const [name, bytes] of [
  ["JSON", json],
  ["CBOR", cbor],
]) {
  console.log(
    `${name.padEnd(5)} raw ${bytes.length} B, Brotli-11 ${br(bytes)} B, gzip-9 ${gz(bytes)} B`,
  );
}
