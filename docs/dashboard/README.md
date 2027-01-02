# CatPlay runtime status for dashboard consumers

Branch: `work/catplay-dashboard`; baseline engine `490b7a9ebc4ba6cf2bd4a2a8fb9935130ef7a960`.
This implements the runtime side of the experimental v1 contract originally
published in meta-orchestrator `ba20a54`, copied verbatim as `status-v1.schema.json`.

## Consumer API

`Main::status_reader()` returns a cloneable, read-only `StatusReader`. Call
`read(max_age)` to obtain an immutable snapshot plus monotonic `Freshness`.
`StatusRead::to_json()` emits the v1 snapshot; serialization happens after
releasing the state mutex. No listener, route, server, configuration write,
reboot or firmware operation is added. The existing application start/loop
remains the producer. An embedding dashboard should clone the reader before
running that loop and poll without blocking it:

```rust,ignore
let reader = main.status_reader();
let status = reader.read(std::time::Duration::from_secs(60));
// Display stale separately, even if last observed link state was connected.
let json = status.to_json()?;
```

This is the runtime foundation for a dashboard, not a browser UI deployment.
A consumer/transport must be selected and reviewed separately. The library
binary already observes state; external processes have no new access path.

## What is actually observed

| Field | Evidence and semantics |
| --- | --- |
| `source.availability` | Unknown until observation, available while engine reports, unavailable when Main is dropped. Not a physical dongle-health verdict. |
| `car_usb` | USB CarPlay transmitter state: absent accessory/disconnected, invitation/bootstrap/connecting, ready or transmitting/connected, transport error/unavailable. It is a control-session observation, not electrical USB enumeration proof. |
| `phone_session` | Invitation attempts/connecting, actual CarManager peer/connected, explicit peer teardown/disconnected. A fresh invitation can legitimately follow disconnect. No peer identity is exported. |
| `displays.main` | Actual accessory screen stream/active (may be overlay), pending SETUP/negotiated, otherwise inactive. It does not claim that iPhone video is visible or offer a fullscreen control. |
| `displays.alternate` | Actual alt-screen SETUP/negotiated, retained stream/active, no stream/inactive; unsupported when feature negotiation excludes altScreen. Independent of main-screen activity. |
| `displays.negotiated` | Car display information for the session; out-of-contract numeric values become null. Cleared on car disconnect. |
| `bluetooth`, `wifi`, `platform`, `acceptance` | Unknown/null: startup configuration or a working video stream does not prove radio connectivity, actual board identity, target artifact validation, root-media correctness or recovery. |
| `last_error` | Fixed enum codes only. No formatted underlying errors, configuration objects, PIN, MAC, UUID, SSID, password, MFi material or log lines. Last fault persists until a new car session. |

The publisher keeps one latest snapshot, not an event queue. A short mutex
protects fixed-size fields and timestamp strings; reader serialization is
outside that lock. Each car session has a generation; old detached tasks and
old Drop handlers cannot rewrite a newer session. Transport loss invalidates
the current session. Source shutdown ignores late producer events. Polling
does not refresh observation age. Freshness uses monotonic time. Wall-clock
rollback cannot leave transition time after capture; an unrepresentable wall
clock makes JSON encoding fail rather than produce an invalid v1 timestamp.
Build revision is null unless a 40-hex `CATPLAY_ENGINE_REVISION` is supplied at
compile time. Firmware and physical acceptance are never inferred.

## Native host verification

Use a native Rust toolchain and the existing C2A native dependencies. DawnHA
has `/data/workspace/v851se-runtime-tooling/native-host-env.sh`; source that
private script when running there, then override CARGO_TARGET_DIR to this
checkout's own `target`. Do not use or modify the kernel/Yocto build cache.

```bash
export CARGO_TARGET_DIR="$PWD/target"
export CATPLAY_STATUS_FIXTURE_DIR="$PWD/target/status-fixtures"
cargo test --locked -j1 -p catplay_c2a --lib --no-default-features
python3 docs/dashboard/validate_snapshots.py target/status-fixtures \
  --host-validator /data/workspace/meta-orchestrator/tools/catplay_status.py
cargo check --locked -j1 -p catplay_c2a --bins --no-default-features
```

The native suite exercises the original C2A behavior plus status lifecycle,
late sessions, clock/age, concurrency, capability sanitization and closed
error serialization. Nine native fixture scenarios pass both the copied
JSON schema and original Python validator with explicit expected states and
secret-field rejection. Python requires jsonschema. This is host evidence;
no current ARM target binary, device performance or on-device behavior has
been measured. RSS/CPU/latency and deployed firmware acceptance remain
integration/hardware work. Existing UI tests generate `test.h264` and
`test.png`; keep those out of the source commit.

