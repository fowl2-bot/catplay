# Source-backed PCM pipeline observability — ISSUE-229

**25 November 2026. Offline source implementation. Not enabled on V851SE.**

The existing `audio-v1.json` records actual negotiated PCM format and
Start/Pause/Stop lifecycle. It correctly leaves microphone routing,
underrun/overrun counters and ducking **unknown**. This separate extension
exposes *observed PCM queue occupancy*, never equates it to measured speaker
latency or audible dropouts, and does not change the strict audio-v1 contract.

## Concrete producer and event source

The existing `PcmProxyPlayer` worker is already woken by `AudioPlayerEvent`
and `AudioRecorderEvent` to transfer decoded PCM from the **phone-side
SPSC ring** into the **car-bound recorder SPSC ring**. It now reads source
and destination `RingStats` alongside the normal `transfer_from` operation:

- The source and car-bound queue occupancies are read *after* transfer.
  `readable` is capped at the physical capacity, then converted to integer
  milliseconds using the **actual successfully SETUP-negotiated**
  `sample_rate_hz × channels`, with no float or raw PCM inspection.
  Capacity is also derived from the actual rings, not a hardcoded latency.
- `source_overflow_samples` is the instantaneous **pre-transfer backlog**
  of source ring samples already beyond physical retention, exactly as
  reported by `source.stat().overflow`. Output overflow is the currently
  observed destination ring backlog, not a lifetime dropout counter.
- `transferred_timeline_samples` counts cumulative **timeline positions**
  forwarded for the current audio stream, including source gaps carried
  forward as missing-time markers. It is **not** a count of real decoded
  audio samples or packets successfully played by the head unit.
- `transfer_ready` is true only when player and recorder lifecycle callbacks
  have both reported ready. It does **not** assert audible playback.
- Only measurements for a current car and a current audio stream generation
  can update the snapshot. A successful car audio SETUP is required before
  source queue metrics are accepted. Disconnected sessions, Stop, last
  player/recorder Drop, new streams and engine shutdown invalidate data.
- This uses the **existing PCM worker task and existing five-second**
  optional snapshot reconciliation. Telemetry publications are throttled to
  **at most four per second**, plus immediate playback/recorder readiness
  changes, while counting every forwarded timeline increment between samples.
  No new polling daemon/thread, audio capture, player command, Bluetooth
  identifier, microphone sample, storage history or third-party dependency
  is introduced. The PCM mutex is dropped before status observations are
  published.

A separate `AudioPipelineFileExporter` writes
`/run/catplay/audio-pipeline-v1.json` **only** with the existing
`CATPLAY_PRIVATE_SNAPSHOT_EXPORT=1` opt-in. It reuses the exclusive
producer lock, owner-only **0700** trusted directory, atomic **0600** JSON
files and strict **4,096-byte** ceiling. It deletes prior-process files on
publisher startup, old snapshots when the event source exceeds **10s**,
missing sessions and normal Drop. A crash leaves the firmware independently
responsible for boot-epoch and freshness checks. Unlike the lifecycle
observation, a routine engine heartbeat **cannot** make an old PCM queue
measurement look fresh.

## Proposed fixed read-only firmware endpoint

`GET /api/v1/diagnostics/audio/pipeline` reads exactly the fixed private
`audio-pipeline-v1.json` file. It must enforce the firmware's existing
Host/Origin/local-only, no-store, symlink/private UID, bounded-size and
same-boot source verification. No wildcard file paths or credentials. This
new route is **NOT yet implemented or activated** in the firmware integration
worktree; its owner should add it under an independently reviewed lease.

A *synthetic host test fixture*, not a V851SE measurement:

```json
{
  "schema_version": 1,
  "sampled_at": "2026-11-25T01:00:00Z",
  "sample_rate_hz": 48000,
  "channels": 2,
  "source_queued_ms": 61,
  "output_queued_ms": 42,
  "source_capacity_ms": 171,
  "output_capacity_ms": 42,
  "source_overflow_samples": 0,
  "output_overflow_samples": 0,
  "transferred_timeline_samples": 4096,
  "transfer_ready": true
}
```

The source-side producer can only emit strict types. Counts and millisecond
estimates are bounded; impossible or unrepresentable values are invalid,
never silently treated as zero. The browser independently rejects extra
fields, stale/future timestamps (10-second age / 5-second future allowance),
queue occupancy greater than capacity, invalid integer ranges, oversized
responses, invalid UTF-8 and source failure. No queued bytes or audio packets
are transferred over HTTP. All example values above are fabricated **test
vectors**; the UI must show *Unavailable* when the endpoint/source is absent.

## UI behaviour

The existing **Audio cockpit** now includes a **PCM forwarding queues**
section with two source-based occupancy progress bars (phone-side ring and
car-bound ring), actual negotiated PCM format, readiness flags, current
overflow backlog and timeline positions advanced. `Refresh audio` and
`Refresh queues` perform one bounded same-origin GET each; there is no
continuous browser polling, external CSS, persistence or media capture.
Invalid, absent or stale responses clear all readings. The text explicitly
states that these queue values are **not speaker latency** or actual
underrun/overrun counters; the original audio-v1 null metrics remain unknown.

## Tests, limits and rollout

- **84 native Rust library tests** pass, including actual two-ring transfer,
  over-capacity source backlog, correctly converted queue occupancy, 2-level
  generation fencing, stale-heartbeat protection and private file unlink.
- **4 dedicated Node tests** validate strict DTO, UI accessible progress
  bars, missing/old data clearing and no hidden-tab requests. The wider
  dashboard suite, strict Vite+ check, compressed SHA integrity and three
  compiled Chromium viewport tests (320, 390, 1280px) must remain green.
- Frontend static HTML+JS built to **111,747 bytes raw / 27,370 bytes
  Brotli-11 / 31,498 bytes gzip-9**. No framework or added runtime threads.
- Runtime cost remains unmeasured on the actual 64MiB V851SE; no ARM timing
  or real CarPlay PCM observation was conducted. Real idle/active footprint,
  snapshot path UID, BOOTTIME epoch and reader freshness, and actual target
  audio behaviour require separate firmware/target validation.

**Do not assume** a 100%-full car-bound ring is bad, an empty ring is a
speaker dropout, or an overflow backlog is an audible failure. Those require
additional downstream/de-jitter/network/pacer measurements and eventually a
validated external latency reference. Avoid redesigning RTSP playback just
to present diagnostics.

## ISSUE-266: visible observation lifetime

Queue values now expire from the source event timestamp (10 seconds maximum
visible lifetime, including tolerated future clock skew), without additional
network polling. Hiding the tab clears values and aborts any pending GET.
Returning requires an explicit refresh; obsolete or timed-out responses
cannot overwrite a newer observation even if the transport ignores abort.
No producer, firmware route, or on-device cost changes. Deterministic Node
tests cover replacement/expiry and request fencing; real Chromium/Rust HTTP
acceptance also checks expiry without additional PCM GETs.
