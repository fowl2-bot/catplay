# CatPlay device console — five selected features

**2026-11-23 · ISSUE-151 · development-only.** User selected:
1. Connection flight recorder
4. Quick actions
6. Head-unit capability explorer
7. Wi-Fi diagnostics
8. Firmware information

The UI is implemented in the framework-free Vite+ build. **No corresponding
firmware event/action/radio/info endpoints currently exist in the firmware
`carlinkit-otalib` route table.** The new controls fail closed: no invented
measurements, no automatic writes, and no enabled reboot/reconnect button
without an explicit capability response from the device. Existing
`status-v1` and optional headunit handshake DTO remain authoritative.

## Existing, immediately usable observations

- **Flight recorder:** the browser keeps the latest 128 distinct observed
  connection-state transitions, uses snapshot polling only while visible,
  lets the user filter feed problems vs connections, clear the history and
  export spreadsheet-safe CSV. It runs **only while the tab is open**;
  not a persistent device log. No flash writes or tracking.
- **Head-unit explorer:** existing `GET /api/v1/diagnostics/headunit` DTO is
  presented as controller capability chips, a scaled display shape,
  negotiated resolution, maximum advertised FPS, and supported touch/knob
  input modes. A car offering HEVC is *not* proof phone negotiation accepted
  it. Unknown or missing handshake remains unavailable. Head-unit telemetry
  is *not* vehicle speed, motion, GPS, parked status or live video FPS.
- **Wi-Fi:** `status-v1.links.wifi` is shown even when detailed radio sampling
  is unavailable. No inference of RSSI, interference, channel or speed.
- **Firmware:** existing `status-v1.revisions.{engine,firmware}` and
  `platform.{soc,ram_bytes}` remain visible. An absent revision is Unknown,
  not the current web-bundle version or a guess.
- **Quick actions:** firmware-advertised fixed operations only. All four
  buttons are disabled unless the optional allowlist is valid. A supported
  operation needs two clicks within 10 seconds and generates at most one
  explicit same-origin POST; HTTP 202 is reported only as *request accepted*.
  No auto retry, background action, arbitrary path or raw error reflection.

## Proposed minimal, bounded firmware contracts

All routes are **optional** and return 404 or 503 if unsupported. JSON is
small enough to avoid an additional device-side binary codec or JS decoder.
The frontend accepts only exact keys, strict types and known categorical
values. A future schema change must be explicitly versioned. Every GET uses
same-origin, no-store, a 4-second timeout and bounded response length.

### `GET /api/v1/events` (up to 16 KiB)

```json
{
  "schema_version": 1,
  "truncated": false,
  "events": [
    {"seq": 1, "uptime_ms": 1200, "source": "usb", "state": "connected", "reason": "none"},
    {"seq": 2, "uptime_ms": 3400, "source": "phone", "state": "disconnected", "reason": "timeout"}
  ]
}
```

The engine/producer should populate a **bounded 128-event RAM ring** of
categorical transitions, with monotonic `uptime_ms` and ordered `seq`, no wall
clock dependency, raw log, BT/Wi-Fi MAC, PIN, phone identity or vehicle
identifier. Current frontend source categories: `usb`, `phone`, `wifi`,
`display`, `service`, `error`; states: `unknown`, `connecting`, `connected`,
`disconnected`, `active`, `inactive`, `unavailable`, `failed`, `recovered`;
reasons: `none`, `not_reported`, `timeout`, `link_lost`, `usb_detached`,
`peer_reset`, `service_restart`, `protocol_error`. Optional device-events
viewer shows time since device boot, latest-first, and supports explicit CSV
export. On missing/invalid response it clears old device events rather than
showing stale successes. It never claims a tab-local transition was sourced
from this device ring.

### `GET /api/v1/diagnostics/wifi` (up to 4 KiB)

```json
{
  "schema_version": 1,
  "sampled_at": "2026-11-23T09:00:00Z",
  "state": "connected",
  "mode": "ap",
  "channel": 36,
  "frequency_mhz": 5180,
  "signal_dbm": null,
  "client_count": 1,
  "tx_retries": 12,
  "disconnects": 2
}
```

