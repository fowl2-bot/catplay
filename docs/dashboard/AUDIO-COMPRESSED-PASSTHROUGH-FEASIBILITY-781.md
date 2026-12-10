# Compressed Audio Passthrough Feasibility (CatPlay #781)

Status: offline source audit / feasibility design only. No live receiver, dongle,
audio device, radio, firmware, or network test was run. No runtime fast path is
implemented by this issue; PCM remains the default and only supported behavior.

Reviewed source (CatPlay `cb8dbf972e389f137fee54246a3fb4c9275f01d8`, main):

- `c2a/catplay_c2a/src/proxy_rpc/audio_info.rs` (`filter_audio_sample_rates`)
- `c2a/catplay_c2a/src/audiov2/audio_proxy.rs` (`AudioProxyUtil::open_audio`)
- `c2a/catplay_c2a/src/proxy/pcm_proxy.rs` (`PcmProxyPlayer` / PCM bridge)
- `carplay/catplay_carplay/src/carplay_rx/sink/audio_defaults.rs` (RX `/info` defaults)
- `carplay/catplay_carplay/src/carplay_tx/exclusive_audio.rs` (exclusive TX ownership)
- `carplay/catplay_carplay/src/audio/backend_eval.rs` (offline codec/protocol evaluation)
- `carplay/catplay_carplay/src/rtp/play/rtp_session.rs`, `rtp_player.rs` (RX decrypt+decode)
- `carplay/catplay_carplay/src/rtp/record/rtp_recorder.rs`, `rtp_session_tx.rs`,
  `rtp_tx_pacer.rs` (TX encode+encrypt+pace)
- `carplay/catplay_carplay/src/rtp/rtp_cipher*.rs` (independent RX/TX RTP crypto)

Related: #505 latency measurement boundaries (no conflated timestamps), #232 route-probe
prior art, #240/#260 secure-context probe, #281 negotiated anchor provenance,
`docs/dashboard/AUDIO-PIPELINE-OBSERVABILITY-2026-11-25.md`.

## 1. Current negotiated PCM bridge (source-backed)