## Offline diagnostic viewer (ISSUE-64)

Open [`viewer.html`](viewer.html) **directly as a local file** in a browser.
Use the file picker to select a CatPlay status-v1 JSON snapshot, or paste JSON
and select **Inspect JSON**. [`sample-status-v1.json`](sample-status-v1.json)
is a deliberately old, clearly **stale** demo: opening it must not appear to
show a currently connected device. The browser uses local time and marks
snapshots over 60 seconds old stale; clock skew is distinct from staleness.
The viewer updates its age/status without fetching new data.

`viewer.js` performs strict allowlist validation before rendering text nodes,
with a 16 KiB input limit. It rejects unexpected keys and arbitrary error
bodies. The page has a restrictive CSP, no network calls, credentials,
background storage, configuration writes or device controls. It does not
connect to the engine, deliver real-time events or claim that firmware,
recovery, radio or board state has been independently established. Loading a
file is explicit; source availability and link state are shown separately.

The static viewer is only a **consumer prototype**, not a deployed browser
service or in-car overlay. A subsequent transport/authentication and UI
integration decision is required for live monitoring. Local `file://`
JavaScript compatibility needs actual browser smoke testing; this milestone
has **Node/host model and DOM-mock test evidence**, not an interactive browser
or real-device acceptance claim.

```bash
node --test docs/dashboard/viewer.test.cjs
```

The viewer has no npm dependencies. The checked-in sample is validated against
`status-v1.schema.json` and the independent host validator; nine native Rust
fixture scenarios additionally passed the JavaScript v1 validator. Runtime
sources and `viewer.html` share a Git checkout, but there is no runtime HTML
injection or new listener.

## Live admin UI integration proposal (ISSUE-75)

See [ADMIN-UI-INTEGRATION.md](ADMIN-UI-INTEGRATION.md) for a **review-gated,
offline** integration contract: existing firmware property HTTP server, a bounded
status-v1 IPC snapshot bridge from the separate `c2a` engine, hardening of
existing unauthenticated settings routes before enabling any listener,
read-only status API/UX behavior plus the user-approved writable property settings client; privileged maintenance remains separately gated.
This is **not a deployed feature or approval to open a network port**. For
upstream/source reuse and licensing context, see
[PRIOR-ART-2026-11-23.md](PRIOR-ART-2026-11-23.md).

## Write-capable firmware WebUI client (ISSUE-79)

[`admin.html`](admin.html) and [`admin.js`](admin.js) are a phone-friendly
**same-origin** client for the firmware's **existing** property service.
`GET /props` supplies typed definitions/values, and a user's **Save** action
sends `PUT /prop/{name}` containing the new plain-text value. The firmware
returns its canonical value; failed writes restore the prior confirmed value.
The client supports bool, enum, int and string settings with strict size,
character and range validation; it never writes automatically or allows an
arbitrary destination URL. `GET /api/v1/status` is optional until a firmware
status bridge is deployed; the UI shows unavailable rather than invented live
data. It reuses `viewer.js`'s strict status-v1 validation/rendering.

**Not deployed:** Opening `admin.html` as a local `file://` document will not
connect to a dongle. The HTML/JS must be served from the **same origin as the
firmware HTTP endpoints** by the firmware integration owner. The upstream
server currently has no independent authentication for property writes, and
`GET /props` may expose settings values. The existing property definitions
file is not present in the inspected upstream tree; a blank settings view is
therefore expected until firmware supplies definitions. Successful writes are
not proven persistent across device reboots (`/tmp/carlinkit-props.tsv`).

Offline host test (no network or dongle):

```bash
node --test docs/dashboard/admin.test.cjs docs/dashboard/viewer.test.cjs
```

## Atomic runtime status file exporter (ISSUE-82)

An **opt-in Rust library module**, `c2a/catplay_c2a/src/status_export.rs`,
implements `StatusFileExporter::new(reader, private_dir, max_age)` and
`publish_once()`: it snapshots the existing redacted status-v1 reader, rejects
stale/invalid/oversized content, writes to an exclusive 0600 same-directory
temporary file and renames atomically to `status-v1.json`. The directory must
be absolute, private (0700), owned by the current process and pre-created by
the caller. Tests cover stale data, permissions, symlinks, simultaneous
readers/writers and JSON integrity.

**Still not live:** This module is compiled but neither instantiated nor
called by `Main`, and has no timer, HTTP listener, boot script or directory
creation. The firmware owner must select a real tmpfs directory, a safe
producer cadence, reader UID/group permissions, timestamp validation and
status HTTP route before shipping it. Stale files are not automatically
deleted; the HTTP reader must reject their `captured_at`. On crash the last
file may remain, so do not treat existence as liveness.

