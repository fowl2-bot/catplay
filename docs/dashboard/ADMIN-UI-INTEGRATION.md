# CatPlay admin UI: bounded status transport and staged implementation

**Date:** 2026-11-23 AEDT. **Status:** offline integration design; write-capable browser client implemented on the dashboard branch in ISSUE-79, **NOT deployed to firmware**. Rhizome **ISSUE-75**, following [source prior art](PRIOR-ART-2026-11-23.md) / ISSUE-69 and port-coordinator reply. No new listener, live port, hardware operation, or settings implementation is authorised here.

## Product boundary

Build a **phone-friendly device-management WebUI**, separate from the main/alternate projection displays. Reuse the existing *firmware* `carlinkit-otalib` web command and HTML/property-code path if target integration and security review approve it; **do not install a second server** by default. Its current `web [port]` command defaults to 8080 but is **not confirmed to autostart**. The running `c2a` CatPlay engine is a **different process**.

**Phase 1a: useful, read-only, live** — Device/engine availability, capture age, car USB and iPhone connection state, BT/Wi-Fi observed state (often unknown), main and alt-screen negotiation/active state, display dimensions, engine/firmware revisions, fixed error code, device/firmware/recovery evidence. Unobserved facts stay **Unknown**, not inferred. Link *disconnected*, source *unavailable*, transport *offline* and sample *stale* are distinct. Existing `docs/dashboard/viewer.html` + `viewer.js` implement an **offline JSON consumer**, not a live interface; adapt them only after secure serving is reviewed.

**Phase 1b: explicit settings writes (user-approved)** — typed, bounded property edits using the firmware's *existing* `GET /props` and `PUT /prop/{name}`. Saving is explicit, failed writes roll back the browser control. Backend still enforces its own type/range validation. Do not silently auto-write on control changes. Future firmware hardening should provide appropriate admin authorization and reboot/persistence indicators.

**Phase 2: privileged maintenance** — sanitized log/support bundle, pairing management, OTA/update, reboot/reset/recovery; explicit confirmation and recovery design. Don't show apparently functional controls before their backends have passed gates.

## Proposed read-only integration contract (review-required)

```text
c2a engine process (existing Main::status_reader() / StatusRead::to_json())
    │ bounded, redacted status v1; producer is an additional low-priority task
    ▼
atomically replaced, nonpersistent, root-owned snapshot file in tmpfs
    │ server opens only the fixed safe path and validates schema/size/freshness
    ▼
existing carlinkit-otalib HTTP service (hardened, no public write routes)
    │ GET /api/v1/status; same-origin, no-store, JSON only
    ▼
lightweight browser UI served from the same origin (no external assets)
```

