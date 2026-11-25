# Real compiled dashboard ↔ native firmware HTTP integration test

**ISSUE-262 · 25 November 2026 · Host-only integration, not a deployed dongle test.**

## What was actually run

A **real Chromium browser** loaded the **compiled** dashboard over HTTP from
a loopback TCP server that executes the actual V851SE firmware Rust
`parse_http_request`, `host_matches_local_socket`, `route_request_with_tools`,
`route_request`, and `write_response_internal` functions. The server read
ordinary JSON snapshots from an actual POSIX directory with mode `0700` and
owner-only `0600` files. All browser requests used real networking;
**no `page.route()` response interception, `route.fulfill()` mocks, browser
API substitution, or JavaScript `fetch` monkeypatching** were used.

This is deliberately a **host-only opt-in bridge**, not proof that the live
firmware listener is enabled. The unmodified firmware `WebServer::handle_client`
currently dispatches to `route_request(req)` **without** `DeviceToolsContext`.
That correctly denies optional telemetry with `503` even when a private
snapshot exists. The test's separately compiled bridge supplies the explicitly
opted-in context only on `127.0.0.1` to exercise the otherwise unreachable
source-backed handler; no production route code is changed. A second real
server pass explicitly tests the production no-context branch returning `503`.

## How to reproduce

On a developer Linux host with the preinstalled offline native Rust sysroot and
Playwright Chromium resources:

```sh
./docs/dashboard/run-real-backend-e2e.sh
```

The wrapper checks current precompressed dashboard manifest integrity, extracts
the tracked firmware crate from one resolved Git commit (not the mutable
integration worktree) into the **ignored**
`target/host-backend-e2e/crate` directory, appends
`#[cfg(test)] mod host_e2e` to its copied Rust web module, and compiles the
minimal [host-only Rust bridge](fixtures/firmware-loopback-server.rs) as an
ignored unit test. The source of firmware's production parser, typed private
snapshot reader, route selection, validation, response/CSP writer and security
gates remains byte-identical. To ensure the browser is running the latest
frontend, the test-only staging copy replaces **only the static compiled asset
pin** with the verified current `dist` HTML/JS (and `.br` / `.gz`). The
original firmware checkout is never edited. Set `CATPLAY_FIRMWARE_REPO`,
`CATPLAY_NATIVE_ENV`, and `CATPLAY_BROWSER_ROOT` to override the development
host defaults. Set `CATPLAY_FIRMWARE_REVISION` to the exact reviewed firmware
commit to reproduce a prior run; otherwise `HEAD` is resolved once during
preparation. The wrapper requires Python 3.12 and `flock`, and holds an
exclusive nonblocking staging lock across prepare/build/run. Use the wrapper
rather than invoking internal phases concurrently.

The Python runner [real-backend-e2e.py](real-backend-e2e.py) creates a private
throwaway directory and starts the ignored Rust test server, which binds port zero on 127.0.0.1
and publishes the kernel-assigned port in its readiness marker. This avoids
a check-then-bind race. The runner waits for that marker, runs all browser
and HTTP checks, terminates the entire server process group, and destroys the
snapshots even on assertion failure. No public listener, car dongle, media
sample, external route, Home Assistant or Tailscale service is touched.

## Integration gates and observed results

| Real test | Result |
|---|---|
| Real HTML and content-hashed JS from firmware asset selector | **PASS**; identity payload SHA matches compiled `dist`; Brotli SHA and immutable JS caching match |
| Browser ↔ firmware HTTP, 320 / 390 / 1280 CSS pixels | **PASS** at all three sizes; no horizontal overflow or JS page errors |
| GET `/api/v1/diagnostics/audio/pipeline` with no producer | **503**, unavailable in UI |
| Valid fresh PCM sample from a real private file, no API mock | **200**; UI shows phone queue `61/171 ms`, car-bound `42/42 ms`, cumulative `4,096` timeline positions; explicitly **not speaker latency** |
| Invalid file mode `0644`, directory mode `0755`, symlink source | **503**; browser clears old readings |
| Source event 40s old despite fresh file mtime, or file mtime 120s old despite fresh JSON | **503**; no stale metrics retained |
| Extra `raw_pcm` field / oversized private source | **503**; does not expose raw samples |
| Host/header mismatch or hostile Origin | **403** |
| Unsupported POST to read-only pipeline route | **405** |
| Valid sample restored after invalidation | **200**, UI recovers |
| Genuine audio-v1, USB, recovery, phones private snapshots | **200** through firmware typed handlers and browser; unknown fields remain unknown |
| Health boot clock | **200**, actual host BOOTTIME; unknown SoC/watchdog not fabricated |
| No live status producer or admin authority | **503** `/api/v1/status`, **403** `/props`; normal UI fallback |
| Production no-context router, even with snapshot present | **503** — **live optional endpoint still not activated** |
| Actual request transport | 60 observed Chromium same-origin HTTP requests; **zero intercepted responses** |

All example PCM/USB/audio/phone-session values are **synthetic host test
fixtures**, not dongle observations. Health uptime comes from the host clock,
not the V851SE. This is the first actual **browser → firmware Rust backend**
integration acceptance, not an end-to-end CarPlay protocol, ARM, display or
hardware-latency measurement.

## Exact source provenance (first passing run)

