# Actual compiled SPA: offline browser acceptance

**2026-11-23, ISSUE-128, host-only.** The *real Vite+ output* was run in
Playwright 1.56 / Chromium Headless Shell 141 against fully intercepted
`http://catplay.test` requests. No physical device, Wi-Fi association, TCP
listener, external URL, firmware startup, credentials, or production setting
write was involved. All observed status and diagnostics payloads were synthetic.

## Positive browser coverage

All three viewport runs **PASS** using exact `dist/admin.html` plus the
*hashed compiled* `dist/assets/admin-C3KPgVqj.js`, rather than the source
TypeScript entry or manually injected DOM elements:

| Viewport | Observed outcome |
| --- | --- |
| 320×694 | SPA initializes; fresh status renders; locked settings stay disabled; no page overflow |
| 390×844 | Same; touch controls >=44px, setting search input >=16px, sticky nav |
| 1280×800 | Same; responsive desktop layout and no page overflow |

Each run additionally verifies:

- **GET** only for the fixed static asset, `/api/v1/status`, `/props`, and
  the optional system/head-unit diagnostic paths; **all** request routes are
  intercepted and unknown paths/remote origins fail the test.
- `/props` **403** does not expose editable forms or display the untrusted
  response body, and leaves the setting filter disabled.
- Both optional diagnostics **503** present unavailable states rather than
  fabricated measurements.
- A status **503** after Refresh hides the previously successful report;
  a subsequent healthy response restores it. No stale green status remains.
- Screenshots were captured under ignored
  `target/compiled-spa-screenshots/compiled-spa-{320,390,1280}.png` for
  review. They are mock browser screenshots, **not dongle telemetry**.

## Asset parity & tamper tests

The checked-in Python smoke validates all identity/Brotli/gzip bytes against
`dist/asset-manifest.json`. The firmware integration checkout is **read-only**
from the dashboard role: its seven files (six variants + manifest) match the
immutable frontend build **byte-for-byte and by SHA-256**. Five Python
negative/positive tests reject altered Brotli bytes, modified manifests,
missing hashed JS and unexpected extra files. This matches the firmware's
pinned dashboard source `2aef107` (the later engine-only dashboard commit
`cb0e2fc` did not change browser assets).

## Development host setup and limits

DawnHA's minimal Debian 12 development shell initially lacked Chromium
runtime libraries and fonts. To validate the real browser **without any
system package installation**, an isolated Python Playwright environment,
Chromium Headless Shell, Debian shared libraries and a local DejaVu fontconfig
were placed entirely under the ignored CatPlay worktree `target/playwright-smoke`.
The successful run used `PYTHONPATH`, `PLAYWRIGHT_BROWSERS_PATH`,
`LD_LIBRARY_PATH` and `FONTCONFIG_FILE` pointing inside that directory.
The original browser errors caused by missing system dependencies are not SPA
failures; after isolated dependency setup the complete browser smoke passed.

The source-only checks do **not** replace real Safari/iPhone acceptance, target
ARM bundle size/RAM/flash verification, producer UID/tmpfs mounts, secure
administrator enrolment or live CarPlay Wi-Fi coexistence. The firmware WebUI
still remains manual/offline only; property writes must stay **403** until the
separate security review and explicit activation gate.

## Follow-up: status churn and unknown state negatives (ISSUE-132)

The compiled browser test now extends the successful/503/recovery sequence
with a successful **HTTP 200** response containing each of: a 120-second-old
snapshot, a 120-second-future timestamp, an unsupported schema version, an
unexpected root key holding a synthetic marker, and truncated malformed JSON.
**All five** must hide the previously visible report, show a generic unavailable
message (without reflecting untrusted data), and recover on a subsequent
valid snapshot. An otherwise valid status with unknown car/phone link and
unknown display state must render **Unknown**, not "Connected" or "Active".
These tests reuse the *existing pinned Vite+ build*, with no new client runtime
code, binary protocol, server route or firmware pin. Chromium passes at
320×694, 390×844 and 1280×800; all outbound requests stay intercepted and
GET-only. These synthetic tests do not establish live session generation/nonce
semantics or prove a physical V851SE reconnect path.

## WebKit/Safari-engine portability follow-up (ISSUE-141)

The optional real-browser smoke can now run against two Playwright engines:
`--engine chromium` (default) and `--engine webkit`. It checks the **same
compiled Vite+ bundle and identical intercepted API fixtures** at 320/390/1280
CSS-pixel widths; screenshots, if requested, include the engine name.

```bash
# On a standard developer host with Python Playwright and matching browsers:
python3 -m playwright install chromium webkit
python3 compiled-spa-smoke.py --engine chromium
python3 compiled-spa-smoke.py --engine webkit
```

**WebKit verification is blocked on stripped-down DawnHA, not passed.** The
Playwright WebKit 26.0 runtime was installed under the ignored `target/`
directory and its Linux library dependencies extracted privately without
system package installation. The headless WPE and the GTK/Xvfb paths both
launched but failed to create an EGL display (`EGL_SUCCESS`/`EGL_BAD_PARAMETER`)
in this graphics-limited host; the WebKit SPA assertions were **not reached**.
This does **not** establish iPhone Safari compatibility or a WebUI defect.
Run the optional WebKit check on a supported browser development machine,
then separately test actual iOS Safari using the dongle's HTTP origin and
secure enrolment when those integrations become available.

Chromium compiled SPA tests continue to pass unchanged with the new option,
and firmware asset bytes remain pinned and identical. The failed browser
runtime attempt is **not** a reason to change the production SPA or firmware.
