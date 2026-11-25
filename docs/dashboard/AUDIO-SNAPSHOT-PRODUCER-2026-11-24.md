# CatPlay source-observed audio cockpit snapshots — ISSUE-189

**24 November 2026 · Host source implementation only, not enabled on V851SE.**

The firmware integration worker requested real audio producer data for
`GET /api/v1/diagnostics/audio`, whose typed, 4-KiB source-file consumer
was independently implemented under ISSUE-182. Previously the browser
correctly showed **Audio diagnostics unavailable** because no engine source
produced the private `audio-v1.json` file. This issue adds that source
without adding services, callbacks that intercept media, or assumptions
about the phone microphone or underruns.

## Actual observation sources

- A real CarPlay RX `open_audio` request enters
  `c2a/catplay_c2a/src/proxy_rpc/rx_bridge.rs`, travels via
  `TxAdapterOp::SetupAudio` to `car_manager.rs` and
  `audiov2/audio_proxy.rs::AudioProxyUtil::open_audio`. The car session
  creates one ephemeral **audio stream generation** on this exact SETUP
  request; the initial categorical state is `starting`, with output route
  and format `unknown` until a real car SETUP succeeds.
- Upon a **successful** `car.setup_audio` response, the audio handle
  receives the actual negotiated PCM `sample_rate` and
  `channels_per_frame` passed into the proxy, plus the known active
  **head-unit output routing** (`output_route=headunit`). `stream` remains
  `starting`; a successful RTSP SETUP does **not** prove playback.
- `PcmProxyPlayer::on_event(Start)` alone marks the observed player
  `active`, `Pause` marks `stopped`, and `Stop` or the last player handle's
  `Drop` invalidates the source. These are stream-lifecycle observations,
  not continuous frame-level playback or sound pressure measurements.
- Car/phone disconnection and engine shutdown clear the audio observation.
  Each callback must pass both the **current car session generation** and
  a separate, checked, monotonically increasing **audio stream generation**.
  Delayed callbacks and Drops from previous streams cannot overwrite a
  replacement stream or resurrect disconnected phone data. No raw media,
  audio buffers, phone IDs, track names, pairing tokens or credentials are
  retained.

### Strict JSON contract

The real observed fields are limited to `stream`, `output_route`,
`sample_rate_hz`, and `channels`. The remaining fields deliberately remain
unknown/null because the engine source currently does **not** measure
microphone source routing, hardware buffer target, underrun/overrun
counters or effective ducking state.

Example *shape* for an observed 48-kHz, 2-channel head-unit playback event
(this is a test vector, not a live dongle sample):

```json
{
  "schema_version": 1,
  "sampled_at": "2026-11-24T08:00:00Z",
  "stream": "active",
  "output_route": "headunit",
  "input_route": "unknown",
  "sample_rate_hz": 48000,
  "channels": 2,
  "buffer_ms": null,
  "underruns": null,
  "overruns": null,
  "ducking": "unknown"
}
```

The `sampled_at` field is stamped by the engine's existing fresh reconcile
heartbeat, while the retained state comes from real setup/player callbacks.
It does **not** certify fresh PCM data at that instant or continuous audio
health. If the heartbeat stops or the source/stream ends, the next source
publisher invalidates the file, rather than manufacturing a working stream.
The firmware still applies its independent boot-time and 60-second
anti-stale checks, and **cannot infer a speaker/microphone test passed**.

## Private producer and activation boundary

The existing opt-in `CATPLAY_PRIVATE_SNAPSHOT_EXPORT=1` route, which is
unset by default, now also publishes **`audio-v1.json`** under the fixed,
trusted, owner-0700 `/run/catplay` directory. It uses the same exclusive
producer lease, atomic rename of an owner-0600 inode, and existing bounded
5-second reconcile cadence as `status-v1.json`, `events-v1.json`, and
`headunit-v1.json`. Unlike other status files, the audio cap is **4,096
bytes** to match the firmware's strict `/api/v1/diagnostics/audio` reader.
The exporter removes any previous audio file at producer start, whenever
no current valid stream/heartbeat exists, on session disconnect at the next
publish, and on graceful shutdown. **A forced crash still relies on the
firmware's 60-second TTL**, not an instant liveness proof.

Enabling it on the V851SE requires the firmware integration owner to verify
shared UID/private directory access, correct ARM ABI and memory/flash size,
actual CarPlay audio event ordering and codec/routing behaviour, source
freshness under stalled loops, producer crash/boot tests, local HTTP
Host/Origin safeguards, and the independently pinned static UI. No live
consumer, USB reset, firmware update, playback probe or microphone
recording was started by this change.

## Host-only verification

- Native Cargo library tests: **75 passed**, including source DTO privacy,
  successful-car-setup versus real Start, actual `AudioPlayerEvent` Start /
  Pause / Stop callback propagation, 2-level generation fencing, snapshot
  0600 permissions, stale/unavailable unlink, restart invalidation, atomic
  replacement over a symlink and 4-KiB cap.
- Single-job offline native `cargo check` for the entire `catplay_c2a`
  package (library and binary), plus direct rustfmt verification, pass.
- Does **not** assert genuine V851SE source evidence, on-target timings,
  microphone origin, underrun counts, actual speaker audio or FEL recovery.

The remaining audio improvements belong to future **actual audio stream
instrumentation** (e.g. counted underruns and measured buffers), not to
relabeling unknowns as zero or adding UI sliders.