```bash
cargo test --locked -j1 -p catplay_c2a --lib --no-default-features status_export
```

## Extended diagnostics source inventory (ISSUE-83)

See [DIAGNOSTICS-INVENTORY-2026-11-23.md](DIAGNOSTICS-INVENTORY-2026-11-23.md)
for verified head-unit display/HID/gesture capability fields, distinction from
actual vehicle sensor readings, Linux RAM/CPU/uptime/thermal sources, safe
bounded kernel/application logs, and the proposed independent diagnostic JSON
endpoints. This is an **offline source audit**, not a running diagnostics API.

## Opt-in Linux system diagnostics collector (ISSUE-85)

`c2a/catplay_c2a/src/system_diagnostics.rs` implements on-demand, bounded,
read-only `/proc` parsing for system memory/swap, CatPlay-process resident/peak
memory, uptime and 1/5/15-minute **load averages**. Its DTO is separate from
strict `status-v1` and produces `null` when a field cannot be observed. It does
**not** run, poll or expose a new HTTP service until called by an authorised
future runtime/firmware integration. Test with:

```bash
cargo test --locked -j1 -p catplay_c2a --lib --no-default-features system_diagnostics
```

## Sanitized head-unit input and feature observations (ISSUE-96)

A separate `HeadUnitDiagnosticsV1` DTO in
`c2a/catplay_c2a/src/headunit_diagnostics.rs` now captures real cached
car `/info` display/input capabilities. The CatPlay session publishes them
with generation guards and clears them when the car disconnects; iPhone
feature negotiation is recorded **separately**, and cleared on phone
teardown. `Main::status_reader().read_headunit(max_age)` is an opt-in
read-only accessor. No WebUI route is wired yet: the firmware integration owner
must decide the bounded IPC handoff for `/api/v1/diagnostics/headunit`. The
strict `status-v1.json` schema remains unchanged. Only fixed booleans, bounded
numbers, input type, counts and timestamps are exported; no device IDs, raw
HID descriptors, gestures, vehicle sensor readings or pairing material.

## Stale data: kept and labelled (ISSUE-1161)

Age never removes a valid observation. It stays on screen and in the support
report, labelled stale. This replaces the older "expire", "clear" and "fail
closed" wording about age and failed reads in the sections below.

**Panels.** Status, system, head unit, audio pipeline, the deep panels, Wi-Fi
and firmware show `Stale (last seen Xs ago)` with the failure reason, and are
greyed (`data-stale`), after expiry, a failed or invalid read, or a hidden or
paused tab. A HTTP 403 still clears the panel and evicts that route's retained
observation from page memory. An export that gets a 403 omits the section and
never falls back to an earlier reading. Turning `allow_log_export` off evicts
retained logs. A panel that never had a valid
reading shows unavailable. Stale status gives neutral overview tones and no
"OK" in the guided check. The activity recorder, phone identifiers, glitch
timeline and radio history take current data only.

**Support report.** `report_version` stays 1 and section payloads keep their
shapes. A new `freshness.<section>` object carries `observed_at`,
`observed_age_ms`, `stale` and `source` (`current_response` or `page_memory`).
`stale` is true for `page_memory`, or when the age exceeds 60 s (10 s for
`audio_pipeline`). `headunit` also has `observed_age_ms`, `stale`, `source`,
`hid_devices_truncated` and `displays_truncated` inline. Timestamps more than
5 s in the future are rejected. Sections the user opted out of stay empty.
`events` and `actions` have no age check.

Retention is page memory only: a reload, or a value that no poll or export ever
received, leaves nothing to include. The head-unit `observed_at` is the
engine's `car_observed_at`, which its heartbeat refreshes during a car session.

Physical display size and HID input kinds are not exported. Firmware validates
`headunit-v1.json` with `deny_unknown_fields`, so adding `physical_width_mm`,
`physical_height_mm` or `hid_input_kinds` needs a firmware validator that
accepts them first, then the engine and this UI.

The phone identifiers reveal, control and quick-action gating, and latency lab
results still expire.

## Optional System and Head-unit browser panels (ISSUE-98)

`admin.html` now loads dependency-free `diagnostics.js`. The **System** panel
consumes an optional same-origin `GET /api/v1/diagnostics/system` showing RAM,
swap, CatPlay process RSS/peak, uptime, and load averages (not CPU %). The
**Head-unit** panel consumes `GET /api/v1/diagnostics/headunit` with sanitized
display, knob/touch/touchpad flags and car-enabled versus iPhone-negotiated
features. Both validate a strict, bounded JSON shape and render exclusively
with text nodes, never raw HID descriptors or identifiers. Both are read-only
and preserve the already implemented explicit settings Save/PUT controls.

