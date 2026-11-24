# AirPlay integration scratch checkpoint

Base: 490b7a9ebc4ba6cf2bd4a2a8fb9935130ef7a960. Role: carplay.airplay.
Offline isolated checkout only; publication disabled pending scoped orch provisioning
(ISSUE-181). No firmware, device, services or third-party code changed.

## Design decisions

- Reuse UxPlay as a separately licensed process; inspect compressed H.264 export
  first. Do not load GStreamer decoders/encoders unless required by evidence.
- Existing OverlayManager is the sole car-screen owner. ScreenProxyOp is coupled
  to the iPhone receiver handle; give the new source an independent typed input,
  not a fake AirPlayReceiverHandleRef.
- ScreenTransmitProxy queues config and frames separately and its needs_keyframe
  flag is cleared after the first successful push, not per producer switch.
  A parked permit check before enqueue alone cannot prevent already queued
  video from appearing after revocation. Source-generation tagging and an
  atomic discard/blank or safe-source handoff at the actual transmit boundary
  are required before enabling video. Do not assume car motion telemetry exists.
- CarPlay Pts wraps monotonic Instant; AirPlay NTP/RTP timestamps need explicit
  clock correlation. Config is AvccConfigExtended, not merely SPS/PPS bytes.
  AnnexBIter in the pinned base expects four-byte start codes. Normalize at
  ingress before using it; do not reinterpret RTP fragments as complete frames.
- admission.rs is an unconnected, std-only, synthetic prototype. Its toy limits
  are not device measurements. Its permit is not a real vehicle safety authority;
  no actual codec, SPS geometry, slice boundaries or DRM validation is provided.
  All loss/recovery needs a new epoch and fresh IDR. This prototype must not
  be linked into the runtime until these missing checks and source switching
  are implemented.
- Next: examine UxPlay's RTP payload/marker and clock contracts, implement
  bounded depacketizer tests, integrate actual CatPlay AVCC configuration,
  add transmitter queue invalidation and priority safe-source handoff.
  Audio is separate; do not claim synchronization.

Test command when rustc is available:
    rustc --edition=2024 --test experiments/airplay/admission.rs -o /tmp/airplay-admission-tests
    /tmp/airplay-admission-tests

No Rust compiler was available on PATH on DawnHA at checkpoint.

## Checkpoint 2026-11-24

The pinned UxPlay source (48f5ce47, available at
/tmp/catplay-aa-proxy-review-20261122/UxPlay) documents -vrtp and -artp.
renderers/video_renderer.c:383-387 uses rtph264pay in the inspected branch;
do not advertise HEVC yet. audio_renderer.c:192-196 explicitly converts to
S16BE, 44100 Hz, stereo before rtpL16pay. No service was started.

Executable stdlib reference modules (not the production implementation):
- rtp_reference.py: fixed SSRC and PT, RTP v2 header/extension/padding,
  single NAL/STAP-A/FU-A, marker-delimited units, hard byte/packet/NAL caps,
  discontinuity handling, integer 90kHz clock with fractional carry.
- h264_config.py: conservative progressive 8-bit 4:2:0 profile subset,
  SPS/PPS geometry and ID parsing, staged config, I/P slice checks.
  Not full H.264 conformance validation; no scaling matrices, B slices,
  interlaced pictures or multiview. These are policy choices, not car limits.
- wire_reference.py: AVCC config record and length-prefixed NAL roundtrip,
  keeping SPS/PPS out-of-band. Does not implement transport or encryption.
- session_reference.py: epoch-scoped permit and bounded queued/in-flight
  frames/bytes, expiry on idle tick, rejection at serialization/write
  boundary, revoke requires fresh epoch, simulated close + safe handoff.
- audio_reference.py: L16 to signed stereo samples, sample-clock continuity,
  sequence wrapping and explicit 44.1k stereo capability requirement.
  No resampler or A/V sync; separate RTP arrival times cannot provide sync.

Fixture sample.b64 is an original black 320x240 baseline H.264 stream
(two frames, three slices per frame), generated locally using FFmpeg/libx264,
with SEI removed and four-byte Annex-B starts normalized.
Decoded SHA256: 66cca1e59eeb8200ae2eecda2475ad926cb87c0c01819dd3a4e81c7c6b0459b9.
FFmpeg decoded both frames in a separate host sandbox; each yielded
115200 YUV bytes, MD5 8e4dd5c5c31a54672e30503f6ee13321.
No phone content or external media fixture.

Test:
    cd experiments/airplay
    PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -v
DawnHA has no rustc on PATH; admission.rs remains uncompiled.
The Python test models are validated but not linked into CatPlay.

## Production integration plan and unresolved boundaries

1. Use a local authenticated/private IPC endpoint, with explicit receiver
   lifecycle and negotiated PT/SSRC. UDP loopback alone does not authenticate
   the source. Start with H264 video-only. Do not claim DRM compatibility.
2. Port the narrow tested ingress contract to Rust; existing CatPlay
   AnnexBIter only accepts four-byte starts. Consider existing RTP/H264
   libraries before adding a handwritten production depacketizer.
