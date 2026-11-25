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
   string into an atomic 0600 private status file. ISSUE-174 subsequently
   added a **default-off explicit opt-in** in the existing reconcile loop;
   no dongle startup/deployment has been enabled.
3. At the time of the original ISSUE-122 measurement the separate firmware
   `carlinkit-otalib` status reader performed **two** JSON deserializations:
   a typed `Document` and a dynamic `serde_json::Value` for required nullable
   field presence. **The firmware integration owner subsequently removed the
   second `Value` parse** in `c1d7691` using single-pass typed required-field
   validation, preserving negative-case tests. This benchmark documents the
   previous cost, **not** the current production firmware parser.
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
The original dev-profile example did not include a typed decode; ISSUE-136
adds an isolated benchmark-only typed mirror, **not** a production firmware
Postcard decoder. Neither run includes server HTTP response, file
open/stat/rename, page cache, browser decoder, lock clone or TLS. The
firmware owner has since eliminated the second dynamic JSON `Value` parse,
so its actual end-to-end CPU/RAM savings must be measured separately.

## Optimised, size-profile HOST comparison (ISSUE-136)

To avoid rebuilding the entire CatPlay runtime, including unrelated native
AAC/USB dependencies, `scripts/run-status-codec-bench.py` generates an ignored
microcrate under `target/status-codec-isolated/` containing **the original
status DTO type definitions copied verbatim from the existing `status.rs`**
plus the existing Rust benchmark example. The script checks exact source
markers and pins Serde, serde_json and Postcard from this repository's
`Cargo.lock`. It does not mutate the engine, firmware, status schema,
or production dependencies. Its standalone Cargo build uses the same relevant
`[profile.release]` settings as the workspace: `opt-level="s"`, LTO and
`codegen-units=1`.

Reproduce from the CatPlay repository root on the native build host:

```bash
source /data/workspace/v851se-runtime-tooling/native-host-env.sh
python3 docs/dashboard/scripts/run-status-codec-bench.py --iterations 100000
# Re-run the generated target/status-codec-isolated/build/release/
# catplay-status-codec-isolated executable for repeat samples.
```

**Host:** Intel Core i3-8100 3.60GHz, x86-64; Rust/Cargo 1.100.0;
100,000 operations per sample; three independent samples; 150 warm-ups
per variant. Numbers are **median** times across those three samples,
rounded to 0.001 microseconds; counts are allocations **and reallocations**,
with no file IO, HTTP, TLS, thread contention or actual firmware. This
profiling harness uses the exact production `StatusSnapshot` declarations
but a separate **benchmark-only** `StatusWire` typed decoder: it matches field
order, serde enum variants and JSON unknown-field rejection, yet **does not
implement firmware's mandatory-nullable-presence logic, timestamps or owner
validation**. Therefore its typed decode timings are indicative, not an
actual `carlinkit-otalib` measurement.

| Operation | Median µs/op | Alloc/realloc calls/op | Requested B/op |
| --- | ---: | ---: | ---: |
| JSON `to_string` | 1.496 | 4 | 1,920 |
| JSON `to_vec` | 1.492 | 4 | 1,920 |
| JSON `to_writer` (new 1-KiB-capacity Vec, current exporter) | **1.363** | **1** | **1,024** |
| JSON `to_writer` (reused Vec) | 1.340 | 0 | 0 |
| JSON `to_writer` (4-KiB stack Cursor) | 1.028 | 0 | 0 |
| Postcard `to_slice` (4-KiB stack buffer) | **0.059** | 0 | 0 |
| JSON typed decode (`StatusWire` mirror) | 1.708 | 2 | 40 |
| Postcard typed decode (`StatusWire` mirror) | **0.168** | 2 | 40 |
| JSON generic `Value` decode (**retired firmware path**) | 3.942 | 53 | 6,118 |

The encoded fixture remains **645 bytes JSON versus 79 bytes Postcard**.
One combined benchmark executable is approximately 462 KiB, but includes
**both encoders, both decoders, test harness, allocator instrumentation and
standard runtime**. It is **not** an isolated codec code-size delta or a
prediction of a 64-MiB ARM firmware image. The allocation count is the
number of requests made to the allocator, **not peak live heap or RSS**.

**Decision:** preserve the typed, already-encoded status-v1 JSON handoff.
The current producer pays about 1.4 µs per occasional snapshot on this host;
a per-request firmware response should reuse validated bytes instead of
re-serializing. Although Postcard is substantially faster on this host, a
versioned binary wire contract, embedded typed decoder, cross-language SPA
decoder and target regression tests are additional work and code size. A
single modest Vec allocation is preferable to optimising this path without
V851SE profiling evidence. The firmware owner's separately implemented
single-pass typed JSON parser already addresses the former dynamic `Value`
allocation hotspot.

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

- **Firmware owner:** single-pass typed JSON with required nullable tracking
  is now implemented in the separate firmware branch (`c1d7691`). Validate
  performance of that **actual implementation** on target ARM; avoid relying
  on the former 53-allocation `Value` parser baseline. Preserve duplicate,
  unknown and missing nullable field checks.
- **Integration owner:** decide whether to publish status at state transitions
  or slow cadence. The *HTTP server should normally return a validated
  already-encoded snapshot*, not encode a DTO per request; current integration
  still needs a secure UID/tmpfs handoff.
- **Hardware owner:** benchmark actual ARM target, including p50/p95 latency,
  peak process RSS, total heap/stack, CPU usage when CarPlay video runs and
  firmware final binary size. Then reassess Postcard and Postcard-RPC only if
  the JSON path is a real bottleneck. No background telemetry, IPC fan-out or
  service start was added by this issue.
