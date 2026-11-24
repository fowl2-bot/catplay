# CatPlay six-feature diagnostic polish — ISSUE-183

**24 November 2026 · Offline source-only; no live dongle changes.**

This follow-up deepens the user-selected USB microscope, audio cockpit,
Wi-Fi performance, device health, read-only recovery and phone management.
It preserves the exact optional firmware schema-v1 GET DTOs documented in
[DEEP-DEVICE-TOOLS-2026-11-24.md](DEEP-DEVICE-TOOLS-2026-11-24.md). No
new firmware routes, pairing secrets, runtime services, browser storage,
image/fonts, hardware probes or commands were introduced.

## Source-aware comparisons

- USB now shows a concise source-derived enumeration/speed summary and
  **actual changes** in kernel-reported reset, disconnect and protocol-error
  counters compared to a prior coherent snapshot. Audio shows active stream,
  measured sample rate and accumulated underrun/overrun changes. Health
  shows measured SoC temperature, watchdog state, and observed service
  restart/brownout counter changes.
- A comparison is valid only if both snapshots have strictly increasing
  source timestamps separated by at most **60 seconds**. Null, counter
  decrease/wrap or an observed health uptime reset invalidates the affected
  interval. Zero change is reported only when **both real counters are
  known**; absent data is never interpreted as zero. There are no invented
  per-second rates, throughput, latency or hardware health grades.
- On an invalid/stale/missing endpoint response, every previous detail and
  comparison is cleared. New readings after a feed interruption begin a
  fresh comparison baseline. Recovery remains read-only, and its summary
  distinguishes actual boot and image evidence from unverifiable claims.

## Wi-Fi history safety and affordances

- **Start 15s capture** is now the actual capture boundary: initial page
  polling and manual Refresh radio calls before Start or after Stop do
  **not** add to the history. All capture data remains in RAM in the current
  tab (maximum 24 samples); Clear removes it and resets the baseline.
- A cumulative TX retry delta is shown only for two strictly increasing
  timestamps at most **45 seconds** apart, with the same reported Wi-Fi
  mode, channel and frequency. Counter resets, channel changes, long gaps,
  capture restarts and hidden-tab interruptions invalidate comparison.
  Incomparable intervals are explicitly labelled and excluded rather than
  counted as zero or negative retries. Client counts use observed samples;
  no AP RSSI or interference percentage is inferred.
- A hidden tab suppresses 15-second capture requests, and capture stops
  after source unavailability. Existing data is kept only in that tab;
  the UI provides accessible chart summaries and categorical gap markers.

## Phone switching guardrails

- `can_select:true` is a **temporary capability hint**, not permission.
  Both confirmation clicks now require the same slot to have been observed
  in the past **30 seconds**, the last fetch to be recent, and the tab to
  be visible. Otherwise selection fails closed, disables the old buttons,
  and requests a fresh GET. The previous 10-second two-tap requirement,
  fixed JSON/custom header, one 202-only accepted POST, no automatic retries
  and strict absence of personal phone identifiers are retained.
- Browser page visibility loss cancels pending confirmation and disables
  every selection button until a new inventory response. On response
  invalidation, the UI clears all previously advertised slots and metrics.
  A firmware implementation **still must independently re-check** live
  connection/session generation, permitted slot and safe switching state
  at the time it receives POST. These browser checks do not replace server
  enforcement, and **no live phone switch endpoint exists yet**.

## Independent review fixes for ISSUE-180

The earlier six-feature commit was independently returned for correction
because a stale `can_select` hint could still POST after the user kept a tab
open. Source now enforces a **30-second** freshness fence before **both**
confirmation taps, as well as the 10-second two-tap window, recent source
GET, and visible-tab requirement. Dedicated regression tests cover inventory
expiry specifically **between** taps, a long-open stale page, and a fresh
GET restoring the ability to start a *new* two-tap request. The server must
still independently re-check the current session and slot generation at POST.

The reviewer also requested a real response-size bound. Optional diagnostics
now use an incremental `ReadableStream` reader with a **4,096-byte UTF-8
payload cap** and immediate cancellation when the cap is exceeded. If a
valid Content-Length is advertised above the limit, it is rejected before
reading. Invalid UTF-8 fails closed. For older/mocked transports without
streaming, the existing `response.text()` fallback checks the UTF-8 byte
count after reading. **The client alone cannot protect the device server;
firmware must enforce its independent response/request caps.**

## Verification and release boundary

- Native Node test suite: **77 passed** including strict new comparison,
  reset/gap, radio start/stop and stale/hidden phone selection cases.
- Vite+ type/format/lint: zero warnings; **2 Vitest** tests pass.
- Real compiled Chromium smoke: **320×694, 390×844, 1280×800** CSS
  viewports, plus real simulated source updates, USB/audio counter increase,
  radio capture explicit start, source invalidation/recovery, existing
  redacted export and single deliberate phone-switch POST. No unknown URLs,
  scrolling overflow, external assets or unauthorised device write.
- Full HTML + one JS bundle is **93,026 bytes raw**, **23,415 bytes
  Brotli-11**, **26,958 bytes gzip-9**. Previous six-feature package was
  88,554 raw / 22,292 Brotli / 25,716 gzip: polish and bounded-read review
  fixes together add **1,123 bytes Brotli**.
  No framework runtime or additional software dependencies.

The firmware/backend source worker retains ownership of ISSUE-182. Current
V851SE firmware still does not expose the new optional USB/audio/health/
recovery/phone routes. The UI therefore correctly reports unavailable,
while existing reported USB links, phone sessions and system measurements
continue to work. Source review, authorised publication, firmware data
integration and deliberate target ARM/resource/security testing are separate
release gates, not automatically triggered by this work.