If the firmware route is missing/invalid, System or Head-unit shows **Unavailable**
rather than fake measurements. System and head-unit values older than 60
seconds are shown labelled stale; head-unit handshake capture time is shown without misrepresenting
it as continuously sampled vehicle sensor telemetry. Neither endpoint is
installed in the firmware yet. Backend integration and actual iPhone/Safari
validation remain separate work. Tests:

```bash
node --test docs/dashboard/diagnostics.test.cjs docs/dashboard/admin.test.cjs docs/dashboard/viewer.test.cjs
```

## Mobile-first admin UX and roadmap (ISSUE-108)

The admin page now uses a **320px-first one-column layout**, accessible
section navigation and 44px touch targets. Desktop/tablet layout is a
progressive enhancement. Raw property settings have a local name filter that
preserves unsaved values, and backgrounded pages suspend automatic diagnostic
polls. Existing explicit Save and redacted diagnostics remain unchanged.
See [MOBILE-UX-AND-ROADMAP-2026-11-23.md](MOBILE-UX-AND-ROADMAP-2026-11-23.md)
for the source audit, browser test evidence, Safari limitations and a
backend-gated feature backlog. Source-only layout smoke tests can be run with
Python Playwright/Chromium using `mobile-viewport-smoke.py`; Node-only checks
have no browser dependency:

```bash
node --test docs/dashboard/mobile.test.cjs docs/dashboard/admin.test.cjs docs/dashboard/diagnostics.test.cjs docs/dashboard/viewer.test.cjs
```

## Screenshot-backed visual polish (ISSUE-113)

The 390px and desktop Chromium captures prompted a more compact mobile
property editor: label above, input + 44px Save beside it, and an independently
wrapped result message below. Explicit `[hidden]` CSS ensures filtering
really hides rows in browsers, not only in DOM tests. To reproduce static
layout screenshots without a live dongle, with optional Playwright installed:

```bash
python3 docs/dashboard/mobile-viewport-smoke.py --screenshots /tmp/catplay-admin-layouts
```

Screenshots with simulated runtime/setting values are illustrative and must
**not** be interpreted as evidence of live firmware connectivity. The actual
WebUI is still static HTML + embedded CSS + vanilla JS (no TypeScript,
React, Angular, Vue or frontend build); the existing firmware's minimal
property HTML is generated independently in Rust and has not been replaced.

## Vite+ static production build and compression (ISSUE-119)

The firmware-hosted SPA now builds **off device** with pinned Vite+ 1.7.0,
Vite/Rolldown, TypeScript entry, Oxlint/Oxfmt/type-check and Vitest. The
existing UI runtime remains framework-free vanilla JS. `pnpm run build`
emits static minified `dist/` assets and `scripts/precompress.mjs` generates
Brotli-11, gzip-9 and identity variants with a SHA-256/MIME/size manifest.
The firmware must not run Node or recompress responses; it will need fixed
static routes and Accept-Encoding negotiation under its own integration task.
The browser shows **Settings locked** when the firmware returns 403; secure
admin enrollment is not implemented by the SPA. A reproducible CBOR/JSON
benchmark shows binary saves only a few bytes over compressed status JSON,
so status-v1 remains JSON for now. See
[BUILD-PIPELINE-2026-11-23.md](BUILD-PIPELINE-2026-11-23.md)
for measured sizes, developer commands, security gates and the HTTP fallback
contract. `dist/` and `node_modules/` are ignored and **not committed**.

## CPU/RAM serialization benchmark (ISSUE-122)

See [SERIALIZATION-CPU-RAM-2026-11-23.md](SERIALIZATION-CPU-RAM-2026-11-23.md)
for a **native-host, dev-profile** comparison of existing JSON encoding,
reusable/fixed buffer JSON and Postcard, with allocation/reallocation counts.
The opt-in `StatusFileExporter` now encodes strict status-v1 JSON into a
1-KiB-capacity Vec via `StatusRead::write_json`, avoiding intermediate String
construction and reducing buffer allocations while retaining every existing
schema/atomic-write/freshness gate. The only new Postcard dependency is
**dev-only** for the benchmark example; no browser protocol or firmware
changes. This does not prove ARM/V851SE speed or live deployment readiness.

## Compiled SPA browser acceptance and firmware pin (ISSUE-128)

`compiled-spa-smoke.py` checks the **actual generated `dist/admin.html` and
hashed JavaScript**, not the uncompiled TypeScript entry. It verifies the
SHA-256/length manifest for all six identity/Brotli/gzip assets and can check
read-only byte-for-byte parity with the firmware owner's pinned copy. Its
optional Playwright/Chromium phase intercepts *every* browser request
locally, supplying a synthetic fresh `status-v1` payload, explicit 403 locked
settings and unavailable diagnostics; it verifies mobile/desktop layout,
read-only requests, safe rendering and 503 status recovery. It does **not**
start an HTTP listener, connect to hardware, or use a real device status.