3. Construct EncodedVideoFrame with Pts(Instant), dimensions from SPS,
   AvccConfigExtended { hevc: false, avcc: AvccConfig { nal_size_len: 4,
   sps_pps: ... }, video_latency, width, height, respect_timestamps: true },
   explicit is_keyframe, empty header_buf/chacha_tag_buf. Do not copy
   encrypted headers from a different session. ScreenFrame::video_proxied
   already converts AnnexB to AVCC and encodes local media-clock timestamps;
   ScreenTransmitSession owns the proper codec and encryption. Preserve
   actual negotiated codec and head-unit capabilities. Receiver-side
   video_decode detects keyframes from the first NAL, so keep parameter sets
   in config and verify metadata/SEI handling before assuming compatibility.
4. OverlayManager needs explicit source ownership with safe priority for
   car-native camera/UI and fresh IDR/config on every handoff. Its current
   iPhone source is coupled to AirPlayReceiverHandleRef; never fake that
   handle. Frame submission must not block the safety/ownership event loop.
5. ScreenTransmitSession::reconcile serializes ALL pending ops into
   TcpSinkBuffer composites; TcpSinkBuffer::is_writable returns true
   unconditionally. tcp_helper_task flushes those composites separately.
   Queue-only invalidation cannot retract serialized bytes. Existing
   ciphertext may have consumed nonce state and a partially written TCP
   frame cannot simply be dropped. Bound both queues by bytes and frames;
   add a source generation check at actual write boundary. If revoked with
   serialized/in-flight media, terminate that stream safely instead of
   deleting arbitrary ciphertext; verify the head unit blanks or switches
   to safe content. Remote/kernel/head-unit buffering cannot be recalled,
   and the reference's safe_handoff_observed hook is NOT proof.
6. Identify reliable parked/focus authority with freshness timeout and
   fail-closed behavior. Do not use phone state, arbitrary dashboard
   toggles, speed alone, or lack of traffic as proof of parked. No authority
   is established on this base; no runtime enablement.
7. Audio: pinned CatPlay AudioProxyUtil uses PcmProxyPlayer and opens
   negotiated car stream; audio_info filters by car capabilities and
   does not resample. Direct 44.1k stereo path only if negotiated.
   Otherwise use a proven resampler (not silent sample-rate relabeling).
   Shared clock correlation and focus/ducking/camera handling required.
8. Measure actual UxPlay/GStreamer runtime dependencies, process RSS/PSS,
   queue high-water marks, CPU, thermal limits and same-radio coexistence
   on separately authorised target tests. Toy reference budgets
   (512 KiB/AU, 1 MiB queued+in-flight, 3 frames) are not measurements.

## Rust implementation checkpoint

The std-only ingress now lives in the actual catplay_c2a source tree
(`src/airplay/`), exported through lib.rs. The separate `airplay_adapter.rs`
builds the real EncodedVideoFrame type, preserving epoch, local PTS, validated
configuration, and explicit keyframe flag. It checks caller-supplied
negotiated H.264 capabilities; it does not enable a screen producer.

- RTP assembly writes fragments in-place into one bounded allocation.
- Codec parsing reads only necessary RBSP header bytes, shares immutable
  config across frames, verifies same-picture slice identity and removes
  parameter sets from pictures in place. Initial deltas are dropped while
  waiting for SPS/PPS and IDR. After activation, discontinuities latch
  failure. Unsupported codec features remain explicit errors.
- VideoIngress combines depacketization, codec state, local video clock
  and epoch-scoped failure. AudioIngress writes into caller-owned i16
  storage and rejects incompatible negotiated rate/channels.
- HandoffQueue bounds pending and in-flight retained frame allocations,
  rejects stale timestamps and generation mismatches, and requires an
  exact epoch/PTS release acknowledgment. Any invalidation after delivery
  requests transport reset. This does not bound the separate TCP serialized
  queue, establish vehicle permission, or attest that the car screen cleared.

Host verification: Rust 1.100.0, rustfmt, warnings denied. 22 standalone Rust
tests passed; 28 tests passed with the exact pinned CatPlay AVCC, NAL, PTS
and video-frame source modules plus cached bytes/log/exp-golomb dependencies.
That second suite includes the 22 ingress tests, 2 adapter tests and 4
existing CatPlay tests. The full cached catplay_carplay rlib dependency graph
was incomplete (E0463); full workspace Cargo build remains unverified.
The minimal harness uses a dummy ScreenFrame only for an unused rustdoc
import. No transport or firmware build was performed.
The original 52 Python reference tests still pass.

On DawnHA, use the existing private Rust toolchain and linker wrapper:
    B=/data/workspace/v851se-runtime-tooling
    export PATH="$B/rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin:$B/bin:$PATH"
    export ZIG_GLOBAL_CACHE_DIR="$PWD/target/zig-cache"
    experiments/airplay/test-rust.sh

Next production work: authenticate the UxPlay IPC receiver and control its
lifecycle; wire ownership through OverlayManager; bound serialized TCP
backlog and enforce generation/permission checks at the transport boundary;
prove a safe car-native handoff. No live mirroring should be enabled before
these are established. Actual vehicle capability and parked evidence remain
unverified. Full crate compilation, dependency/licence review and target
resource measurements remain necessary before declaring production ready.
