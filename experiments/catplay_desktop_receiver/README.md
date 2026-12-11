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
  Output reads are ownership-epoch tagged and validated under the same
  state lock that consumes the rings (`read_pcm_epoch`), so a stale
  callback cannot drain a revoked/reacquired stream with the same id.
  `Desktop::read_pcm_epoch_activity` adds the receiver activity of the same
  interval: it returns `Some(activity)` only for an accepted read and `None`
  for a refused one, with the activity computed under the same lock as the
  returned PCM.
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

Canonical Linux offline verification from the repository root:

```sh
scripts/test-desktop-receiver.sh
```

The wrapper automatically loads DawnHA's existing
`/data/workspace/v851se-runtime-tooling/native-host-env.sh` (private native
compiler, OpenSSL/pkg-config sysroot and Cargo cache). Override the environment
file with `CATPLAY_NATIVE_HOST_ENV`, or the build cache with `CARGO_TARGET_DIR`.
On ordinary Linux hosts it uses the system development libraries (including
OpenSSL, audio and window-system headers); see `Dockerfile.ci` for the complete
dependency list. The wrapper checks OpenSSL discovery before compiling and
never installs packages. Arguments are forwarded to the locked offline test
command. Use the appropriate Orch shared-build reservation for the provisioned
cache. Do not replace this command with bare cargo on DawnHA.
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

### Offline multi-receiver presentation (#839)

`split_binding::SplitBinding` is an offline CPU reference adapter for two
independent, existing `Desktop` receiver objects. Each slot owns its
H.264 decoder, one due raster and at most one pending decoded raster.
Binding rejects aliases of the same receiver; the caller owns transport
lifecycle and exclusive consumption of each receiver's video queue.
A new receiver or generation receives a new pane incarnation even when
receiver-local numeric IDs overlap. HID uses the actual receiver's
generation-fenced input methods; revocation removes the old raster,
focus and contact without routing a release to a new receiver.

The adapter has one presentation owner and one bounded software decode
worker per pane. At most one encoded access unit is outstanding per lane;
a stalled decoder or future presentation deadline cannot block the peer.
Rebinding does not spawn another lane while the old one is still live.
Late results carry their original incarnation and are discarded, and workers
never own a receiver or an input handle. Dropping a lane disconnects its
channels; a stuck codec thread cannot be forcibly terminated by Rust.
This is not yet a production native compositor: native multi-pointer
capture, HEVC/GPU rendering and audio/mic arbitration are separate
integration work; final-submit revalidation is provided by the shared
native window driver (#845, below). No radio or devices
are opened by the adapter or its integration test. Existing single-phone
startup is untouched.

```sh
scripts/test-desktop-receiver.sh --test stability_harness split_binding_real_receivers_protocol_to_hid -- --nocapture
```

The test drives genuine encoded frames through two real receiver screen
sinks, then decodes and composes their independent queues and verifies
the actual serialized HID commands on separate in-process RTSP drains.

### Actual receiver offline native split preview (#845)

The opt-in `split_binding::run_native` uses the same native window driver as
the synthetic preview but binds two actual Desktop instances. It returns
exact displayed session tags and validates them at both UI and HID
boundaries. Focus/layout/resize cancellation sends neutral reports to the
old owner before accepting fresh edges. Per-pane decode failures are
retained and exposed via `SplitBinding::pane_error` without shutting down
the peer pane. Single-receiver startup is unchanged.

For a local offline example (no devices, radio, speaker or microphone):

```sh
cargo run --offline --locked --manifest-path experiments/catplay_desktop_receiver/Cargo.toml --example split_receiver_preview -- --headless
```

Omit `--headless` for the resizable native window (Tab changes layout,
Escape closes); `--smoke` requires both panes to be submitted in a short native
window run. The example uses two independent synthetic protocol producers
and the same local AirPlay sink fixtures as the stability integration test,
rather than bypassing the actual receiver's queues. On DawnHA, source the
canonical native host environment before running Cargo. The native path is
CPU reference rendering; physical multitouch, GPU, sound and real concurrent
wireless connectivity are still separate.

### Exclusive split microphone focus (#875)

Binding a Desktop claims it exclusively for that split presenter and opts it
into managed capture focus with no grant. A same-pane repeat bind is
idempotent, and a second presenter cannot steal the claim. Session
incarnations are process-unique across presenter instances. Existing
explicit microphone consent and capability advertisement are retained, but
recorder creation requires an explicit `SplitBinding::grant_microphone` for
the current displayed session. A grant authorizes a fresh recorder, not
device startup; the existing negotiated duplex/main-audio ownership,
capture permission and reconnect checks still apply. Switches revoke all
previous capture leases synchronously before granting a new destination.
Screen generation/epoch changes, removal, consent removal and device
selection changes revoke managed focus. A stale grant cannot authorize a
replacement, including A/B/A changes. Dropping or unbinding the split
presenter leaves the receiver managed and denied; construct a fresh Desktop
for an unmanaged single-source session.

This API is offline-testable and not connected to a native microphone
selection UI. It does not mix microphones, route playback into capture,
or change advertised duplex capability merely because focus changes.
A phone may need to renegotiate its recorder after a focus switch.