- Dashboard source: `3b022874ad15cad473d4763c5889934261b2e8f6`.
- Firmware checkout at staging: `823645d45ea618a010c7382ee9f70eed46ebbbc8`.
- Firmware native web module SHA-256: `d5de6e3c205b0a6ab81d9ba47196f015a3938a04570365810fcc4e8e05bb22e2`.
- Firmware strict deep route SHA-256: `6c2c9cf228629faa5011ef28a7e4a210418752fecedb2a791be585c7b1788f71`.
- Firmware DeviceToolsContext route SHA-256: `8468dc70328b69229fe2c192024e889f78daf645d2c4bcf294e5251866adb1d1`.
- Current dashboard asset manifest SHA-256: `d11d4a9b185f0ff2a150b974faeb632577a33579dc479f718827145663e99a70`.
- Firmware-pinned manifest SHA-256: `6408c75c2675130544a2e424b5ba0993e5ce02503cc4899b168e199a49bd4f58`.
- Current compiled JS: `admin-Cuz5-0oC.js`; firmware still embeds older `admin-BDHNunfO.js`.

An integration worker may advance the firmware Git HEAD or modify its worktree
during tests. ISSUE-265 resolves the requested Git revision once, archives its
tracked crate, records hashes of the original route modules and asset
manifest, and checks a full staged-file content digest before browser
acceptance. It therefore does not silently mix dirty or changing peer source
with the reported commit. The digest includes the test adapter and staged
assets; current frontend manifest identity is also checked. The wrapper
serializes shared staging access. This is a reproducibility/integrity check,
not a defense against a malicious local user who can rewrite both evidence
and files.

Run the lightweight harness regression tests independently with:

```sh
python3 docs/dashboard/real_backend_e2e_test.py
```

## Still to do before a real V851SE release

1. Firmware integration owner intentionally **repins the now-reviewed** current
   CatPlay static asset bundle and verifies exact source SHAs, compressed asset
   integrity and ARM package size. This test-only repin is **not** a target
   patch.
2. Independently review and wire the optional `DeviceToolsContext` into a
   **suitable local-only, safe, authenticated or explicitly authorized**
   production listener. Existing plaintext handler deliberately passes `None`;
   bypassing that security control to force the test green is prohibited.
3. Confirm actual C2A snapshot producer is started with explicit opt-in,
   correct private owner UID and fresh car/audio generation, not a synthetic
   test fixture.
4. Re-run live end-to-end on ARM/64 MiB dongle **after** kernel/FIT/recovery
   gates and physical acceptance. Measure CPU/RAM, actual PCM transfer and
   state invalidation; the host test makes **no** throughput or real-latency
   claims.

The current acceptance closes the **host frontend/backend contract gap** but
**not** the deployment, live listener activation or CarPlay hardware gaps.

## ISSUE-268: actual WebServer listener acceptance

ISSUE-264 has since been independently approved. To exercise its actual
production listener rather than the historical routing bridge:

```sh
CATPLAY_PRODUCTION_LISTENER=1 \
CATPLAY_FIRMWARE_REVISION=87d4acc1ca62781132e3455717b419202c02305d \
./docs/dashboard/run-real-backend-e2e.sh
```

The test-only setup calls the actual WebServer bind/run methods on interface
lo, address 127.0.0.1 and a kernel-assigned port. It supplies an isolated
fixture directory and its owner's UID instead of the target's /run/catplay
and root UID. No custom request parsing, context construction per request,
socket handling or HTTP responses replace production logic. The disabled
control removes diagnostics context before accepting requests on the same
loopback-only binding. The production AP constructor, daemon startup,
physical interface and root-owned runtime producer are not exercised.

Exact firmware 87d4acc and approved dashboard 3d57643 passed Chromium
320/390/1280, real private snapshot gates, visible PCM expiry, and context-off
503. The real listener also rejected a connection from 127.0.0.2, a mismatched
HTTPS Origin, and POSTs to identifiers, phone selection and reboot actions.
The historical bridge on eeec11a and three harness unit tests still pass.

The approved dashboard build manifest was
9bfb0958cdec9681c44a71bdb42b4b5c1618f3e25ba8e9bccee4cf7ba4a27531
(admin-FSlsVAA-.js). Firmware 87d4acc still embeds the earlier 276d8ae
dashboard; this test overlays the current reviewed assets in the isolated
copy only. It therefore proves the new listener and UI contract together,
not that a final repinned ARM image exists. No production source, hardware,
AP or service changes.

## ISSUE-269: no-overlay embedded release acceptance

To test the actual firmware-pinned frontend (rather than substituting the
current dashboard build), set CATPLAY_PRODUCTION_LISTENER=1 and
CATPLAY_EMBEDDED_MANIFEST to the independently reviewed manifest SHA-256,
along with CATPLAY_FIRMWARE_REVISION to the exact firmware commit.
The runner verifies all six embedded file hashes and sizes before compilation,
preserves the original asset selector and files, and checks that the real
HTTP listener returns the exact embedded HTML and JS (identity, Brotli and
gzip JS variants). The staged whole-crate digest is checked before the run.
The test-only loopback fixture remains necessary; this is not an ARM image test.

Current embedded baseline at firmware 87d4acc, manifest
d11d4a9b185f0ff2a150b974faeb632577a33579dc479f718827145663e99a70,
passes the three-width browser and access-boundary checks using
CATPLAY_LEGACY_BASELINE=1. That explicit exception is restricted to this
one historical manifest, which predates automatic PCM expiry. It is not
final release acceptance.

For the final reviewed repin, omit CATPLAY_LEGACY_BASELINE and use the new
approved manifest digest. The 10-second PCM visible expiry assertion is then
mandatory, in addition to all existing backend and browser checks. Incorrect
manifest digests fail before compilation; five harness unit tests and the
production-listener overlay regression also pass.
