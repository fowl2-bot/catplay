# CatPlay desktop receiver adapter

Reuses AirPlayReceiverSink, ScreenReceiverSink, AudioPlayer,
AirPlayReceiverHandle and RingConsumer from CatPlay. No protocol rewrite,
server, radio, auth backend or real device action. This crate is separate
from the presentation workspace to allow its native Windows build while
CatPlay's protocol dependency graph is still being ported.

## Multi-stream audio mixing (ISSUE-465)

- Examines actual `StreamType`/`AudioType`/mode ownership and `RingConsumer`
  contracts from `catplay_carplay`.
- Supports concurrent **main/general** (`GeneralAudio`, `MainAudio`,
  `MainHighAudio`) and **navigation/alternate** (`AltAudio`) playback when
  negotiated. One active stream per role slot; same-role conflict returns
  `StreamConflict`.
- Preserves per-stream generation/ownership and stop/stale-drop isolation:
  each `AudioPlayer` instance owns its stream id; stale stop/drop/events do not
  affect a replacement stream.
- Duplex microphone is disabled by default. Explicit user consent and a fresh
  microphone factory are required for a negotiated main/general duplex stream.
  Main ownership loss, stream teardown or session close revokes its lease.
  Alternate audio remains playback-only.
- Bounded nonblocking callback: `read_pcm` uses `try_lock`, no heap
  allocations, fixed stack scratch, and fills silence on contention.
- Per-role mode gating: main follows `AirPlayModeState.main_audio`; alt/nav
  follows turn_by_turn/speech mode policy, independent of main ownership.
- Saturating i16 mix with explicit headroom/ducking policy: when
  navigation/alternate prompt is active alongside main/general, main is ducked
  (-6 dB) and alt remains full scale; alt alone is not permanently attenuated.
  Prompt activity uses hold/release based on real ring/timeline input, not only
  Start/Pause events.
- Normalizes rates/channels to stable desktop output (48 kHz, stereo, i16) via
  the shared #463 `AudioConverter` seam (`catplay_desktop::audio`) on the exact
  stacked candidate, with bounded rate validation, carry-aware new-input
  accounting, and no callback allocations. Substantial DSP remains in the shared
  converter; receiver adapter owns role/generation isolation and mixing policy.
- Preserves `PresentationSource` API: `audio_format()` returns the stable mixed
  output format/id; `read_pcm(id, out)` renders the mixed output.

## Verification

Linux offline verification from this directory (requires existing Cargo deps
and system OpenSSL headers for the transitive catplay_carplay graph):

```sh
CARGO_NET_OFFLINE=true cargo test --offline
```

DawnHA: use the existing native-host-env.sh toolchain/sysroot when available.
The lockfile was derived from the parent CatPlay lock to retain pinned
dependencies, including yanked spin 0.9.8; fresh lock generation is not
supported offline until the upstream dependency resolves.

## Application integration

- Construct `Desktop`, use `desktop.sink()` as the receiver sink factory.
- Enable `catplay_desktop`'s `desktop` feature in the application's manifest.
- On the main window thread call
  catplay_desktop::presentation::run_source(Arc::new(desktop.clone()),
  "CatPlay", true, None)`. Receiver runtime stays on its own worker.
- Any real receiver binary must dispatch `--audio-helper-session` before normal
  arg handling / radio / auth bootstrap. Use the actual dispatch surface:
  `if let Some(code) = catplay_desktop::audio_session::maybe_dispatch_audio_helper_from_env() { std::process::exit(code); }`
  (Linux, `catplay_desktop` desktop feature). This is required for elevated
  session-helper audio and avoids duplicating dispatch logic.
- Existing authorized receiver bootstrap remains responsible for radio,
  authentication, network and shutdown. It must stop its session when the
  window exits. No executable live bootstrap included here.

## Acceptance boundary

Synthetic presentation and receiver trait adapter tested offline in this crate.
Actual Windows receiver link depends on follow-up portability beyond the
approved initial patch. Real wireless interoperability remains separately
gated. No claim of production-grade rendering, audio device validation or real
CarPlay pairing. No live audio/radio/device changes performed.
