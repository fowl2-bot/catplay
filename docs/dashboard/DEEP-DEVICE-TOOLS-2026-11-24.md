# CatPlay deep device tools — six selected features (ISSUE-180)

**24 November 2026 · Offline development build, not deployed.** The user
selected **USB microscope (2), audio cockpit (3), Wi-Fi performance lab (5),
device health (7), firmware/recovery (8), and phone management (9)**. These
extend the existing framework-free local CatPlay web UI. The existing system,
radio, firmware and status endpoints remain unchanged. No new firmware,
USB, audio hardware, bootloader, dongle network or phone state was modified.

## User-visible features

| View | Real observations presented | Limit when no source is present |
| --- | --- | --- |
| USB microscope | USB role, enumeration state, link speed, VBUS, **advertised** current, cumulative kernel USB reset/disconnect/protocol error counters and last categorical failure | Always shows the existing validated head-unit USB link. Never infers driver counters, power delivery, link speed or bus role from `connected` |
| Audio cockpit | Active/stalled stream, playback/microphone routing, measured sample rate, channels, buffer target, cumulative underruns/overruns and ducking state | No audio recordings, raw media, microphone samples or inferred codec/sample rate; absent means Unavailable, not no glitches |
| Wi-Fi performance | Existing `status-v1` link and strict `GET /api/v1/diagnostics/wifi` observations; opt-in 15-second sample capture, client counts and **counter deltas per measured interval** | Only samples observed in the open browser tab, max 24. When hidden, no GET; on source error, capture stops. No AP RSSI inference, fake interference percentage, throughput or continuous polling when not requested |
| Device health | Existing `GET /api/v1/diagnostics/system` measured RAM/load plus optional SoC temperature, uptime, service restarts, watchdog, boot cause and brownout counters | Existing diagnostic fallback is retained; thermal/boot causes never guessed from CPU load or slow USB |
| Firmware/recovery | Read-only boot medium, active/fallback slot, image integrity, last-boot category and *observed* recovery-test evidence | No flash/update, slot switching, bootloader writes or claims of unbrickable recovery. A verified image does not prove FEL/boot-ROM recovery |
| Phone management | Current validated phone session plus up to **four anonymous, bounded phone slots**, connection state and optional priority | No personal phone names, MAC addresses, pairing secrets, persistent external IDs or silent switching. Firmware must explicitly advertise each selectable slot; two taps within 10 seconds before one non-retried request |

All new views use real `<button>` controls, plain-text DOM rendering (never
innerHTML from untrusted input), readable responsive cards, 44px minimum touch
targets, and 320/390/1280px compiled Chromium acceptance tests. They require
no fonts, images, CSS or JS framework, third-party requests, telemetry
uploads or browser storage. The radio history is deliberately memory-only.

## Proposed new firmware JSON contracts (NOT IMPLEMENTED)

All endpoints are fixed same-origin **GET** routes with `no-store`,
`redirect:error`, four-second request timeout, UTF-8 JSON bounded to
**4,096 bytes**, and strict `schema_version:1`. They all return
`sampled_at` (RFC 3339 including an explicit timezone) not older than 60s
or more than 5s in the future. Every named field must be present, even if
its source cannot measure it (`null`, `unknown`); extra fields, unknown enum
values, negative counters, inconsistent slots and oversize payloads are
rejected. A producer should never invent a value just to fill the DTO.
On 404/503/stale/invalid response, the UI **clears** prior success and
reports unavailable.

### `GET /api/v1/diagnostics/usb`

```json
{
  "schema_version": 1, "sampled_at": "2026-11-24T06:30:00Z",
  "role": "device", "enumeration": "configured", "speed": "high",
  "vbus_present": true, "advertised_ma": 500,
  "resets": 2, "disconnects": 1, "protocol_errors": 0, "last_failure": "none"
}
```

`role`: unknown/device/host/dual_role.
`enumeration`: unknown/detached/enumerating/configured/failed.
`speed`: unknown/low/full/high/super.
`last_failure`: null/none/not_reported/timeout/enumeration/link_lost/
usb_reset/protocol_error. Nullable bool `vbus_present`, nullable
0–5000mA `advertised_ma`, nullable nonnegative capped counters. Hardware
power/current and CRC/protocol error counts require actual USB driver
sources; distinguish advertised from negotiated and measured current.
Do not alter USB enumeration, reset the bus or send test control transfers
merely because a browser opened the page.

### `GET /api/v1/diagnostics/audio`

```json
{
  "schema_version": 1, "sampled_at": "2026-11-24T06:30:00Z",
  "stream": "active", "output_route": "headunit", "input_route": "phone",
  "sample_rate_hz": 48000, "channels": 2, "buffer_ms": 40,
  "underruns": 3, "overruns": 0, "ducking": "inactive"
}
```

`stream`: unknown/stopped/starting/active/stalled.
`output_route` and `input_route`: unknown/none/headunit/phone/usb.
`ducking`: unknown/inactive/active. Sample rate is nullable integer
8–192kHz, nullable 1–8 channels, nullable 0–2000ms buffer target,
nullable nonnegative bounded underrun/overrun counters. Audio producer must
report stream-specific facts and sample/drop counters only if instrumented
in the actual active audio path; no raw microphone samples, call contents,
phone identity or media packets are exposed.

### `GET /api/v1/diagnostics/health`

```json
{
  "schema_version": 1, "sampled_at": "2026-11-24T06:30:00Z",
  "uptime_seconds": 500, "soc_temp_mc": 52800,
  "service_restarts": 1, "last_boot_reason": "power_on",
  "watchdog": "armed", "brownouts": null
}
```

