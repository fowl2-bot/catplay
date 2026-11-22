# CatPlay admin UI: bounded status transport and staged implementation

**Date:** 2026-11-23 AEDT. **Status:** offline design proposal, **NOT approved for firmware deployment**. Rhizome **ISSUE-75**, following [source prior art](PRIOR-ART-2026-11-23.md) / ISSUE-69 and port-coordinator reply. No new listener, live port, hardware operation, or settings implementation is authorised here.

## Product boundary

Build a **phone-friendly device-management WebUI**, separate from the main/alternate projection displays. Reuse the existing *firmware* `carlinkit-otalib` web command and HTML/property-code path if target integration and security review approve it; **do not install a second server** by default. Its current `web [port]` command defaults to 8080 but is **not confirmed to autostart**. The running `c2a` CatPlay engine is a **different process**.

**Phase 1: useful, read-only, live** — Device/engine availability, capture age, car USB and iPhone connection state, BT/Wi-Fi observed state (often unknown), main and alt-screen negotiation/active state, display dimensions, engine/firmware revisions, fixed error code, device/firmware/recovery evidence. Unobserved facts stay **Unknown**, not inferred. Link *disconnected*, source *unavailable*, transport *offline* and sample *stale* are distinct. Existing `docs/dashboard/viewer.html` + `viewer.js` implement an **offline JSON consumer**, not a live interface; adapt them only after secure serving is reviewed.

**Phase 2: authenticated configuration** — typed and **allowlisted** nonsecret property settings, apply/restart indicators, rollback when possible, audited write result. **Phase 3: privileged maintenance** — sanitized log/support bundle, pairing management, OTA/update, reboot/reset/recovery; explicit confirmation and recovery design. Don't show apparently functional controls before their backends have passed gates.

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

**Phase 1 should expose no mutation endpoint at all.** The upstream existing service currently has unauthenticated `PUT /prop/{name}` and returns arbitrary `GET /props` values. It must **not** be enabled in that form merely to serve a harmless `GET /api/v1/status`. Disable/gate legacy properties routes and any secret-bearing responses before enabling the listener. A predictable vendor Wi-Fi password is *not* administrator authentication. For Phase 2, require a separate unique device-level admin credential, privilege validation, explicit origin/Host/DNS-rebinding and CSRF defenses; determine whether HTTPS is practical on a local IP or secure enrollment route. Don't ship factory/default admin credentials, unauthenticated POST/PUT, or state-changing GET. Even the read-only endpoint should have rate/connection limits and no sensitive fields.

## Minimum browser information architecture

| Surface | Initial content | Phase/gate |
| --- | --- | --- |
| **Overview** | Availability; live/stale/offline banner; last capture/transition; car and iPhone states | 1, read-only |
| **Connections** | Actual USB/iAP2, BT/Wi-Fi states; clearly unknown when uninstrumented | 1, read-only |
| **Displays** | Main vs alternate independent states, negotiated width/height/FPS/DPI | 1, read-only |
| **Diagnostics** | Redacted engine/firmware revisions, fixed errors, target/recovery evidence | 1, read-only; support bundle later |
| **Settings** | Typed properties, staged change/apply/restart, rollback | 2, **requires security approval** |
| **Maintenance** | Upgrade, reboot, logs, recovery, factory reset | 3, **requires hardware/recovery and authorization approval** |

Navigation should hide unsupported tabs rather than pretend they work. Clearly separate “Unknown” from “Disconnected” and “Unsupported.” Ensure the UI is usable from iPhone Safari in portrait while parked; no projection-video or touch-control injection required.

## Validation and ownership gates before any live startup

1. **Firmware integration owner:** Confirm actual V851SE build installs `carlinkit-otalib` and its HTTP code, boot init, executable command, tmpfs mounts, network paths and realistic memory budget. Current V851S3 recipe includes the library in `MACHINE_FIRMWARE`; this does **not** prove a production V851SE service. Existing firmware worktree is **not** writable by dashboard role.
2. **CatPlay engine owner:** Review a bounded IPC producer based on existing `Main::status_reader()` in `c2a`. No extra event queue, config export, disk history or engine control hooks. Test old vs new session races, producer crash, clock drift, file permissions and inode/symlink attacks.
3. **Web/server security owner:** Review removal of legacy unauth writes, status reader schema validation, Host/CORS/CSRF concerns, parse timeouts, and all-interface exposure. Avoid exposing unsafe firmware/debug logs. No “read-only” flag solely in the browser: enforce at **server**.
4. **Host-only acceptance:** Test valid/invalid/no file, zero/large/truncated/unknown-key JSON, malicious strings, symlinks and partial update, rapid writer/readers, dead process, wall-clock rollback, 503/offline UI and recovery. Existing host validation: `cargo test --locked -j1 -p catplay_c2a --lib --no-default-features` + `docs/dashboard/validate_snapshots.py`; viewer `node --test docs/dashboard/viewer.test.cjs`. New endpoint tests needed in firmware owner worktree.
5. **Target/hardware acceptance (later, separately authorised):** Measure RAM/CPU, concurrent status polling vs active CarPlay video/audio, AP reachability and same-iPhone Safari, timeout/reconnect, failure isolation, rollback and recovery. USB/kernel/firmware ownership and physical-device flashing gates remain unchanged.

**Recommended next independently reviewed implementation issues** (not claimed by this document): (A) CatPlay runtime *offline* atomic status-v1 producer+tests; (B) hardened existing `carlinkit-otalib` status-only HTTP consumer on host fixture, **no boot enable**; (C) UI same-origin optional transport with offline fallback and browser tests; (D) gated V851SE acceptance. Only after these, plan authenticated settings.

**Authority:** This document is a proposal, not authorization for changes to the firmware repo, boot scripts, network configuration, or live dongle. The CatPlay V851SE port-coordinator explicitly requested a separate review of IPC/auth/security before such changes. Keep `ISSUE-57` status source and `ISSUE-64` offline viewer as independent, tested components until integration is approved.
