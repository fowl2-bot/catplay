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

## Receiver IPC and session-owner checkpoint

Pinned UxPlay source 48f5ce47 supports explicit -rc configuration selection,
random PIN authentication, video-only mode, and a caller-specified RTP
payloader tail. Candidate video pipeline:
    pt=96 ssrc=<epoch-specific SSRC> mtu=1400 config-interval=-1 ! rtpstreampay ! fdsink fd=0 sync=true

References: https://gstreamer.freedesktop.org/documentation/rtp/rtpstreampay.html
and https://gstreamer.freedesktop.org/documentation/coreelements/fdsink.html .
The tail is generated only from typed configuration, not arbitrary user
pipeline text. UnixStream::pair passes the child endpoint as writable fd 0;
no filesystem socket name or TCP/UDP media listener is needed. Stdout and
stderr remain separate protected diagnostics (PIN handling/draining is an
owner responsibility); no persistent recording or ambient UxPlay rc/plugin
environment is imported. ReceiverChild implements close/kill request and
separate reap. The direct child is owned; arbitrary subprocess trees are not
managed. The dedicated supervisor must observe EOF/process exit, framing
error and session termination, invalidate the media generation and stop/reap.
Do not put blocking stop/drop in the display event loop.

FramedRtp handles RFC 4571 partial headers/payloads, concatenated records,
legal null records, bounded work and allocations, deadline from first
partial byte, malformed lengths, EOF and permanent framing failure.
The process/socket ownership test runs only a short local shell fixture
writing a synthetic record on inherited fd 0; it never runs UxPlay.

VideoSession composes VideoIngress and HandoffQueue under an explicitly
supplied, epoch-bound eligibility snapshot. Default freshness 250 ms is
a proposed policy bound, NOT a measured vehicle safety guarantee.
Unknown/denied/stale or regressing evidence fails closed. The owner must
tick even when idle; check_write checks the exact in-flight epoch and PTS.
A terminal outcome is latched and any delivered frame requires transport
reset on revocation. Session release accounting remains available for the
old consumer but cannot reactivate the session.

Important gaps: private IPC authenticates the process endpoint, not the
phone or the per-connection source identity. Stock UxPlay may accept a new
client in one process; an SSRC configured in GStreamer is not proof of
sender identity or session continuity. Before runtime enablement establish
an explicit authenticated connection lifecycle and stop/restart on a
client transition, with a new source generation. Do not scrape logs as a
security authority. PIN presentation must be private and nonpersistent.
The candidate GStreamer pipeline and inherited fd=0 convention still need
a real host UxPlay/GStreamer compatibility and resource test. No such
binaries were present on DawnHA PATH. Audio remains separately implemented
but the video-only process plan does not export it. Vehicle authority,
transport owner and actual socket-write/blanking integration remain
unverified. No vehicle output is enabled.

Verification: 35 standalone Rust tests and 41 exact-source harness tests
(including the same 35, two adapter tests and four existing CatPlay tests)
passed with warnings denied. 52 Python reference tests passed. No live
receiver, firmware, network configuration or vehicle changes.

## Native-first pivot (2026-11-25)

See [architecture decision](../../docs/AIRPLAY-NATIVE-ARCHITECTURE.md).
NativeVideoIngress and the common VideoSession now accept direct decrypted
AVC without the RTP/GStreamer process. Host tests use a real encoder
fixture and caller-supplied local presentation timestamps; no live native
AirPlay server, handshake, network or screen integration is claimed.

Verification: 43 standalone Rust tests, 49 exact-source integration harness
tests (includes the standalone suite), and 52 Python regression tests pass.
The direct path proves in-place conversion of the actual H.264 fixture
and shares the same session expiration and transport reset tests.
ISSUE-198 now delegates the work to a separate checkout under orch v2.
Provisioning requires the chat's real stable identity; the shell does not
expose it. This checkpoint therefore remains in the original isolated
scratch checkout. Preserve its commit ancestry during later migration.

## Orch v2 migration and native framing

ISSUE-198 is now provisioned in
`/data/workspace/catplay-airplay-delegated`, branch
`work/catplay-airplay`. All four scratch commits through cf53af0 were
fast-forwarded without modifying the original checkout; baseline tests
and publication to the canonical DawnHA remote succeeded through orch.
The worker uses a scoped self-reported local identity, not a
platform-attested ChatGPT identifier.

MirrorDecoder now validates native mirroring framing before payload
allocation, drops opaque reports without allocating their bodies, and
terminates immediately on a suspension header. It retains raw sender
timestamps and encrypted picture bytes for the future existing CatPlay
transport/clock integration. See the architecture document for boundaries.

