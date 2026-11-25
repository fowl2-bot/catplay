# CatPlay current-observation visual diagnostics — ISSUE-184

**24 November 2026. Offline source-only UI polish; no V851SE deployment.**

The user selected the USB microscope, audio cockpit, Wi-Fi performance,
device health, read-only recovery and anonymous phone management. This
small follow-up makes the existing six screens easier to scan and inspect
without inventing device measurements or adding any new backend API.

## Visual evidence panels

The USB, audio, health and boot/recovery panels now each show four
compact, responsive observation tiles **only after a fresh strictly
validated, actual firmware DTO** has been read. They use plain DOM
textContent, not HTML/DOM injection. They are **current observations**, not
an inferred state-machine history or a guarantee that earlier phases
succeeded. Values retain the original strict enum/null contract.

- **USB:** reported controller role, **current** enumeration state, observed
  speed and VBUS indication. A green *Configured* reflects only the
  enumeration value; an unknown/disconnected phone session may remain.
  Failed enumeration gets an explicit error border, not a guessed cause.
- **Audio:** reported active/stalled stream, playback route, microphone
  route and ducking state. No raw audio, microphone recordings, route
  control, format inference or phone identity.
- **Health:** reported SoC temperature, watchdog status, last boot cause,
  service restart counter. No computed "healthy" grade, inferred CPU
  temperature, thermal threshold or boot reason.
- **Recovery:** reported active slot, fallback slot, image integrity and
  observed recovery-test evidence. **No status card constitutes proof of
  FEL, boot-ROM recovery or safe flashing.** No action button is present.

All tiles are removed on a missing, stale, invalid or unavailable endpoint.
Their original detailed metrics and explanatory footnotes remain below.
Phone slots are ordered by anonymous reported priority, with exact slot
numbers preserved for any explicitly advertised, guarded switch request;
no MAC, phone name or stable ID is shown.

## Accessible source-specific Wi-Fi sample ledger

An expandable **Observed sample details** table supplements the existing
mini-graphs. It uses no extra HTTP requests or browser storage and shares
the same maximum **24 samples** captured only after the user presses
**Start 15s capture** in the visible tab. Each sample row includes:

- Source-provided UTC timestamp (shown HH:MM:SSZ).
- Source-reported associated client count, or **Unknown**.
- Nonnegative cumulative TX retry **change** only for two comparable
  measurements; otherwise **Not comparable**, never a fabricated zero.
- Evidence note: **New comparison baseline**, **Comparable interval**,
  **Counter reset**, **Radio configuration changed**, **Sampling gap >45s**,
  or **Retry counters unavailable**.

The newest measured sample appears first. When the tab is hidden, the
measurement source fails, capture stops, the radio/channel changes or
retry counters reset, the existing comparison fence remains in force;
never infer interference percentages or AP receive RSSI. Stop does not
silently delete prior tab-local samples; Clear does.

## Accessibility, size and verification

Four observation tiles collapse from four columns at wider widths to two
columns on phones. The Wi-Fi table is horizontally scrollable **inside its
own panel**, retaining accessible column labels without extending page
width. Its table and chart share the same in-memory 24-entry bound.

- **81 Node tests passed**, covering present/unknown/failed evidence,
  stale visual clearing, anonymous priority ordering and the bounded radio
  ledger with reset/channel-change reasons.
- **2 Vitest tests passed**; Vite+ strict formatting/type/lint passed with
  no warnings. Five asset-tampering tests and both compressed asset hash
  round-trip checks passed.
- Actual compiled Chromium smoke passed at **320×694, 390×844 and
  1280×800 CSS pixels**. It checks all source-backed tiles, read-only boot
  view, ledger, data-invalidation clearing, no unexpected network paths,
  no horizontal page overflow and touch-target size.
- One HTML + one hashed JS bundle: **97,870 bytes raw; 24,418 bytes
  Brotli-11; 28,068 bytes gzip-9**. Increase from previous source-only
  six-tool polish (23,415 Brotli): **1,003 bytes**. Still no framework,
  third-party fonts, external assets or new hardware service.

**Deployment remains separate.** The firmware integration worker owns
real source instrumentation (ISSUE-182), which is not part of this UI
commit. Missing optional endpoints display *Unavailable*; browser visuals
must not be treated as evidence that unimplemented hardware sources exist.
Do not re-pin or enable the newer SPA on the dongle without the firmware
owner's approved ARM, boot/recovery, UID/security and resource tests.