```bash
# First build with Node >=22.18 and pinned Vite+.
pnpm install --frozen-lockfile && pnpm run build
python3 -m unittest compiled_spa_assets_test.py
python3 compiled-spa-smoke.py --check-assets-only
# Optional browser phase on a developer machine with Playwright + Chromium:
python3 compiled-spa-smoke.py --screenshots /tmp/catplay-offline-screenshots
# On the existing shared development host, firmware copy parity is read-only:
python3 compiled-spa-smoke.py --check-assets-only \
  --firmware-assets /data/workspace/v851se-integration-20261121-reviewed/meta-carlinkit/recipes-bsp/carlinkit-otalib/src/web/assets
```

The Playwright dependency and browser install are development-only, never
embedded in firmware. On stripped-down DawnHA shell images the browser may
be unavailable due to system library dependencies; the checksum and Python
negative tests work without Chromium. **The firmware copy remains pinned to
ISSUE-119 source `2aef107`; any future bundle change requires explicit
firmware owner re-pin and fresh target/security acceptance**, not an implicit
asset replacement.


### Compiled SPA acceptance result (ISSUE-128)

The actual bundled HTML and JS were exercised in isolated Chromium at
**320, 390, and 1280 CSS-pixel widths** with fully intercepted mock endpoints:
redacted fresh status, locked 403 settings, unavailable 503 diagnostics,
503 report clearing/recovery, request allowlist, input/touch accessibility and
no page overflow all passed. The immutable frontend asset manifest matched
all six firmware-embedded variants byte-for-byte and by SHA-256. Five Python
asset-integrity tests catch tampering and missing/extra assets. See
[COMPILED-SPA-ACCEPTANCE-2026-11-23.md](COMPILED-SPA-ACCEPTANCE-2026-11-23.md)
for the exact test scope and host-only limitations. The browser environment
was installed only under the gitignored `target/` tree; **no firmware release,
dongle or host system package change occurred**.


### Reconnect and stale-state negative cases (ISSUE-132)

The compiled SPA browser smoke also rejects **200 OK** responses with stale
or future timestamps, invalid version, injected unknown fields or truncated
JSON; it must keep the prior report labelled stale and recover on the next valid
snapshot. Unknown
link/display capabilities remain explicitly unknown. No new backend/SPA source
change, firmware asset re-pin or runtime dependency is necessary.


### Optimised codec CPU/heap follow-up (ISSUE-136)

The host-only `scripts/run-status-codec-bench.py` extracts the **actual
engine status DTO declarations** and runs the Rust benchmark in an isolated,
optimised, size-profile Cargo build without compiling unrelated CatPlay audio
and USB dependencies. On the i3-8100 host, a 1-KiB Vec JSON writer measured
**1.363 µs / one allocation** versus Postcard `to_slice` **0.059 µs / zero
allocations**, while typed JSON decode measured **1.708 µs / two allocations**.
These are medians of three 100,000-iteration runs, **not ARM/firmware numbers**.
A binary protocol is still unwarranted without proving an on-device hotspot;
no production codec or HTTP API changed. Detailed reproducibility, memory
scope and code-size caveats are in
[SERIALIZATION-CPU-RAM-2026-11-23.md](SERIALIZATION-CPU-RAM-2026-11-23.md).

### Optional WebKit engine runner (ISSUE-141)

The same compiled SPA acceptance test supports `--engine webkit` or
`--engine chromium` (default). Run on a supported Playwright development
machine with browsers installed; this does not add a device-side dependency.
WebKit couldn't initialize EGL on the stripped-down DawnHA dev host, even
with isolated library installation; **no WebKit or iPhone Safari PASS is
claimed**. Chromium still passes. See the limitation in
[COMPILED-SPA-ACCEPTANCE-2026-11-23.md](COMPILED-SPA-ACCEPTANCE-2026-11-23.md).

## Premium mobile console features (ISSUE-145)

