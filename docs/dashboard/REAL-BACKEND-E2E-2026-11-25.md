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

The wrapper checks current precompressed dashboard manifest integrity, copies
an immutable **snapshot** of the firmware crate into the **ignored**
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
host defaults.

The Python runner [real-backend-e2e.py](real-backend-e2e.py) creates a private
throwaway directory and chooses an ephemeral loopback port. It starts the
ignored Rust test server, waits for its readiness marker, runs all browser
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

An integration worker may advance the firmware Git HEAD during tests without
changing the route. To avoid attributing unrelated commits, the runnable
harness checks **byte hashes** of all three firmware route modules and the
frontend asset manifest against the staged sources on every run. A changed
route or asset bundle must be staged and compiled afresh; an unrelated Yocto
build commit does not incorrectly fail a host acceptance test.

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