`mode` is `ap`, `station` or `unknown`; state is `unknown`, `unavailable`,
`disconnected`, `connecting` or `connected`. `null` means unavailable, not
zero. The AP cannot report its own received signal strength, so RSSI must be
**null unless in station mode**. `client_count`, `tx_retries` and
`disconnects` are observed counts, not inferred interference or throughput.
The UI rejects stale (>60s), future (>5s), oversized or inconsistent samples.

### `GET /api/v1/firmware` (up to 4 KiB)

```json
{
  "schema_version": 1,
  "sampled_at": "2026-11-23T09:00:00Z",
  "firmware_version": "1.0",
  "kernel_release": "5.4.0",
  "rootfs_version": "2026-11-01",
  "build_id": "dev-test",
  "storage_total_bytes": 1073741824,
  "storage_free_bytes": 536870912,
  "update_state": "unknown"
}
```

Text fields may be null and must be sanitized versions/build labels (not
hostnames, full paths, serials or secrets). Storage values are nonnegative,
coherent and bounded; `update_state` is `unknown`, `idle`, `updating` or
`failed`. The UI does **not** implement firmware flashing or claim recovery is
verified because a status label exists. Extra details are optional; the
existing strict `status-v1` fallback remains visible when the route is missing.

### `GET /api/v1/actions` / `POST /api/v1/actions/{id}` (up to 2 KiB)

Response to GET:

```json
{"schema_version": 1, "available": ["reconnect-phone", "rescan-usb"]}
```

The firmware may advertise only these four fixed IDs: `reconnect-phone`,
`rescan-usb`, `restart-service`, `reboot-dongle`. Never return an ID that lacks
an actually implemented, tested action handler. Action request is exact
`POST /api/v1/actions/<fixed-id>`, `Content-Type: application/json`, custom
`X-CatPlay-Action: 1` header, body `{"confirm":true}`. Reply **202 Accepted**
only on a successfully queued request. The browser performs no network call
on the first confirmation click, rechecks the ten-second window, disables the
button after acceptance, and never assumes completion or retries automatically.

**User preference: local, unauthenticated operation.** No login or
administrator enrolment UI is requested. Firmware nevertheless needs to bind
only to the intended local management network and reject DNS rebinding,
incorrect Host/Origin, cross-origin requests and unrecognised content types.
A custom header plus JSON, Host/Origin checks and same-origin CORS policy
reduce browser CSRF risk; they are **not access control against other local
network clients**. The firmware should also serialize conflicting disruptive
operations, rate-limit reboot/restart and preserve recovery. Hardware
flashing, service restart and deployment remain subject to separate project
ownership/verification—**this document does not enable any command**.

## Actual test and resource status

- Vite+ 1.7.0 static HTML plus one JS bundle; no React/Vue/Angular, no fonts,
  external assets, analytics, WebSockets or new runtime dependencies.
- 56 Node tests + 2 Vitest tests pass. Browser compiled-bundle Playwright
  Chromium passes at **320, 390, 1280 CSS pixels** with synthetic current,
  stale, absent and valid optional device events; Wi-Fi/firmware diagnostics;
  one advertised, two-click accepted quick action; unadvertised reboot
  disabled; privacy and missing backend failure states; no layout overflow or
  unlisted URLs. All network interactions intercepted locally; none touched
  the dongle.
- **Current build (after device-event CSV): 68,066 B uncompressed,
  17,512 B Brotli-11, 20,171 B gzip-9**, including all five feature views.
  Brotli/gzip/identity digests verified by the offline manifest checker.
- Previous ISSUE-145 product-polish bundle was 47,241 B uncompressed and
  13,183 B Brotli-11. Increment is **4,329 B Brotli** for these five views.
- The firmware integration branch is pinned to an older independent SPA
  bundle. A new firmware asset pin requires the integration owner to review
  this branch, build/deploy the exact immutable assets, and test on actual
  ARM V851SE hardware. No live firmware or device changes here.