The source admin UI now has a responsive overview with four evidence-backed
connection stages, context-specific next-step guidance, compact technical
details, a bounded in-tab connection activity drawer, active section navigation,
**one-click redacted JSON support report** (strict fixed same-origin GETs on
explicit user action, no remote upload), protected-settings 403 explanation,
human-readable property labels plus original keys, changed-only filtering and unsaved-edit/reload protection, an estimated memory
usage gauge, and a GET-only **Refresh all** action. Browser tests cover
simulated editable settings and ensure exactly one intentional PUT. The
separate newer Vite+ build is **13,183 bytes Brotli-11** for HTML and JS; the
firmware's previously pinned assets are deliberately unchanged until reviewed.
All simulated screenshots are for UI acceptance, not physical dongle status.
See [CONSOLE-PRODUCT-POLISH-2026-11-23.md](CONSOLE-PRODUCT-POLISH-2026-11-23.md)
for per-feature design, privacy limits, measured size and backend roadmap.

## Device tools selected by user (ISSUE-151)

The five selected console functions are now represented: (1) **flight
recorder** with 128 recent tab-only transitions plus an optional bounded
**device RAM event log**/CSV; (4) **quick actions** that stay disabled until
explicitly advertised by firmware and need two deliberate clicks; (6)
**head-unit capability explorer** with negotiated display and controller
visuals; (7) **Wi-Fi state and optional real radio diagnostics**; (8)
**firmware/version information** from status-v1 plus an optional strict
build/storage endpoint. No fabricated metrics, background writes, user
login, framework or server-side rendering was added. Optional endpoints are
currently **not implemented by the firmware**, and the interface fails closed
until they are. Contracts, known limitations, security boundaries, browser
tests and byte measurements are in
[FIVE-DEVICE-FEATURES-2026-11-23.md](FIVE-DEVICE-FEATURES-2026-11-23.md).

## Producer snapshot bridge (ISSUE-165)

The CatPlay Rust engine now has a bounded, monotonic **128-event session
transition ring** and opt-in private atomic event/head-unit JSON file
exporters compatible with the optional five-feature firmware route schemas.
Neither an exporter background loop nor the firmware listener has been
started. See
[PRODUCER-SNAPSHOT-BRIDGE-2026-11-23.md](PRODUCER-SNAPSHOT-BRIDGE-2026-11-23.md)
for the 0700/0600 IPC contract, tests and required stale-file/boot-generation
firmware safeguards before actual device activation.


## Opt-in runtime IPC publisher (ISSUE-174)

Source-only CatPlay engine integration can now publish `status-v1.json`,
`events-v1.json` and session-scoped `headunit-v1.json` through the existing
reconcile loop **only** when `CATPLAY_PRIVATE_SNAPSHOT_EXPORT=1` and a
fixed owned `0700` `/run/catplay` exists. At-most-five-second publication throttle on reconcile iterations,
`0600` atomic files, exclusive producer file lease, stale-previous-process
cleanup and graceful teardown are host tested. The default remains **off**;
there is no live V851SE deployment. See
[OPTIN-RECONCILE-SNAPSHOT-PUBLISHER-2026-11-24.md](OPTIN-RECONCILE-SNAPSHOT-PUBLISHER-2026-11-24.md).

## Six deep device tools (ISSUE-180)

Expanded the mobile console with **USB microscope, audio cockpit, Wi-Fi
performance lab, device health, read-only firmware/recovery status, and
anonymous phone-slot management**. The Wi-Fi capture reuses the existing
validated source and stores at most 24 reset-aware counter observations
in the active tab; all other new details are explicitly **optional strict
read-only JSON contracts**, not yet provided by firmware. No fake
measurements, audio capture, firmware flash operations or automatic phone
switching are introduced. A phone slot can only be selected after explicit
firmware advertisement and two confirmations; the current firmware has no
such route. Source and compiled Chromium tests pass, with a **22,292-byte
Brotli-11** static HTML/JS build. See
[DEEP-DEVICE-TOOLS-2026-11-24.md](DEEP-DEVICE-TOOLS-2026-11-24.md)
for schemas, source requirements, safety constraints and rollout stages.

## Diagnostic comparison and safety polish (ISSUE-183)

The six deep-tool panels now distinguish observed USB/audio/health counter
**differences** from missing measurements and counter resets. Wi-Fi capture
is truly opt-in, remains tab-local, and excludes channel changes, long gaps,
resets and paused intervals from cumulative TX retry comparisons. Anonymous
phone switching additionally requires a visible tab and a fresh (≤30s)
capability advertisement before both deliberate confirmation clicks;
streaming diagnostic GETs abort when the 4-KiB wire limit is exceeded.
Missing or stale data keeps the prior values, labelled stale; read-only boot/recovery remains
non-actionable. Native/browser tests pass; 23,415-byte Brotli package, still
not pinned or deployed on the V851SE. See
[DEEP-DEVICE-POLISH-2026-11-24.md](DEEP-DEVICE-POLISH-2026-11-24.md).

## Current-observation evidence UI (ISSUE-184)

