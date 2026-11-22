# CatPlay WebUI: mobile-first audit and next features

**2026-11-23 AEDT**, ISSUE-108. Source: `admin.html`, `admin.js`, `diagnostics.js` in dashboard-owned checkout. Scope: **browser frontend only; not yet served by device firmware**. Existing firmware HTTP integration remains ISSUE-84, independently owned and not complete as of this audit.

## Audit: before and after

The old UI had a viewport meta tag and a `@media(max-width:660px)` desktop-to-mobile override, but **started with a two-column desktop layout**, lacked in-page navigation and used **39/40px** minimum buttons/inputs. Settings were raw property names in a long unsearchable list; 14px form fonts might trigger iPhone focus zoom. It was **responsive but not mobile-first**.

ISSUE-108 changes:

- **Mobile-first CSS:** one-column baseline from 320px, progressive two-column enhancement at 600px. All panels have a min-width zero shrink boundary and long values break safely.
- **Thumb navigation:** sticky, horizontally scrollable Status / Settings / System / Head unit anchor links, with actual section IDs and no JavaScript dependency. Settings moved directly after status. A keyboard skip link, focus indicators and reduced-motion scroll preference are included.
- **Touch and form accessibility:** minimum 44px links, buttons and inputs; font-size 16px on input/select; proper `<label for>` association with each dynamic property field; screen-reader-friendly existing status announcements; iPhone safe-area padding.
- **Settings filter:** local case-insensitive search across property names (never sent to the firmware); filtering hides existing forms without losing unsaved edits. Explicit Save and the existing typed server-confirmed PUT API remain unchanged.
- **Power usage:** timed status/diagnostic GET polling pauses when the document is backgrounded; manual Refresh still works. No new sockets, services or API routes.

**Host checks:** 33/33 Node tests of settings, viewer, diagnostics and mobile structure pass. A separate isolated **headless Chromium** browser-layout smoke check of the *exact exported HTML* at widths **320, 390, 768 and 1280 CSS pixels** passed: no document horizontal overflow, mobile layout one column, wide layout two, min button height 44px, input font 16px. A 320px screenshot with representative settings cards showed full-width Save buttons and readable long labels. There is a reproducible optional `mobile-viewport-smoke.py` in this directory (requires Playwright/Chromium). These were **layout checks with static HTML and injected representative forms**, not connected backend or iPhone/Safari acceptance. Real iPhone Safari, VoiceOver, focus keyboard appearance, CarPlay-session simultaneous Wi-Fi browsing, and device CPU/RAM still need testing.

## Which features are worth doing next?

| Priority | Feature | What users actually gain | Prerequisite / non-goals |
| --- | --- | --- | --- |
| **P0** | **Working live dashboard on dongle** | Open device address and see truthful status, capabilities, resources and editable settings | Firmware-owner ISSUE-84 static assets/HTTP reader/auth, plus engine writers and target acceptance. No new server. |
| **P1** | **Guided connection troubleshooting** | Distinguish car USB, iPhone session, AP/Wi-Fi and Bluetooth errors; show last failed stage and specific remedy | New bounded state/error events from runtime/radio; can't infer from merely connected sessions. |
| **P1** | **Human-readable settings** | Group by Connection / Display / Audio / Advanced; explanation, units, default and reboot required, validation | Extend typed firmware property metadata beyond raw name/type/value; persist/rollback semantics must be verified. Keep advanced raw property editor available. |
| **P1** | **Share diagnostic summary** | User can capture a single sanitized support report without SSH | New explicit fixed-schema version+status+system+capabilities report, on-demand redacted, bounded to safe size; no Wi-Fi credentials/MFi material, raw HID, full logs or MACs. Browser clipboard support on HTTP/secure contexts needs testing; provide selectable fallback. |
| **P2** | **Connection timeline and performance charts** | Understand intermittent dropouts, RSS/CPU spikes and frame pacing | Bounded 5-10 minute in-memory ring/event counters, samples sourced from correct processes; pause background polling. Avoid flash writes or heavy streaming. |
| **P2** | **Input tester** | Confirm touch/knob/button/gesture support and actual event arrival | Opt-in *counts/type only*, not coordinates/typed input, and never input injection. No driver-attached sensors claimed without proof. |
| **P2** | **Filtered diagnostic logs** | Identify USB/BT/Wi-Fi/kernel/CarPlay failures with timestamps | Bounded on-demand redacted tail, explicit admin authority, no root-command console or unbounded `dmesg`. Audit existing raw key debug messages first. |
| **P3** | **Network and paired device management** | View AP client count/connection quality, possibly change Wi-Fi SSID/password, forget pairings | Firmware radio/pairing owner controls, strong per-device passphrase, restart/safe fallback and real AP/STA testing. Don't break current management access. |
| **P3** | **Firmware update, rollback and recovery** | Safe updates from phone, version comparison, tested recoverability | Hardware boot/FEL/recovery verified, signed/hashed artifacts, progress and rollback gates, administrator access; high consequence. No arbitrary script execution. |

**Recommendation:** Prioritize P0 backend integration and P1 troubleshooting/typed settings, **not** a full desktop-style dashboard or JavaScript framework. The 320px mobile view should remain the reference design. Before adding configuration toggles, ensure the existing firmware `/props` really contains property definitions and preserves edits across reboot; both were unverified upstream. Keep the WebUI small and useful while parked, not an interaction surface intended for use by the driver while moving.

## Screenshot-backed visual polish — ISSUE-113

A separate offline Playwright/Chromium render of `admin.html` with clearly
**simulated** status, setting, system and head-unit data confirms the 390px
phone and 1280px desktop hierarchy and identifies overly tall setting cards.
The phone form now places the **44px Save button next to the field** while
retaining a full-width label and a status/error row. At widths 320/390/768/1280
the compact field/Save layout stays within the viewport; the local name filter
has an explicit `[hidden]` CSS rule (avoids author `display:grid` overriding
the browser's hidden attribute). Browser screenshots are mock previews, not
on-device evidence. The Node mobile tests assert the CSS structure and the
optional Playwright smoke script now checks the actual hidden form style and
can save layout screenshots using `--screenshots DIR`.
