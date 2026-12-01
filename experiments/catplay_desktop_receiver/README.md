# CatPlay desktop receiver adapter (ISSUE-373)

Reuses AirPlayReceiverSink, ScreenReceiverSink, AudioPlayer,
AirPlayReceiverHandle and RingConsumer from CatPlay. No protocol rewrite,
server, radio, auth backend or real device action. This crate is separate
from the presentation workspace to allow its native Windows build while
CatPlay's protocol dependency graph is still being ported.

Linux offline verification from this directory:
```sh
cargo test --offline --locked
```
DawnHA: use the existing native-host-env.sh toolchain/sysroot. The lockfile
was derived from the parent CatPlay lock to retain pinned dependencies,
including yanked spin 0.9.8; fresh lock generation is not supported offline
until the upstream dependency resolves. The root lockfile is untouched.

Application integration once portability is ready:
- Construct Desktop, use desktop.sink() as the receiver sink factory.
- Enable catplay_desktop's desktop feature in the application's manifest.
- On the main window thread call
  catplay_desktop::presentation::run_source(Arc::new(desktop.clone()),
  "CatPlay", true, None). Receiver runtime stays on its own worker.
- Existing authorized receiver bootstrap remains responsible for radio,
  authentication, network and shutdown. It must stop its session when the
  window exits. No executable live bootstrap included here.
- The common PresentationSource trait carries generation-scoped video,
  decoded PCM stream identity, HID reports, ownership and decoder errors.
  Receiver forwards Annex B H.264, prepends negotiated SPS/PPS at IDR,
  validates geometry/config, uses monotonic presentation deadlines, requests
  a fresh keyframe after resets. Unsupported framing/HEVC rejected.
- Only one screen and one mono/stereo 16-bit main/general audio stream.
  Alternative streams and alt display remain unsupported. Duplex is disabled
  by default. An application that has obtained explicit user consent may
  enable the `cpal-capture` feature and use
  `Desktop::with_cpal_microphone(permission, MicrophoneConfig::default)`.
  The factory creates a fresh source per negotiated stream. The device opens
  only on negotiated Start; ownership loss, disconnect or playback teardown
  revokes the microphone lease and terminates the recording transport.
  The default config requires an exact device PCM rate/channel match; supply
  a fresh converter in the factory for other formats. No recording to disk.
  PCM callback is nonblocking; contention yields silence without consuming
  the ring. Audio device/resampling/mixing/drift policy needs further work.
  Touch gated on current generation and authoritative screen ownership;
  invalidation releases the last touch. Stale drops cannot clear new streams.

Acceptance boundary: synthetic presentation and receiver trait adapter tested
offline. Actual Windows receiver link depends on follow-up portability
beyond ISSUE-338's approved initial patch. Real wireless interoperability
remains separately gated by ISSUE-336. No claim of production-grade
rendering, audio device validation or real CarPlay pairing.
