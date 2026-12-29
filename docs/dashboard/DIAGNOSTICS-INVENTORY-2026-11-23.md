# CatPlay WebUI: additional diagnostics inventory

**Reviewed 2026-11-23 AEDT.** Rhizome `ISSUE-83`, branch `work/catplay-dashboard`. **Source review only; no live collection, firmware or dongle changes.** Builds on [admin HTML with existing property PUT](README.md), [existing CatPlay status-v1 IPC](ADMIN-UI-INTEGRATION.md), and [upstream WebUI prior art](PRIOR-ART-2026-11-23.md).

## What is already represented vs what needs new plumbing

| Requested diagnostic | Verified local CatPlay source | Current readiness and distinction |
| --- | --- | --- |
| **Head-unit capabilities** | `carplay/catplay_carplay/src/msg/info.rs`: `InfoMessageResponse` contains audio formats/latencies, `displays`, `hid_devices`, `features`, `extended_features`, `limited_ui`, `night_mode`, `right_hand_drive`, and version/model strings. `c2a/catplay_c2a/src/proxy_rpc/car_manager.rs`: `car_state.info_cached()` and `on_patch_info()` already read/merge it. | **Parsed and cached today**, not exported in `status-v1`. Add bounded, sanitized diagnostic projection (no raw `InfoMessageResponse`, ID, MAC, HID descriptor bytes, OEM icons). Preserve *original car-advertised* vs *iPhone-negotiated* differences; the proxy can remove alternate display capability before advertising to the phone. |
| **Gesture/input flags** | `carplay/catplay_carplay/src/msg/enums.rs` `DisplayFeature`: `KNOBS`, `LOWFI_TOUCH`, `HIGHFI_TOUCH`, `TOUCHPAD`; `PrimaryInputDevice`: touch screen/touchpad/knob. `info.rs::Display.features`, `primary_input_device`. `carplay/catplay_hid/src/touchpad.rs` has gesture-character descriptor fields and `knob.rs` HID representations. | **Capability/descriptor flags**, not evidence actual gesture events occurred. Render clear flag chips/primary-input type per display. HID descriptor's gesture fields alone do not establish gesture tracking is active on this car. |
| **Live touch, knob, button events** | CarPlay HID report serialization in `carplay/catplay_carplay/src/carplay_rx/sink/session_handle.rs`, knob reports in `carplay/catplay_hid/src/knob.rs`, input-mode command in `msg/commands/command_structs.rs`, `car_manager.rs` forwarding. | **New instrumentation required** to count/label events without capturing precise coordinates, phone text or content. Add gated short-lived counts/rates and last event *kind* only, not raw HID payload by default; opt-in capture for bench/parked diagnostics. |
| **Actual vehicle/sensor data (GPS, speed, wheel, gyro, odometer)** | `msg/enums.rs` advertises `ControllerFeature::VehicleStateProtocol`, `msg/commands/command_structs.rs` currently defines `CommandUpdateVehicleInformation { /* TODO */ }`; `core/catplay_lingo` defines iAP1 GPS-related messages, which does *not* prove a working CarPlay vehicle sensor stream. | **Not established as decoded live data** on this dongle or Hyundai. A capability flag is *not* a sensor reading. Requires actual head unit sourcing/forwarding, instrumentation and protocol validation. Apple documents vehicle speed/location feeds as possible in CarPlay implementations, not guaranteed for this car. Do not invent live speed, GPS or vehicle data. |
| **RAM and process memory** | Linux `/proc/meminfo` (`MemTotal`, `MemAvailable`, swap), `/proc/self/status` (`VmRSS`, `VmHWM`), `/proc/uptime`. The CatPlay runtime has no existing diagnostics sampler for these; `status-v1` platform RAM is currently `null`. | **Low-cost new collector** from known bounded kernel text files. Report bytes and capacity accurately. `MemAvailable` is the better headroom measure than `MemFree`. Sample every 5-10 s; mark unsupported/missing rather than zero. For `c2a` RSS, read from *c2a process*, not firmware web server's `/proc/self/status`. |
| **CPU/load** | Linux `/proc/loadavg`, `/proc/stat`, `/proc/self/stat`. | Readable with new collector. Label `load1/load5/load15` as **load averages, not CPU %**. Accurate total CPU percent requires two monotonic `/proc/stat` samples and careful idle/iowait accounting; process CPU needs PID lifetime-safe counters. Do not initially block video/audio loop. |
| **Thermals/voltage** | Potentially `/sys/class/thermal/thermal_zone*/temp` and hardware drivers; no verified V851SE sysfs readings in these source checks. | **Probe capability on target later.** Include a source-specific label, unit, freshness and unknown state. Avoid presenting a fake absolute temperature. |
| **Kernel logs** | Firmware boot helper uses `dmesg!` frequently (`catplay-firmware` `boot_*` sources); Linux kernel ring buffer exposed by `dmesg`/`klogctl` or `/dev/kmsg` subject to permissions. | **Feasible but not available in current WebUI.** Implement capped *on-demand* tail (e.g. ≤32 KiB and ≤200 lines), no unbounded streaming/persistence, no raw command execution or shell parameter. Restrict to admin diagnostic mode; filter obvious secrets and dangerous output; log access may require `CAP_SYSLOG` when `dmesg_restrict=1`. Do not weaken the kernel setting to make this work. |
| **CatPlay application logs** | `core/catplay_tracing/src/logger.rs` has stderr/file append sinks and an asynchronous logging queue. `c2a/src/main.rs` calls `setup_prod_logger()`. | Prefer a bounded **sanitized in-memory ring/tail of structured level/time/component/error-code** over exposing raw logs. Current runtime has potential key/material/debug logs in other modules; a generic full-log HTTP export is **not safe** until filtering, provenance and retention are audited. |