USB, audio, health and read-only recovery now have responsive four-metric
**current observation** tiles, labelled stale on stale/absent data; these never
claim historical state transitions or proven boot-ROM recovery. Wi-Fi's
explicit 15-second, max-24-sample capture adds an accessible UTC ledger of
measured client counts, reset-aware retry changes and source comparison
reasons, without another endpoint or background logger. Anonymous phone
slots are displayed by reported priority without leaking identifiers.
Source tests and Chromium at three widths pass, with a **24,418-byte
Brotli-11** HTML+JS bundle. Details:
[DEEP-DEVICE-EVIDENCE-UI-2026-11-24.md](DEEP-DEVICE-EVIDENCE-UI-2026-11-24.md).

## Observed audio stream producer (ISSUE-189)

C2A now has an optional private `audio-v1.json` producer sourced from real
CarPlay RTP audio SETUP and `PcmProxyPlayer` lifecycle events, rather than
capability guesses. Successful car SETUP yields an observed output route and
PCM format; only the actual playback Start event marks active. Stale car/
stream generations, disconnections, player Drops and engine shutdown clear
the source. Microphone routing, buffering, underruns, overruns and ducking
remain **unknown** until measured. Publication reuses the existing
**default-off** five-second private 0700/0600 snapshot mechanism, with a
**4,096-byte** audio cap. Host source-only tests pass; nothing has been
enabled on the V851SE. See
[AUDIO-SNAPSHOT-PRODUCER-2026-11-24.md](AUDIO-SNAPSHOT-PRODUCER-2026-11-24.md).

## Optional phone identifier disclosure (ISSUE-191)

The anonymous phone view stays redacted. Users may deliberately choose
**Show now** (one confirmed `POST`, nothing remembered) or **Hide** to
inspect optional source-backed phone names/models, Bluetooth/Wi-Fi MAC and
non-secret device IDs. No identity request is made by default, and no
identity bytes enter storage, URLs, logs or support exports. A valid fresh
connected phone session, visible tab and separately enabled local firmware
endpoint are required. Disconnection, loss of freshness, tab hiding and
Hide clear details; source observations expire after 60 seconds. Canceled
reads immediately restore the Show control, with request generations
preventing old responses from overriding newer ones. UI/source tests pass; no
verified identifier source or live dongle activation exists yet. See
[PHONE-IDENTIFIER-DISCLOSURE-2026-11-24.md](PHONE-IDENTIFIER-DISCLOSURE-2026-11-24.md).

## Observed PCM forwarding queues (ISSUE-229)

Added a separate opt-in, source-observed `audio-pipeline-v1.json` snapshot
from real source/car-bound SPSC ring statistics on CatPlay's existing PCM
worker. The Audio cockpit now shows actual queue occupancy/capacity bars,
current overflow backlogs, the negotiated PCM format, forwarding readiness
and cumulative timeline positions transferred. Source session/stream fencing,
10s real-observation freshness, private 0700/0600 atomic file and strict
4096-byte limit preserve fail-closed behaviour. This is **not** measured
speaker latency, hardware XRUNs or audible dropout detection. The firmware
GET route is separately owned and not yet live; host and compiled Chromium
tests pass. See
[AUDIO-PIPELINE-OBSERVABILITY-2026-11-25.md](AUDIO-PIPELINE-OBSERVABILITY-2026-11-25.md).

## Single-iPhone latency prior art (ISSUE-232)

Research and independent source audit completed. Existing MIT-licensed
MLS loopback measurement is promising, but iOS Safari microphone capture
can reroute CarPlay audio, making on-device **route feasibility** the first
gate. Camera-only and same-phone record-then-analyse are documented
fallbacks. Absolute CarPlay speaker latency has not been measured. See
[LATENCY-LAB-ONE-IPHONE-PRIOR-ART.md](LATENCY-LAB-ONE-IPHONE-PRIOR-ART.md).

## Phase-0 single-iPhone audio-route probe (ISSUE-240)

A separate, source-only [Latency Lab route-feasibility page](tools/README.md)
uses short low-volume Web Audio tones before and during a user-permitted
microphone stream to test **qualitatively** whether iOS Safari keeps output
on CarPlay speakers. It requires parked confirmation and manual route choices,
forbids media uploads/storage and automatically releases mic and AudioContext
resources. No actual iPhone/CarPlay route is claimed or tested yet. It is
intentionally excluded from the compiled dongle SPA; run it on **trusted
HTTPS**, not the firmware's raw HTTP address.

## Real browser ↔ firmware backend integration (ISSUE-262)

