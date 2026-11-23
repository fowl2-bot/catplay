# CatPlay WebUI product polish — ISSUE-145

**2026-11-23. Development-only, not a live dongle release.** User direction:
make the local console much more useful, visually polished and fast, rather
than spend further cycles on WebKit setup. All new features use the **existing
strict same-origin endpoints** and browser-only code; there are no new daemon
features, firmware routes, web frameworks, tracking scripts, images, fonts,
external CDNs or dongle-side compression tasks.

## Features implemented

| Feature | Useful behaviour | Grounding and safety |
| --- | --- | --- |
| **Redesigned console** | Calm dark/mint visual theme, compact rounded responsive cards, sticky thumb-sized navigation, explicit active section, iPhone safe areas, keyboard focus, readable 16px inputs | Plain HTML/CSS/vanilla JS, no new runtime dependencies |
| **Connection path** | Four visible stages: engine, head-unit USB, phone session and observed display activity | Derived solely from validated `status-v1`; unknown remains unknown, active alternate display is treated as observed even if main inactive |
| **Next-step guidance** | Gives first relevant check for reported engine/USB/phone/display trouble; never claims a pairing action was taken | Does not infer car motion/parked/GPS/speed, never auto-restarts or changes a setting |
| **Recent activity** | Up to 12 stage changes or status feed lost/restored events observed **in this browser tab**; collapsible, with capture time | Only known stage labels; memory-only, no persistent logs, identifiers or backend writes; polling pauses when hidden |
| **Technical details drawer** | Keep the information-rich existing six status panels while reducing mobile scrolling | HTML `<details>`, no extra GETs |
| **Safe support report** | One click to download redacted JSON on ordinary local HTTP, even without Clipboard API; includes available status, system counters and head-unit capabilities | Three fixed, bounded GETs **only after click**; strict DTO validation and freshness checks; excludes revision/board identifiers, raw logs, error bodies, credentials and device IDs; no upload/storage |
| **More trustworthy settings** | Current 403 shows an explanatory locked panel, hiding non-functional controls; when enrolled, friendly property labels with original technical keys, changed-only filter, unsaved-change count, per-field dirty styling and Save, no-op Save skips PUT | All data checked with existing bounds; *only explicit per-field Save* may PUT; Reload requires a second click to discard edits; failed write reverts to last confirmed value |
| **Memory overview** | Progress gauge shows estimated system memory in use next to true byte counters | Only displayed when system diagnostics provide coherent known total+available bytes; never invents CPU percentage |
| **Refresh all** | Refreshes status plus optional system/head-unit diagnostics together | User-click only; GET-only; does not reload or discard settings |

## Browser and privacy evidence

- 44 Node tests and two Vitest tests pass in source, plus Vite+ lint/format/type checks.
- Real Chromium executes the **compiled SPA** at 320, 390 and 1280 CSS pixels, checking status stages, collapsed technical details, navigation, manual download containing no sensitive fields, 403 disabled settings, simulated editable settings with exactly **one explicit PUT**, changed-only filter and two-click unsaved reload; synthetic valid system/head-unit panels including a 50% memory gauge, invalid diagnostics clearing, all status error/reconnect states, no unexpected origin/method and no horizontal overflow.
- The browser test saves clearly simulated overview and editable-settings examples at `target/issue145-chromium/` (ignored). They are **not actual firmware status or iPhone Safari acceptance**.
- Sample status is synthetic; current firmware integration still denies writes with 403 until secure administrator enrolment. No server-side authentication, restart, recovery or AP network changes are part of this UI work.

## Compiled size budget

Previous ISSUE-119 two-asset baseline **26,811 bytes raw; 8,014 bytes Brotli-11; 9,296 bytes gzip-9**.

Current product polish Vite+ build: **47,241 bytes raw, 13,183 bytes Brotli-11, 15,237 bytes gzip-9** (HTML + hashed JS, no extra image/font/framework).

This is an increase of **5,169 bytes Brotli** for the above features. That is a conscious tradeoff: all compression is off-device, and the firmware can directly serve immutable precompressed bytes. Optional gzip/identity fallback remains necessary for ordinary local HTTP clients. The manifest SHA-256, Brotli/gzip decompression and Vite+ static bundle test all pass.

**Important:** The firmware owns a separately pinned **older** dashboard snapshot at source `2aef107`. The new built `dist/` manifest differs intentionally and is not pushed to the firmware branch. Its integration owner must independently review, re-pin and rerun target/security checks before serving the new UI. Source-only checks do not prove 64 MiB target memory, on-device WebUI availability or actual iOS Safari compatibility.

## Next high-value work, requiring backend evidence

1. **Secure administrator enrolment** — the existing firmware currently returns 403 for property writes. A frontend login control alone would not be security; the server owner must implement and verify auth, CSRF/Origin and transport gates first.
2. **Target-safe diagnostic snapshots** — once endpoints are live, provide clear firmware/kernel/startup version and *bounded, sanitized* failure categories, not raw logs or secret-bearing identifiers.
3. **True connectivity timeline** — opt-in, bounded producer-side state transitions (with reliable generation/age), distinguishing phone/USB/Wi-Fi without assuming unknown means failure; the current timeline is browser-tab-local only.
4. **Performance history and recovery actions** — only after CPU/RAM/flash budget on actual ARM dongle and safe auth/reboot/recovery preconditions. Avoid speculative throughput, moving/parked detection and undocumented commands.

The route and security owners should own those APIs; this task deliberately does not add endpoints the dongle cannot provide.