Verification: 49 standalone Rust tests, 55 exact-source harness tests
(including the standalone suite), and 52 Python regression tests passed.
All suites have recorded orch test evidence. The full workspace and
live device remain untested.

## Native connection composition

`NativeMirrorSession` combines bounded framing, codec ingress and
revocable output ownership. `ClockBoundMirrorMedia` bridges the existing
CatPlay clock API with an owned cipher callback. Session tests use a
synthetic cipher and actual encoded H.264 fixture; real pairing, negotiated
cipher, socket binding and car transport integration are still outstanding.

Verification: 54 standalone Rust tests passed, 68 of 69 exact-source tests
passed (one unchanged existing PLL drift test fails with DISABLE_PLL=true;
68 passed with that specific test excluded), and 52 Python tests passed.
No new dependencies or device changes.

## Verified control and peer binding checkpoint

New opt-in hooks are in catplay_carplay's pairing, AppleTV receiver and
screen receiver code. Real catplay_carplay Cargo check passed (private
target/airplay-cargo). The source harness control-source-check.rs passes
6 tests; native media suite passes 54 tests. The new actual HAP tests
remain unrun because the existing mockall dev-dependency graph needs
uncached downcast 0.11.0. No runtime call sites or discovery changes.

## Authenticated picture checkpoint

The AEAD path now uses the existing CatPlay ChaCha screen codec, strict
record bounds and the native admission/session/clock layer.
Real offline locked cargo check passed for catplay_carplay and for
catplay_c2a --no-default-features. Default-feature C2A is blocked by
uncached tikv-jemalloc-sys; four new real-cipher unit tests are unrun
because of the uncached dev-dependency graph. Regression suites: 54
standalone media, 6 control, 52 Python passed. No runtime call site,
advertisement, hardware use or new dependencies.

## Reverse TCP owner

The nonblocking reader and authenticated connection owner now implement
bounded reads, endpoint checks, EOF and terminal teardown. C2A check
passed, standalone media tests 57/57 (including three loopback reader
tests). The owner tests need the actual codec library. Run
`experiments/airplay/test-real-codec.sh socket_tests` with the native
toolchain environment. The isolated probe resolves without the
uncached dev dependencies but native compilation timed out in the
bounded runs; retained private cache, tests not yet executed.

## Car-facing write boundary

The exclusive bridge uses the existing CatPlay output codec and
ScreenWireWriter to check the exact in-flight identity at every real
TCP write. Four new writer loopback tests pass (61 standalone media
tests total), C2A no-default-features cargo check passes. Added a
two-socket actual-cipher fixture to test-real-codec.sh; full linked
harness tests remain unexecuted due to bounded native build time.
The live RTSP and screen ownership integration remains disabled.

## Linked real-codec and display ownership checkpoint

The isolated real-library harness builds and runs successfully with
the native toolchain: 74/74 tests, including actual encrypted TCP
forwarding, idle expiry, both-socket teardown, tag/AAD/body tampering
and replay rejection. First uninterrupted build took 1m49s; previous
short timeouts restarted native compilation. Reproduction:
`experiments/airplay/test-real-codec.sh` with the private native-host
environment. Existing C2A no-default-features check passes. Four
display ownership state tests are included. Real RTSP negotiation
and authority/remote-restoration integration remain disabled.

## Exclusive transmitter transport checkpoint

The opt-in transmitter SETUP returns a fresh negotiated exclusive
socket/codec/clock/lease. Release and transmitter destruction close
the actual TCP stream. Real-codec harness 76/76 passed; C2A
no-default-features locked offline check passed. RTSP peer transaction
tests, CarManager scheduling and live activation are outstanding.

## CarManager negotiation checkpoint

The exclusive reservation now schedules the actual transmitter
SETUP and routes matching completions into the lease-owning bridge.
Revocation rejects late results and requires teardown plus separate
safe restoration acknowledgment. Linked harness 77/77, including
expiry-only pending source tests; C2A no-default-features check
passed. No live receiver activation or actual RTSP peer tests.

## Verified receiver and owner handoff checkpoint

The linked real CatPlay harness passes 88/88 (69 standalone core
tests). Includes actual signed PairVerify and restricted SETUP
dispatch through the real receiver, bounded single reverse TCP
offer, control revocation, sticky authority feed and bounded
local owner port. Locked offline C2A no-default-features check
passes. No default listener, advertisement or live activation.
Real car RTSP peer, trusted parking/restoration and audio/device
compatibility remain follow-on validation and implementation.