Nullable uptime, service restarts and brownout counters; nullable signed
SoC temperature in milli-Celsius between −40,000 and 150,000.
`last_boot_reason`: unknown/power_on/software_restart/watchdog/brownout/
crash. `watchdog`: unknown/armed/not_armed. Temperature/reason/watchdog
must come from a verified target-specific kernel/bootloader/HAOS source.
An unavailable source is `null` or `unknown`, not a guessed "healthy".
Existing system RAM/load diagnostics still work independently.

### `GET /api/v1/diagnostics/recovery` — **read-only only**

```json
{
  "schema_version": 1, "sampled_at": "2026-11-24T06:30:00Z",
  "boot_medium": "nand", "active_slot": "a", "fallback_slot": "b",
  "image_integrity": "unknown", "recovery_tested": "not_tested",
  "fallback_available": null, "last_boot": "normal"
}
```

`boot_medium`: unknown/nand/sd/spi/usb.
`active_slot`: unknown/a/b/single; `fallback_slot`: unknown/a/b/none;
`image_integrity`: unknown/verified/failed;
`recovery_tested`: unknown/observed/not_tested;
`last_boot`: unknown/normal/fallback/failed.
Nullable `fallback_available`. The UI rejects contradictory A/A or B/B
fallback, single-slot with alternate A/B fallback, asserted fallback
without a known fallback slot, and "observed" recovery when image integrity
is known failed. `recovery_tested:observed` MUST mean documented, actually
executed target recovery evidence, not a theoretical FEL or "boot0 can
fallback" assertion. Boot-ROM/USB FEL feasibility is owned by the active
bootloader-recovery research team; do not add firmware write routes.

### `GET /api/v1/phones` — read-only inventory by anonymous slot

```json
{
  "schema_version": 1, "sampled_at": "2026-11-24T06:30:00Z",
  "session": "connected",
  "slots": [
    {"slot": 1, "state": "connected", "priority": 1, "can_select": false},
    {"slot": 2, "state": "paired", "priority": 2, "can_select": true}
  ]
}
```

Up to four anonymous ephemeral slot numbers 1–4 with unique optional
priorities 1–4; state unknown/paired/connecting/connected/disconnected,
`session`: unknown/none/connecting/connected. At most one connected slot.
Unknown/currently connected slots cannot be advertised as selectable. Do
**not** export phone names, MAC/Bluetooth addresses, phone models, account
names, pairing tokens, stable device IDs or session secrets.

An advertised `can_select` may optionally enable exact
`POST /api/v1/phones/select` with JSON body `{"slot":2,"confirm":true}` and
custom `X-CatPlay-Action: 1` header. The frontend requires two clicks within
10s and accepts only **202** for a queued operation. It never retries or
assumes the phone connected merely because the request was accepted.
The firmware must **re-check current session generation, slot availability,
active phone and safe switch preconditions on the POST**; it must not trust
an older GET `can_select:true`. Implement explicit serialization,
rate-limiting and failure result, preserving live session recovery. All
buttons remain disabled if this endpoint is missing or not advertised.

**User preference:** keep local access login-free. This does not remove the
need for fixed local binding, DNS-rebinding/Host and Origin enforcement,
no permissive CORS, exact content type and small request limits on mutations.
Same-origin JS/custom headers are not authentication against an arbitrary
LAN client. No pairing secrets are stored by the web page.

## Existing integration vs remaining work

- Already available in source: strictly validated status-v1 USB/phone link,
  `GET /api/v1/diagnostics/system`, `/wifi`, `/firmware`, optional event ring,
  and existing explicit reconnect/restart action allowlist from the earlier
  five-feature workstream. None of the new six-feature optional routes is
  presently implemented in the approved firmware route table.
- USB measured instrumentations, audio producer metrics, reliable hardware
  boot/reboot causes, recovery evidence and anonymous phone pairing inventory
  require source-specific producer and firmware implementation. Do not fake
  an endpoint by repackaging existing `status-v1` with guessed counters.
- Optional radio history reuses existing `/wifi` GET **without any new HTTP
  route**; `Start 15s capture` explicitly triggers 15-second visible-tab
  sampling, max 24 deduplicated samples, reset-aware retry deltas (not an
  interference score), stops on source error. Charts never persist across
  page reloads.
- Source-only test results: 71 Node tests, two Vitest tests, Vite+ lint and
  static manifest identity/compression/SHA verifier PASS. Real compiled
  Chromium acceptance test at **320, 390, 1280 CSS pixels** uses synthetic
  valid/unavailable fresh telemetry, disabled/advertised phone switching,
  one deliberate simulated POST, Wi-Fi history, optional route absence and
  no horizontal overflow or external URLs; explicit Refresh All GET-only
  coverage. No real dongle/USB/audio/phone
  action, FEL or ARM resource measurement was performed.
- Bundle: **88,554 bytes raw, 22,292 bytes Brotli-11, 25,716 bytes gzip-9**
  (HTML + one JS only, no framework/fonts/images). Previous five-feature
  bundle was 68,066 raw / 17,512 Brotli / 20,171 gzip. This adds
  **4,780 bytes Brotli** for these six views.

This is a development-only commit. Firmware keeps the older pinned UI until
independent review, authorised source publication, target-specific backend
work and a deliberate asset re-pin/ARM regression test.

## ISSUE-267: observation and capability expiry

The five optional deep diagnostic panels clear measurements at their 60-second
source-age deadline, independently of any GET. Phone selection is disabled at
30 seconds (or immediately on refresh, tab hide, or a failed request). An
abandoned GET cannot repopulate cleared state even if its transport ignores
abort, and a detached phone button cannot select a slot from a later inventory.
Returning to the tab requires explicit refresh. No added polling, firmware
routes, or device-side work. The existing two-click POST confirmation remains.