1. **Advertisement (/info).** `setup_audio_defaults` advertises AAC-LC stereo
   44.1/48 kHz for `MainHighAudio/Media` output unconditionally on the normal path.
   It also advertises PCM capabilities for other stream/audio types (Opus masks were
  removed under #956 / PR #624, because the implemented setup path does not permit Opus) and 250 ms
   input/output latency micros matching the scheduling floor.
2. **Capability filter.** `filter_audio_sample_rates` filters iPhone-offered
   output formats by the car's PCM sample-rate consumability. It maps
   `MainHighAudio` to `MainAudio` for the car PCM lookup. It removes rates that
   the car cannot consume as PCM (including compressed-offered rates where PCM is
   absent), but it does not authorize a compressed TX format.
3. **Proxy open.** `AudioProxyUtil::open_audio` converts the selected format to
   its PCM ASBD (`AudioFormat::try_from(pcm_format)`), drains old teardown, opens
   `PcmProxyPlayer` rings, registers revocation, maps `MainHighAudio` to
   `MainAudio` for car SETUP, fixes downstream PCM latency to 32 ms (75 ms branch
   is unreachable after remap), calls `car.setup_audio(...)` with a PCM player and
   optional PCM mic recorder, then marks status configured.
4. **RX path.** `RtpSession<C: AudioDecoder>` receives/decrypts RTP and
   `RtpPlayer` applies negotiated RX buffering, late-packet rejection,
   sequence-loss counts and timestamp-gap silence before decode into a PCM sample
   ring. Ring capacity is `latency + 1000 ms`.
5. **Bridge.** `PcmProxyPlayer` transfers PCM `i16` samples from source ring to
   destination ring only when both ends are ready; it observes queue stats, pauses
   on stop/pause, and owns revocation/teardown guard installation.
6. **TX path.** `AudioEncoderDispatch` requires LinearPcm input; `RtpRecorder`
   owns RTP header/sequence/timestamp generation and `RtpTxPacer`; TX RTP session
   encrypts/sends. Runtime encoding supports PCM/AAC/Opus depending on build
   features, not ALAC.
7. **Ownership/duplex.** Car TX audio is exclusive (`exclusive_audio.rs`). Mic is a
   distinct PCM recorder/player path. No compressed duplex path exists.

Consequence: the current bridge is decode-to-PCM then (for compressed TX modes)
re-encode. For AAC-LC this adds codec delay/priming and lossy generation; for PCM
fallback it retains decode cost but avoids compressed re-encode. No shared
compressed-packet forwarder exists.

## 2. Feasibility matrix (conservative)

| Candidate | Direction / scope | Protocol / source evidence | Packetization / timing evidence | Crypto / ownership evidence | Verdict |
|---|---|---|---|---|---|
| AAC-LC 44100 stereo, MainHighAudio/Media -> MainAudio/Media | Output only (car speakers) | RX `/info` advertises it; `backend_eval::evidenced_setup_path_permitted` records AAC-LC as evidenced only for MainHighAudio (offline advertisement/setup evidence, not runtime SETUP acceptance); filter maps MHA to MainAudio PCM capability | **Insufficient.** ASBD frame size is 1024 samples (23.22 ms @44.1k) but no evidence that source RTP uses one frame/packet, no source-to-car packet duration/priming contract, no timestamp/seq rewrite model tested | **Insufficient.** RX/TX cipher sessions independent; would need decrypt then TX re-encrypt with TX-specific nonce/AAD/header rewrite; no tested forwarder | **Future candidate only, fail-closed.** |
| AAC-LC 48000 stereo, MainHighAudio/Media -> MainAudio/Media | Output only | Same as 44.1k; 21.33 ms frame duration (1024 samples at 48 kHz) | Same gaps | Same gaps | **Future candidate only, fail-closed.** |
| AAC-ELD (any rate/channels) | Any | Not advertised by the CatPlay setup path; `backend_eval::evidenced_setup_path_permitted` rejects it and it is not an opt-in candidate. Runtime decode is separate: `RtpReceiver::init_codec` can build an FDK-AAC ELD decoder when `aac_dec` is compiled (default), which is decoder availability, not negotiation evidence. | No packetization/priming mapping | No TX path evidence | **Not feasible / not supported.** |
| ALAC (any variant) | Any | Not advertised; `evidenced_setup_path_permitted` rejects it. Runtime decode is separate (`alac` feature), and runtime TX does not support ALAC encode. | Unknown | Unknown | **Not feasible / not supported.** |
| Opus (mono) | Any | Not advertised in `/info` since #956 / PR #624; `backend_eval::evidenced_setup_path_permitted` rejects Opus on the implemented setup path. Not a MainHighAudio compressed passthrough candidate; mono only | Different frame/packet model; no passthrough mapping | Independent sessions | **Not feasible for #781 passthrough scope.** |
| PCM (all currently filtered rates) | Existing path | Implemented and filtered by car PCM consumability | Implemented via RTP decode/player/recorder/pacer | Implemented independent RX/TX sessions | **Required default/fallback.** |
| Duplex / mic / telephony / Siri | Input or duplex | Distinct PCM mic path | No compressed duplex evidence | Ownership/latency constraints stricter | **Not feasible; force PCM fallback.** |
| Format mismatch, unknown negotiation, duck/mix/DSP/conversion needed | Any | N/A | N/A | N/A | **Not feasible; force PCM fallback.** |

Decoder availability is not protocol permission. Codec-scope rows re-checked at
CatPlay `3c41bb4e` (main after #631 / #957): the default `catplay_audio` build
compiles the AAC-LC, AAC-ELD, ALAC and Opus decoders (PCM is always available;
`carplay/catplay_audio/Cargo.toml`), and `RtpReceiver::init_codec` accepts any
format that maps to a compiled decoder. `/info` still advertises only PCM on
`MainAudio`/`AltAudio` and AAC-LC stereo on `MainHighAudio/Media`; AAC-ELD,
ALAC and Opus (mono-only in the mask table) have no advertisement or
negotiation evidence. The evidence table is not the runtime acceptance gate.

### Exact-match preconditions (all required before any opt-in experiment)

An implementation candidate is admissible only when every item is proven:

- Stream type is `MainHighAudio/Media` on RX and maps to the intended car media
  output route; no alt/telephony/Siri/default/compatibility route.
- Exact codec tuple match: AAC-LC, same sample rate (44100 or 48000), same
  channel count (2), same sample size/format semantics. No resample, remix,
  channel fold, gain/DSP/mix, or format conversion.
- Car accepts the same compressed format for the exact target TX setup. This is an
  explicit required observation (`car_accepts_compressed_tx`) taken from the car's
  SETUP response for that route. PCM sample-rate consumability in
  `filter_audio_sample_rates` is not evidence of compressed acceptance. Absent or
  false evidence yields `UnknownCarAcceptance`.
- Packet framing is validated: one RTP packet boundary == one decodable AAC-LC
  access unit with expected frame duration; no unknown concatenation/splitting.
- RTP sequence/timestamp mapping is defined: monotonic seq, timestamp delta
  matches frame samples, wrap handled, gaps/loss/reorder policy explicit.
- Crypto rewrap is defined: RX decrypt succeeds, RTP header rewritten as needed,
  TX re-encrypt uses TX cipher/session nonce/AAD rules, auth/tag verified.
- Single-owner bounded queue/backpressure; no unbounded growth; pause/flush/
  teardown/revocation drains safely.
- Duplex/mic inactive or path remains independent PCM; passthrough never attaches
  to mic.
- Observability marks mode as `off`/fallback unless an explicit opt-in gate is
  enabled and every precondition passes.

If any precondition is unknown or fails: use current PCM bridge.

## 3. Per-frame CPU and latency benchmark design (offline/synthetic only)

No benchmark was executed. This is the design to run only after independent
review and explicit authorization for the benchmark harness itself.

### Metrics

- CPU: p50/p95/p99/p99.9 us per frame for (A) current decode+encode path model
  and (B) forward/rewrap model (decrypt+header rewrite+encrypt+enqueue), plus
  allocations/bytes copied per frame.
- Latency: added software queue/pacer latency and jitter attributable to the path
  (ms, p50/p95/p99). Report queue occupancy and drops.
- Correctness proxies: RTP seq continuity, timestamp delta == frame samples,
  marker/first-frame handling, gap-silence/flush counters.

### Harness

- Synthetic AAC-LC frames (or deterministic opaque payloads with valid RTP
  headers) at 44.1 kHz / 1024 samples (23.22 ms) and 48 kHz / 1024 samples (21.33 ms).
- Fixed-duration run (>= 60 s) + burst/loss/gap/reorder scenarios.
- Warmup discarded; CPU affinity and build profile recorded.
- Compare A vs B with identical packet schedule. No hardware decode assumption.
- Disclose host CPU/OS/Rust/toolchain; do not claim dongle/radio/embedded latency.

### Pass/fail (proposal)

- B uses <= A CPU p95 and no extra allocations in steady state.
- B adds no software buffering beyond bounded forward queue; p99 jitter <= one
  frame duration under no-loss schedule.
- Any correctness counter mismatch fails (seq/timestamp/crypto/auth/teardown).

## 4. Synthetic equivalence / gate tests (this change)

This change adds a pure, offline feasibility gate model and tests in
`carplay/catplay_carplay/src/audio/backend_eval.rs` (no runtime wiring):

- default/advertised RX AAC-LC does not enable passthrough (opt-in off => PCM fallback);
- exact AAC-LC 44.1/48k stereo MainHighAudio->MainAudio is `CandidateOnly` in the
  model only when every precondition is validated (opt-in, exact format, no duplex,
  no conversion, car acceptance recorded, packetization validated, timing validated,
  crypto rewrap validated, lifecycle validated);
- any mismatch/unknown (route, format, duplex/conversion, car acceptance,
  packetization, timing, crypto rewrap, lifecycle) rejects to an explicit PCM
  fallback reason;
- RTP sequence/timestamp step model matches 1024-sample AAC-LC frames and checks
  single-step wrap arithmetic (`next_rtp` at u16/u32 limits). Gap, loss, and reorder
  policy is NOT modeled or tested; it stays an open precondition in section 2.
- Car acceptance (`car_accepts_compressed_tx`) is required before `CandidateOnly`.
  Each mismatch or unknown, including car acceptance, rejects to an explicit PCM
  fallback reason.

No runtime wiring is added. Existing PCM path behavior remains unchanged.

## 4a. Evidence provenance for validation flags

Each `PassthroughObservation` flag must be set from recorded evidence, never from
ASBD metadata, advertisement, or PCM consumability. Before any future runtime wiring
reads a flag, the evidence below must exist and be attached to #781.

| Flag | Evidence source | Recorded artifact | Recorded by |
|---|---|---|---|
| `opt_in` | Explicit operator configuration for the output route. Default is off. | Configuration change record with operator identity | Operator |
| `car_accepts_compressed_tx` | Car SETUP response for the exact route and format, from authorized hardware validation | Captured SETUP exchange and response log | Hardware validator |
| `packetization_validated` | Captured iPhone-to-dongle RTP packets showing AU boundaries, duration, and priming | Packet capture plus analysis note | Hardware validator |
| `timing_mapping_validated` | RTP seq/timestamp trace from the capture, plus wrap and gap policy test output | Trace file and test run output | Implementer, reviewed |
| `crypto_rewrap_validated` | Test vectors for RX decrypt and TX re-encrypt with nonce/AAD/header rules | Test output for the vector set | Implementer, reviewed |
| `lifecycle_validated` | Synthetic pause/flush/teardown/revocation tests, plus bench teardown evidence | Test output and bench log | Implementer, reviewed |

A flag set to `true` without its artifact is a review blocker.

No runtime wiring is added. Existing PCM path behavior remains unchanged.

## 5. Risks / unknowns blocking implementation

- Actual iPhone->dongle AAC-LC RTP packetization (frame boundaries, AU config,
  priming, packet sizes) not captured.
- Car-side acceptance of compressed TX on the mapped route not proven (gated by
  `car_accepts_compressed_tx`; no value is recorded yet).
- End-to-end timestamp/clock ownership across RX decrypt and TX re-encrypt/pacer.
- Crypto AAD/nonce/header interactions for forwarded packets.
- Backpressure/lifecycle under pause/resume/flush/teardown/revocation.
- Duplex/Siri/call/duck interactions.
- Embedded CPU/memory impact on target hardware (not measured).

## 6. Decision

**No compressed passthrough fast path is enabled.** PCM remains the fail-closed
default. Only a future, opt-in, output-only AAC-LC 44.1/48 kHz exact-match path
may be reconsidered after: independent design review (recorded in #781 comments),
offline benchmark evidence, synthetic equivalence tests passing, and separately
authorized hardware validation.
