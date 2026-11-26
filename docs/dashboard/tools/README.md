# Latency Lab phase 0: one-iPhone audio-route feasibility (ISSUE-240)

**Source-only research experiment, 25 Nov 2026. Not integrated into production firmware, and not validated with an iPhone or V851SE.**

The three `latency-route-probe.*` static assets form an independent web page
with no application libraries, API calls, persistent data, recordings, external
fonts/scripts, analytics or service worker. Its content security policy forbids
`connect-src` and limits JS/CSS to same-origin static files. This is not an
acoustic latency measurement tool: it determines whether a *human observer*
can still hear a web test tone through the car speakers after Safari opens an
iPhone microphone stream. It cannot verify microphone origin, input routing,
absolute latency or CarPlay-path timing by itself.

The source [one-iPhone prior-art report](../LATENCY-LAB-ONE-IPHONE-PRIOR-ART.md)
explains why the simple route check is a gating experiment before adapting
MIT MLS correlation code. WebKit microphone acquisition can change the iOS
output route. Audio-session changes can interrupt radio, Siri, telephone
calls, navigation or ongoing CarPlay playback. **Use only when safely parked,
with no active call or important audio.** The page never modifies
`navigator.audioSession`, Bluetooth devices, CarPlay protocol or firmware.

## Running locally

Serve the directory from a **trusted HTTPS origin** accessible to the iPhone,
then open `/tools/latency-route-probe.html` in Safari and connect CarPlay. A
plain dongle IP such as `http://192.168.50.1` does not qualify for microphone
permissions; phone-local `http://localhost` is a browser-secure exception but
cannot point to DawnHA or another machine. Static HTTPS may be served by an
existing developer reverse proxy with a certificate actually trusted on the
iPhone; do not expose the page publicly or bypass certificate errors. This
research task deliberately does **not** configure a tunnel, DNS, reverse proxy
or modify any dongle listener. A mobile phone must have enough physical
separation from the head-unit speaker to hear which output is active.

1. Connect CarPlay while parked, and confirm the safety checkbox. Tap **Play
   test tone**, then explicitly report **Car speakers**, **iPhone**, or
   **Didn't hear/unsure**. The page cannot silently assert the output route.
2. Only if the first tone came from the car, tap **Request microphone**. iOS
   may ask permission and reroute output, and the input could be the *vehicle*
   microphone rather than the handset's built-in mic. The page displays only
   transient mic activity (not proof of microphone identity).
3. Tap **Play while microphone is active**, then report where the second tone
   was heard. The browser releases the microphone immediately after playback
   and closes all its audio contexts. If the tone moved to the phone, mark
   the CarPlay+Safari duplex path **unproven/disrupted**, not a usable latency
   measurement. Even if both tones are car-bound, do not yet claim that the
   input is the iPhone mic or that cross-correlation will work.
4. **Stop / clear all media** is always available. Unchecking the parked
   confirmation, hiding the tab or leaving the page also stops media. A
   15-second capture limit prevents lingering mic access. Pending permission
   results after Stop are discarded and their tracks stopped.

The short synthesized sine tone is 660 Hz, ~350 ms, with 25 ms fade-in/fade-out
and 0.045 peak Web Audio gain. It is intentionally quiet but speaker volume is
still user-controlled. `echoCancellation`, `noiseSuppression`, and
`autoGainControl` are **requested** off, not assumed honoured. This test is a
qualitative routing probe, not a timing test.

## Proven vs not proven

**Offline verified:** no recording/files/uploads/hidden capture, no media
access until explicit parked consent and button presses; strict secure-origin
gate; audio context unlock in the original permission click activation;
stream cleanup after playback/permission denial/stop, delayed permission
resolution, 15-second capture timeout, 3.5-second AudioContext activation
timeout, page hide and track ended (including tracks ending before audio
activation finishes); user-observed route label and no inferred
latency; responsive Chromium at 320/390/1280px and no outgoing network
requests beyond these three static assets. **18 dedicated Node tests**, **118
Node tests across the dashboard**, 2 Vitest, strict type/lint/format, SHA
asset-integrity and 5 tamper tests, plus three viewport browser smoke tests
passed. All media APIs were synthetic Playwright mocks for acceptance;
**no real browser microphone or speaker was used**.

**Independent review correction (25 Nov 2026):** an audio track can end
while WebKit's resumed `AudioContext` is still pending. The probe now
registers `ended` immediately after permission, checks track `readyState`
before/after activation and the second tone, stops even silently ended
streams and attaches the audio activation promise's rejection handler
before waiting for microphone permission. Four new regressions prove no
false `micReady` result and no leaked tracks/contexts. These are synthetic
host tests, not proof of iOS route behavior.

**Not validated:** Safari/WebKit native mic permissions, `AudioContext`/
`getUserMedia` simultaneous use, physical speaker/handset routing, which
microphone the OS selects, actual car output, real volume and timing. These
require a separate explicit parked user-run experiment. Results are not
stored, so a user who wants an audit can transcribe the text manually.

Host checks:

```sh
node --test docs/dashboard/latency-route-probe.test.cjs
# Uses existing dev-host Python Playwright installation:
python3 docs/dashboard/tools/latency-route-probe-smoke.py
```

**No production firmware or SPA packaging**: the standalone HTML, CSS and JS
files are intentionally absent from `dist/` and `/run/catplay`; there is no
new firmware endpoint. Do not repin target assets based on this source-only
experiment.

## Optional firmware integration (ISSUE-335)

Build an independent immutable bundle, separate from the two-asset admin SPA:

```sh
node scripts/package-latency-probe.mjs /path/to/new/output-directory
```

Run from docs/dashboard using the pinned Node toolchain. Output contains
three exact static files, their Brotli/gzip variants, and
latency-probe-manifest.json. The packager refuses existing directories and
rejects changes to the reviewed JS/CSS byte hashes. Only the HTML footer
was updated to remove the obsolete standalone-only hosting claim and a
documentation link that is not part of the embedded allowlist.

Firmware contract: explicitly allow GET/HEAD (if supported by the existing
server) at /tools/latency-route-probe.html, .js and .css; use exact fixed
paths, correct MIME types, no-store for stable names, existing Host/Origin
gates and the page's stricter no-connect CSP. No directory listing, wildcard
filesystem access, proxy, microphone service, API endpoints or runtime
compression. Keep the existing dashboard asset selector and manifest
independent. Do not publish this page externally or disable existing
browser security headers for the main dashboard. An optional link from the
admin audio panel can be added with the actual firmware route wiring, not
before it exists.

The existing dongle HTTP origin intentionally disables all media controls.
A working embedded microphone test requires a separately verified trusted
HTTPS origin accessible on the phone while connected to CarPlay. Serving
the three files via the existing private Tailscale test page is sufficient
to test the audio-route hypothesis now; it does not prove the firmware
HTTP delivery path, actual microphone source, timing, or ARM compatibility.
No embedded certificate/private key, self-signed exception, DNS hijacking,
or public Funnel. Target route integration and any device deployment belong
to the firmware integration and exclusive NAND bring-up owners.