A reproducible, isolated **actual HTTP** end-to-end harness now runs the
compiled dashboard in real Chromium against the native Rust firmware parser,
private snapshot reader, optional device-tools route and HTTP response writer.
It covers PCM, negotiated audio, USB, recovery, phones, health and default
fail-closed behavior, including live file owner/size/age/path gates. The
frontend requests are **not mocked**; the adapter is a **host-only loopback
bridge** and still requires target-side reviewed wiring. The current firmware
bundle also needs repinning to the reviewed dashboard SHA. Run
`./docs/dashboard/run-real-backend-e2e.sh` from repository root. Detailed
limits and SHA/test results: [REAL-BACKEND-E2E-2026-11-25.md](REAL-BACKEND-E2E-2026-11-25.md).

## Runtime controls, grouped settings and guided check (ISSUE-1115)

The Settings panel groups the firmware `/props` entries by scope. A key that
the firmware does not report is not shown. Unknown keys still appear under
their raw name, so a newer firmware is never hidden.

| Key | Scope and timing |
| --- | --- |
| `native_dashboard` | Idle waiting screen only. |
| `force_avc` | Applies at the next head-unit negotiation. |
| `pause_auto_connect` | New phone connections only. Existing sessions stay. |
| `unify_device_names` | Next boot. Defaults become `CatPlay_AP`, `CatPlay_P2P` and `Bluetooth CatPlay`. Explicit config values win. |
| `ssh_enabled` | Immediate, and reapplied on each boot. |
| `allow_phone_identifiers` | Gates `POST /api/v1/phones/identifiers`. |
| `allow_log_export` | Gates only `GET /api/v1/diagnostics/logs`. |
| `allow_quick_actions` | Gates `GET /api/v1/actions`, `POST /api/v1/actions/*` and `POST /api/v1/phones/control`. |

The three `allow_*` keys are booleans that default to allowed. They are
labelled only when present in `/props`. If a key is absent, or `/props` cannot
be read, the dashboard treats the feature as allowed and never blocks it. They
limit local features. They are not admin authentication.

Each `/props` entry may carry an optional additive `default` field. When
present the UI shows it. When absent the UI says "Default not reported by this
firmware." and never invents a value.

The support report's `audio_negotiation` section is the validated
`GET /api/v1/diagnostics/audio/negotiation` payload (at most 8 KiB, at most 60 s
old). It is `null` when the endpoint is unavailable or the reply fails
validation. No `allow_*` key gates it.

Effects when a key is off:

- Identifiers: visible identifiers are cleared, the reveal button is disabled
  and an unavailable message is shown.
- Quick actions: buttons are disabled, the actions fetch is skipped and the
  support report omits the actions section.
- Log access: the sanitized support report stays usable and omits only the
  logs section, and says so. The flight recorder (activity CSV) and the device
  event list are separate and keep working.

Browser preferences (localStorage `catplay.dashboard.prefs.v1`, no
identifiers) control refresh cadence (3, 6, 15, 30 or 60 s), pause, history
size (32, 64 or 128) and which optional panels are shown. Overview, recovery,
settings and navigation always stay available. A guided check on the Overview
walks through the live state and suggests the next step.

Revision notes (ISSUE-1115 rev/2):

- Status expiry: the status report, the guided check and phone state that
  depends on it turn stale on a timer set from the device clock (response `Date`
  minus `captured_at`, 60 s limit). The timer runs without polling, so pause or
  a long cadence cannot pass old data off as live. Returning to a hidden tab
  marks an overdue report at once. Pause also stops diagnostic polling and a Wi-Fi capture the user
  started. Manual refresh always works.
- Quick actions: the first `GET /api/v1/actions` waits until the first `/props`
  read has finished, so a device with `allow_quick_actions` off sees no request.
- If a `/props` reload fails, limits confirmed earlier stay in force. With no
  earlier confirmation nothing is blocked.
- Older firmware: a firmware that does not offer an `allow_*` key leaves that
  feature available, and the dashboard shows no switch for it. Firmware that
  omits `default` shows "Default not reported by this firmware."

## Phone control and device name (ISSUE-1127)

The `07 / Connections` panel reads `GET /api/v1/phones/control` and can queue
`disconnect_phone`, `resume_phone_connections`, `forget_phone` and
`set_phone_priority` with `POST /api/v1/phones/control`. A `202` only means the
request was queued. The page then reads the status up to five times, one second
apart, until its request id appears. Disconnect, forget and saving an empty
priority list need a second click within 10 seconds. The buttons stay disabled
until a status has been read, so firmware without the route (404) or without a
published status (503) shows Unknown and sends nothing.

`12 / Configuration` saves a custom name with `PUT /api/v1/device/name`. The
name applies to Bluetooth at the next boot. Older firmware reports the route as
unavailable.

Once the phone session is connected, the Pair step reads "Inferred (session
connected)" because status-v1 does not report pairing at that stage.
