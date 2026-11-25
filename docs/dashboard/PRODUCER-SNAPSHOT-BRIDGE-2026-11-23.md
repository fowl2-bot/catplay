# CatPlay producer-side read-only snapshot bridge — ISSUE-165

**Host-only implementation, not enabled on V851SE.** This supplies the
previously missing producer half of the already reviewed five-feature console
(ISSUE-151 frontend and ISSUE-155 firmware HTTP handlers). It has **no new
runtime daemon, listener, thread, polling timer, non-local service or firmware
build/deployment**. A reviewed integration owner must explicitly supply a
private tmpfs directory and call the exported publishers periodically.

## CatPlay Rust engine source

- `c2a/catplay_c2a/src/event_history.rs`: a **128-event bounded VecDeque**
  in the existing `Status` mutex, created once. `StatusPublisher` records
  **only actual changes** to engine-observed head-unit USB, phone session
  and primary/alternate display state. There are no device IDs, pairing
  tokens, logs, raw controller strings, GPS/speed or inferred error causes.
  `Paired` maps to **unknown**, not connected; negotiated/offered display
  maps to connecting, not active. Both latest-state and session-generation
  guards still apply. `seq` increases monotonically until u32 exhaustion
  (fail closed, not wrap); the buffer drops oldest on overflow and reports
  `truncated:true`.
- `uptime_ms` is a real **CLOCK_BOOTTIME** reading from Linux, i.e. time
  since kernel boot including suspend, not process elapsed time nor a
  fabricated wall clock. If that clock cannot be read, no event is recorded.
  Observations may share a millisecond but never have decreasing uptime.
- `StatusReader.read_events(max_age)` exposes a **cloned, read-only** strict
  event schema with freshness. `read_headunit(max_age)` already exists and
  stays bound to the car session generation that supplied `/info`.
- `c2a/catplay_c2a/src/status_export.rs`: three independent, explicit
  exporters `StatusFileExporter`, `EventsFileExporter` and
  `HeadUnitFileExporter` produce `status-v1.json`, `events-v1.json`,
  `headunit-v1.json` in an **existing**, privately owned 0700 directory.
  Each writes a new `0600` regular temporary file and atomic-renames it to
  the target; existing symlink targets are never followed. All JSON is
  capped at 16 KiB. Readers clone under lock and serialize outside it.
  A stale events source removes any previous events file. Missing/stale
  head-unit `/info` (including after car disconnect) removes the previous
  headunit file, to avoid showing an old car's capabilities. Constructors
  and destructors do not launch or publish anything.

## Rust/native-host coverage

`cargo test --offline --locked -j1 -p catplay_c2a --lib --no-default-features`
passes **60 Rust tests**. Added tests verify event ring length/order,
truncation, schema and enum values, monotonic and overflowing counters,
paired/unknown semantics, private permissions, snapshot file replacement,
stale event invalidation, head-unit capability export and unlink on car
session closure, and rejection of insecure/symlink directories including sticky-bit modes,
  and stale-generation exclusion from the event ring.

The emitted event and head-unit JSON keys/types match the independent Rust
firmware handler source (`carlinkit-otalib/src/web/tools.rs`) and browser
validators (`device-events.js` / `diagnostics.js`). The producer exports
**real state transitions only**; firmware Wi-Fi radio sampling, build/storage
facts and four command handlers remain the firmware integration owner's
separate responsibilities.

## Remaining integration gates (do not skip)

1. The integration supervisor must ensure `/run/catplay` is a **trusted,
   0700 owned tmpfs directory** whose UID is shared/accepted by the firmware
   reader; files are 0600, atomic and never served by following symlinks.
   ISSUE-174 now provides an **explicitly opt-in, default-off** publisher
   through the existing engine reconcile loop; it is not enabled on the
   dongle. See [the opt-in publication contract](OPTIN-RECONCILE-SNAPSHOT-PUBLISHER-2026-11-24.md).
2. Call the status/events exporters regularly *outside* the mutex and the
   head-unit exporter only while the current session is valid; call it also
   after session end to remove the old file. A stopped publisher must not
   silently leave files that look fresh.
3. Firmware ISSUE-166, independently reviewed 24 November, added a
   **60-second TTL and boot-uptime/boot-epoch safeguards**. The opt-in
   publisher refreshes no more frequently than every 5 seconds when the
   existing engine reconcile loop progresses. This is not an independent
   heartbeat if the loop stalls.
   A force-killed process may still leave a file eligible within that TTL;
   no immediate process-liveness proof exists. This remains a rollout gate
   if instantaneous invalidation is required.
4. Compare `uptime_ms` against the firmware's own `CLOCK_BOOTTIME` to reject
   snapshots from an earlier kernel boot. A fresh file alone is insufficient
   to claim a successful connection.
5. Before firmware asset pin/production activation: independently check
   Rust arm32 ABI/flash/RAM budget, duplicate path/private-mode races,
   absence of PII, 403/503 fail-closed behaviour, and actual USB/head-unit
   session generation. The static SPA still has its own newer asset manifest;
   the firmware currently embeds the independently pinned older version.

No need to migrate from JSON to a new binary RPC framework for these modest,
read-only, rarely published snapshots.