Reference Linux interfaces: [kernel proc documentation](https://www.kernel.org/doc/html/v6.11/filesystems/proc.html) (`/proc/meminfo`, `VmRSS`, uptime, load) and [kernel sysctl documentation](https://docs.kernel.org/5.17/admin-guide/sysctl/kernel.html) (`dmesg_restrict`, `CAP_SYSLOG`). Car vehicle data conceptual reference: [Apple Developing CarPlay Systems, Part 1](https://developer.apple.com/videos/play/wwdc2016/722/). The capability fields above are verified against this project's exact local source, not guessed from newer CarPlay Ultra.

## Suggested same-origin diagnostic endpoints (not yet implemented)

Existing `status-v1` remains **strictly unchanged**: no secret-bearing nested fields, unknown keys or raw logs. Add distinct versioned, allowlisted diagnostic DTOs **only after host tests**:

- `GET /api/v1/diagnostics/system` — bounded JSON: `sampled_at`, `uptime_s`, `memory_total_bytes`, `memory_available_bytes`, `swap_total_bytes`, `swap_free_bytes`, `catplay_rss_bytes`, `load_1`, `load_5`, `load_15`, optional `soc_temp_c`. All absent values are `null` with explicit reason `not_observed` / `unsupported` / `unavailable`; Linux sample is not a firmware acceptance verdict.
- `GET /api/v1/diagnostics/headunit` — sanitized CarPlay capability set after real car handshake: `observed_at`, `car_info_available`, capped 2-4 displays, width/height/FPS/physical dimensions and input features, `primary_input_device`, selected negotiated controller features. Distinguish accessory-advertised, proxy-filtered and phone-negotiated. No UUID, MAC, serial, OEM icon bytes, HID descriptor raw hex or paired identities.
- `GET /api/v1/diagnostics/inputs` — optional short-lived event counters (touch/knob/buttons), controls for opt-in sampling and clear; default disabled, no touch coordinates or raw keystrokes. Particularly avoid continuous event capture while driving.
- `GET /api/v1/diagnostics/kernel-log?limit=200` — bounded on-demand **read-only** response after administrator authorization; fixed validated range of line count, byte cap, no process command string and no shell interpolation. Return `403` if not authorized, `503` if unavailable; no implicit escalation to root. Exclude MFi/pairing secrets and sensitive kernel parameters where feasible; if redaction cannot be guaranteed, keep access disabled by default.
- `GET /api/v1/diagnostics/runtime-log` — separately bounded redacted application-log stream/tail, not a raw copy of current stdout/tracer. No unrestricted debug tracing or keys in logs.

The existing `admin.html` can add **System**, **Head unit**, **Inputs**, **Logs** panels without altering the write-capable **Settings** path. Only show populated fields when a backend actually supplies them. Keep requests same-origin and read-only; do not reuse the generic property `PUT` for privileged log actions. A compact 5-10 second system refresh and manual log refresh fit a ~64 MiB-class device better than WebSocket log streaming or heavyweight front-end frameworks; target memory/CPU cost remains unmeasured.

## Concrete next work, in source-owner order

1. Dashboard owner: implement an **opt-in, host-tested** low-cost `/proc` metrics collector with strict parsers and independent bounded DTO, no boot/startup. New unit tests for `/proc/meminfo`, load average and missing/unusual fields.
2. CatPlay runtime owner: project `InfoMessageResponse` and negotiated `ControllerFeature` into a sanitized head-unit capability DTO, preserve disconnect/generation semantics, no device identifiers. Add event counters only if measured useful.
3. Firmware web owner: implement same-origin diagnostic `GET` routes on existing `carlinkit-otalib` server, with bounded file/IPC handling and **separate privileged log access**; no public raw `/dev/kmsg` stream.
4. Dashboard owner: render capability/system data, a log viewer with explicit privileged opt-in, and unknown/stale/unsupported states; test safe DOM rendering and network failures.
5. Port/hardware owner: later verify actual V851SE kernel/proc/sysfs permissions, memory/CPU cost, AP reachability, read/write settings controls, Hyundai i30 advertised flags and car-specific sensor availability. No live firmware modification or connected-car experiments in this issue.

**Acceptance caveat:** Dynamic vehicle sensors are optional/unknown until verified on the car; published diagnostic values should carry *where observed*, *when*, and *which process* to avoid conflating the car, the V851SE dongle, and the viewer's browser.

## Host-only sampler added — ISSUE-85

`c2a/catplay_c2a/src/system_diagnostics.rs` now provides an **opt-in** `system_diagnostics::collect()` and `SystemDiagnosticsV1::to_json()` for `/proc/meminfo`, `/proc/self/status`, `/proc/uptime` and `/proc/loadavg`. Read limits are 8 KiB per info/status file and 128 bytes per uptime/load file, with safe nulls for absent, oversized or invalid input. Linux `kB` is converted to **bytes**, uptime is seconds and `load_1`, `load_5`, `load_15` are **load averages, not percentages**. Process RSS means the c2a runtime **only when invoked from c2a**. Fixed fields carry no user identifiers, device identity, process names, logs or secrets. Native tests use fake proc trees, including malformed values, overflow and missing fields. This module does not start, poll or serve a network endpoint on its own.

**Backend integration still required:** a later reviewed CatPlay runtime caller must invoke this sampler and publish a bounded snapshot with valid freshness; the separate firmware HTTP service must expose it under a fixed same-origin diagnostics route. No temperature, HU capability event stream or raw kernel logs are implemented by this sampler.

## Sanitized head-unit publisher — ISSUE-96

`c2a/catplay_c2a/src/headunit_diagnostics.rs` now defines a separate
`HeadUnitDiagnosticsV1` projection of the **actual** cached car `/info` and
car/controller feature negotiation. `CarManager::new_with_status()` observes
this data after the car handshake and publishes it through the existing
session-generation-guarded status state. `CarManager::on_negotiate_features()`
sets the *distinct* phone-negotiated flags; phone/car disconnect clears them.
`Main::status_reader().read_headunit(max_age)` is a read-only, opt-in engine
consumer; **no HTTP endpoint has been added** and strict `status-v1` is not
altered.

The payload contains at most **four displays**, sanitized width/height/FPS,
fixed flags for knob, low-/high-fidelity touch and touchpad, primary input type,
number of HID devices (capped at 64), and fixed `AltScreen`, HEVC, view area,
corner mask, session management and vehicle-state-**protocol capability**
booleans. It never exports device UUIDs, OEM assets, HID descriptors, names,
MACs, pairing data, arbitrary strings, or actual speed/location readings.
Truncation flags preserve honesty when a car advertises more than the limits.
`car_observed_at` describes the active car `/info` session, not an HTTP read time; the runtime heartbeat refreshes it while the car session remains active so strict 60-second freshness consumers stay live, and disconnect/reconnect clears the snapshot and starts a new observation. The original `/info` fields themselves remain cached for the session.

A firmware integrator may later expose `GET /api/v1/diagnostics/headunit` using
this schema; that requires a reviewed IPC/export bridge in addition to the
existing `status-v1.json` export. Its values are **not yet viewable live**.

## Optional browser panels — ISSUE-98

The existing `admin.html` now includes independently refreshed **System**
and **Head unit** panels via `diagnostics.js`. Tests cover valid and missing
endpoints, malformed/oversized/unknown fields, stale system snapshots, safe
DOM rendering and same-origin GET-only transport. The Rust producers exist
but the *firmware* routes and cross-process transfer do not yet; do not claim
this is a live V851SE feature. Admin property writes are unchanged.