- **Producer:** Use the existing immutable `StatusReader` and `StatusRead::to_json()` after releasing its mutex; do not serialize `AppConfig`, MFi, Wi-Fi PSKs, pairing identities/PINs, MACs, arbitrary logs or errors. `Main::do_loop()` already calls `status.heartbeat()`, so `captured_at` is an actual *producer observation*, **not** the HTTP read time. A proposed 5-second publish interval is a starting value for benchmarking, not a validated hardware limit. On shutdown, best-effort unlink; on unclean crash, the old file must be treated stale/offline.
- **IPC:** Prefer `/run/catplay/status-v1.json` (or another proven tmpfs location if `/run` absent on target); **validate target mounts first**. Root-owned private directory, strict ownership and no symlink following. Create a uniquely named temporary file in the same directory with restrictive mode; write the complete object, close and rename atomically. Never in-place truncate/write the public snapshot; never persist it across boot. No IPC socket, listener or extra framework required at this stage.
- **Reader:** The existing small `no_std`/libc HTTP server may open the fixed IPC path only after checking type/ownership, size **≤16 KiB**, content validity and time/producer liveness policy. Reject truncated/unknown/oversized data or bad clock without exposing file paths/debug text. Beware file-mtime vs wall-clock rollback; establish an independently testable stale/health policy on the actual target before enabling live. Do **not** reconstruct or modify the status schema to claim live availability.
- **HTTP:** Proposed `GET /api/v1/status` returns **200** and exactly `status-v1.schema.json` when valid; **503** with a fixed short error body when producer unavailable/file corrupt/missing or freshness policy fails, **405** for other methods. `Content-Type: application/json; charset=utf-8`; `Cache-Control: no-store`; `X-Content-Type-Options: nosniff`; no CORS allow-origin or raw filesystem/stack errors. The browser polls at a measured interval (~5s starting point), times out, and marks a failed fetch as **transport unavailable** without retaining a misleading green Connected state. It can show last-known data **explicitly labeled stale**. Cap request bytes, connection lifetime, concurrent clients and response bytes; review HTTP/1 parser's slow-client and Content-Length handling.
- **Browser:** Serve static JS and CSS from same origin (embedded assets acceptable if target footprint small). `textContent`/DOM construction, no concatenated `innerHTML`; strict status-v1 validator already in `viewer.js`. Use a restrictive web CSP (`default-src 'none'; script-src 'self'; connect-src 'self'; style-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'` subject to explicit bundle packaging). No analytics, third-party fonts/scripts, service worker or localStorage credentials.

### Network and permissions decision

`0.0.0.0` is **not inherently a problem**: AP clients need an easy URL, and a local dashboard should not require shell/SSH access. But it listens on **all future interfaces** (including WLAN station/Ethernet). Permit it only with checked interface/firewall policy, or bind the verified AP address if simpler on target. Test whether the same iPhone can browse the dongle IP while projecting; do not assume a second device is necessary or that AP+STA concurrency works.

**The user explicitly wants writable settings.** The `admin.html` frontend now deliberately supports explicit `PUT /prop/{name}` (ISSUE-79). The upstream service currently allows these writes without separate authentication and may expose arbitrary `GET /props` values. Treat its private Wi-Fi AP as a chosen, limited network trust boundary—not equivalent to HTTPS or admin authentication. Before shipping, have the firmware owner review configuration scope, sensitive values, and network exposure; the read-only status endpoint must not inadvertently expose more mutation routes. A predictable vendor Wi-Fi password is *not* administrator authentication. For a future hardened version, prefer a unique device-level admin credential, privilege validation, explicit origin/Host/DNS-rebinding and CSRF defenses; determine whether HTTPS is practical on a local IP or secure enrollment route. Don't ship factory/default admin credentials, unauthenticated POST/PUT, or state-changing GET. Even the read-only endpoint should have rate/connection limits and no sensitive fields.

## Minimum browser information architecture

| Surface | Initial content | Phase/gate |
| --- | --- | --- |
| **Overview** | Availability; live/stale/offline banner; last capture/transition; car and iPhone states | 1, read-only |
| **Connections** | Actual USB/iAP2, BT/Wi-Fi states; clearly unknown when uninstrumented | 1, read-only |
| **Displays** | Main vs alternate independent states, negotiated width/height/FPS/DPI | 1, read-only |
| **Diagnostics** | Redacted engine/firmware revisions, fixed errors, target/recovery evidence | 1, read-only; support bundle later |
| **Settings** | Typed properties, explicit Save, server-confirmed rollback | 1b, **existing property API, rollout review** |
| **Maintenance** | Upgrade, reboot, logs, recovery, factory reset | 2, **requires hardware/recovery and authorization approval** |

Navigation should hide unsupported tabs rather than pretend they work. Clearly separate “Unknown” from “Disconnected” and “Unsupported.” Ensure the UI is usable from iPhone Safari in portrait while parked; no projection-video or touch-control injection required.

## Validation and ownership gates before any live startup

