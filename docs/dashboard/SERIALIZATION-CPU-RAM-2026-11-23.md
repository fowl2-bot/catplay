# CatPlay dashboard status: serialization CPU, allocations and memory

**2026-11-23 AEDT · ISSUE-122 · host only.** The goal is low CPU and peak
memory on the V851SE, **not minimum network bytes or a mandatory zero-heap
policy**. No hardware sample, on-device profiler or firmware release occurred.

## What currently happens

1. `c2a/catplay_c2a/src/status.rs::StatusReader::read()` clones a bounded
   `StatusSnapshot` under its Mutex, releasing the lock before encoding.
2. `StatusRead::to_json()` uses `serde_json::to_string()`, which grows a byte
   vector and converts it to a string. The opt-in `StatusFileExporter`
   previously called this on every `publish_once()` and immediately wrote the
   string into an atomic 0600 private status file. It is not currently wired
   into production startup.
3. The separate firmware `carlinkit-otalib` status reader has a bounded Vec
   file read and validates the JSON **twice**: once as typed `Document` and
   again as `serde_json::Value` to establish required nullable field presence.
   A second dynamic JSON tree is a plausible avoidable cost in the HTTP server.
   **Firmware code belongs to the integration worker; not modified here.**
4. The browser consumes strict `status-v1` JSON, while HeadUnit and Linux
   metrics use separate DTOs. No protocol migration should implicitly change
   those semantics or bypass existing stale/unknown/auth checks.

## Reproducible HOST microbenchmark

The only new dev dependency is `postcard = =1.1.3` **under `dev-dependencies`**;
it was already resolved in the existing Cargo.lock. No new runtime dependency
is linked in the firmware. The benchmark itself is an optional Rust example.
On the native host with the project's native environment:

```bash
source /data/workspace/v851se-runtime-tooling/native-host-env.sh
export CARGO_TARGET_DIR="$PWD/target"
CATPLAY_CODEC_ITERS=10000 cargo run --locked -j1 \
  -p catplay_c2a --example status_codec_bench --no-default-features --quiet
```

The example uses the **real `StatusSnapshot` serde serializer** with a
representative 800×480 connected session, one coded error, and all nullable
and unknown fields. It counts calls to `alloc`/`alloc_zeroed`/**`realloc`**,
and total *requested allocation bytes* (not peak live heap). It warms up 150
operations and measures 10,000 per variant with `black_box`, using one process
and the same DTO. These are **Rust dev-profile x86-64** timings; don't use
absolute values or speed ratios to forecast ARM hardware throughput.

| Variant | Result bytes | µs per op | Alloc/realloc calls/op | Requested bytes/op |
| --- | ---: | ---: | ---: | ---: |
| `serde_json::to_string` | 645 | 35.8 | 4 | 1,920 |
| `serde_json::to_vec` | 645 | 35.5 | 4 | 1,920 |
| `serde_json::to_writer` into new `Vec::with_capacity(1024)` | 645 | 35.3 | **1** | **1,024** |
| `serde_json::to_writer` into reused Vec | 645 | 35.4 | 0 | 0 |
| `serde_json::to_writer` into 4-KiB stack Cursor | 645 | 40.6 | 0 | 0 |
| `postcard::to_slice` into a 4-KiB byte slice | **79** | **1.66** | 0 | 0 |
| `serde_json::from_slice::<Value>` dynamic parse | 645 input | 30.3 | **53** | **6,118** |

**Interpretation:** Postcard looks considerably faster than JSON in this
unoptimised host test, and its fixed-buffer encoding has no heap calls. But
`StatusSnapshot` currently derives only Serialize and its static-str/enum
schema is not a browser or cross-language Postcard wire contract. Moving the
production IPC or HTTP endpoint to Postcard would require deliberate versioned
DTO/schema, decode implementation, integrity/auth/freshness enforcement,
fixture compatibility testing and actual ARM benchmarking. In particular,
Postcard serializes struct fields positionally; changes require coordination.
This benchmark does **not** include a firmware Postcard decoder, server HTTP
response, file open/stat/rename, page cache, browser decoder, lock clone, or
TLS. Production firmware may benefit more from avoiding its JSON dynamic
Value parse than from replacing the encoding across both processes.

## Implemented small, backward-compatible improvement

`StatusRead::write_json(writer)` emits **exactly the same status-v1 bytes** as
`to_json()` and preserves the same invalid-clock failure mode. Only the
optional `StatusFileExporter::publish_once()` changes to:

```rust
let mut body = Vec::with_capacity(1024);
read.write_json(&mut body)?;
// existing 16-KiB maximum, private temp file and atomic rename remain
```

This reduces encoding-buffer allocation/reallocation calls from **four to
one** for the representative sample, with no meaningful CPU difference.
It avoids a new codec, buffer-pool Mutex or 16-KiB stack frame and preserves
all existing status schema, privacy, file ownership and freshness semantics.
Tests compare the new writer byte-for-byte against `to_json()` across native
runtime status fixtures, plus the existing private file export tests.

## Follow-ups for owners

- **Firmware owner:** assess the second typed+`Value` JSON parse and its
  53-allocation host baseline. A one-pass strict serde visitor/required-field
  mechanism might help, but must preserve duplicate-key/unknown/missing
  nullable validation. Do not remove security checks merely for speed.
- **Integration owner:** decide whether to publish status at state transitions
  or slow cadence. The *HTTP server should normally return a validated
  already-encoded snapshot*, not encode a DTO per request; current integration
  still needs a secure UID/tmpfs handoff.
- **Hardware owner:** benchmark actual ARM target, including p50/p95 latency,
  peak process RSS, total heap/stack, CPU usage when CarPlay video runs and
  firmware final binary size. Then reassess Postcard and Postcard-RPC only if
  the JSON path is a real bottleneck. No background telemetry, IPC fan-out or
  service start was added by this issue.