1. **Firmware integration owner:** Confirm actual V851SE build installs `carlinkit-otalib` and its HTTP code, boot init, executable command, tmpfs mounts, network paths and realistic memory budget. Current V851S3 recipe includes the library in `MACHINE_FIRMWARE`; this does **not** prove a production V851SE service. Existing firmware worktree is **not** writable by dashboard role.
2. **CatPlay engine owner:** Review a bounded IPC producer based on existing `Main::status_reader()` in `c2a`. No extra event queue, config export, disk history or engine control hooks. Test old vs new session races, producer crash, clock drift, file permissions and inode/symlink attacks.
3. **Web/server security owner:** Review removal of legacy unauth writes, status reader schema validation, Host/CORS/CSRF concerns, parse timeouts, and all-interface exposure. Avoid exposing unsafe firmware/debug logs. No “read-only” flag solely in the browser: enforce at **server**.
4. **Host-only acceptance:** Test valid/invalid/no file, zero/large/truncated/unknown-key JSON, malicious strings, symlinks and partial update, rapid writer/readers, dead process, wall-clock rollback, 503/offline UI and recovery. Existing host validation: `cargo test --locked -j1 -p catplay_c2a --lib --no-default-features` + `docs/dashboard/validate_snapshots.py`; viewer `node --test docs/dashboard/viewer.test.cjs`. New endpoint tests needed in firmware owner worktree.
5. **Target/hardware acceptance (later, separately authorised):** Measure RAM/CPU, concurrent status polling vs active CarPlay video/audio, AP reachability and same-iPhone Safari, timeout/reconnect, failure isolation, rollback and recovery. USB/kernel/firmware ownership and physical-device flashing gates remain unchanged.

**Next implementation ownership:** (A) CatPlay runtime *offline* atomic status-v1 producer+tests; (B) existing `carlinkit-otalib` same-origin read-only status endpoint on a host fixture, **no boot enable**; (C) integrate the already built `admin.html`/`admin.js` into the firmware image with the reviewed property API; (D) gated V851SE acceptance of the writable UI, risk of existing unauthenticated firmware writes, AP reachability and recovery. Later hardening/maintenance are independent phases.

**Authority:** This document is a proposal, not authorization for changes to the firmware repo, boot scripts, network configuration, or live dongle. The CatPlay V851SE port-coordinator explicitly requested a separate review of IPC/auth/security before such changes. Keep `ISSUE-57` status source and `ISSUE-64` offline viewer as independent, tested components until integration is approved.

## Writable browser milestone — ISSUE-79

The dashboard-owned `admin.html` + `admin.js` is a **network client**, not a new
HTTP server. It uses existing upstream firmware routes `GET /props` and
`PUT /prop/{name}`; it optionally consumes the proposed status route. It
provides explicit Save, server-confirmed canonical responses, typed controls,
client-side bounds, 4-second request timeouts, no cross-origin requests and
fail-closed status when `/api/v1/status` is absent. No firmware-side integration
has happened; target `props.tsv` definitions are currently unproven.

**Known distinction:** the firmware's `/tmp/carlinkit-props.tsv` values do not
prove persistence across a reboot; do not label Save as durable without target
tests. The UI is not a permission boundary: enabling the upstream server still
exposes its unauthenticated PUT route directly to any reachable client. The
user approved local writes as a product feature, not unlimited OTA/recovery
access or switching on live V851SE services without review.

## Host-only implementation progress — ISSUE-82

`c2a/catplay_c2a/src/status_export.rs` now provides a **tested opt-in**
atomic status-v1 file writer. It implements the IPC publisher described
above, and was originally not connected to the runtime. Source-only ISSUE-174
subsequently added an **explicit opt-in, default-off** publisher via
`Main::do_loop`; firmware HTTP consumers now have independently reviewed
source handlers but are not active on the dongle. The source code validates a pre-created private owned
directory and writes 0600 JSON snapshots through a same-directory temporary
file plus rename. The firmware integration owner must confirm the target
filesystem, permissions for the separate HTTP process, resource budget,
source stale detection, startup and crash/rollback behaviour before using it.
