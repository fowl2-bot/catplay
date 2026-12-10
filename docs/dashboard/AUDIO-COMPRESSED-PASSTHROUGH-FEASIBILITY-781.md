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
   It also advertises PCM/Opus capabilities for other stream/audio types and 250 ms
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
| AAC-LC 44100 stereo, MainHighAudio/Media -> MainAudio/Media | Output only (car speakers) | RX `/info` advertises it; `backend_eval::protocol_permitted` allows AAC-LC only for MainHighAudio; filter maps MHA to MainAudio PCM capability | **Insufficient.** ASBD frame size is 1024 samples (23.22 ms @44.1k) but no evidence that source RTP uses one frame/packet, no source-to-car packet duration/priming contract, no timestamp/seq rewrite model tested | **Insufficient.** RX/TX cipher sessions independent; would need decrypt then TX re-encrypt with TX-specific nonce/AAD/header rewrite; no tested forwarder | **Future candidate only, fail-closed.** |
| AAC-LC 48000 stereo, MainHighAudio/Media -> MainAudio/Media | Output only | Same as 44.1k; 20.0 ms frame metadata | Same gaps | Same gaps | **Future candidate only, fail-closed.** |
| AAC-ELD (any rate/channels) | Any | Not evidenced/permitted by CatPlay setup; not in opt-in candidates | No packetization/priming mapping | No TX path evidence | **Not feasible / not supported.** |
| ALAC (any variant) | Any | Not evidenced/permitted; runtime TX does not support ALAC encode | Unknown | Unknown | **Not feasible / not supported.** |
| Opus (mono) | Any | Present for some audio types as PCM/Opus options, but not a MainHighAudio compressed passthrough candidate; mono only | Different frame/packet model; no passthrough mapping | Independent sessions | **Not feasible for #781 passthrough scope.** |
| PCM (all currently filtered rates) | Existing path | Implemented and filtered by car PCM consumability | Implemented via RTP decode/player/recorder/pacer | Implemented independent RX/TX sessions | **Required default/fallback.** |
| Duplex / mic / telephony / Siri | Input or duplex | Distinct PCM mic path | No compressed duplex evidence | Ownership/latency constraints stricter | **Not feasible; force PCM fallback.** |
| Format mismatch, unknown negotiation, duck/mix/DSP/conversion needed | Any | N/A | N/A | N/A | **Not feasible; force PCM fallback.** |

### Exact-match preconditions (all required before any opt-in experiment)

An implementation candidate is admissible only when every item is proven:

- Stream type is `MainHighAudio/Media` on RX and maps to the intended car media
  output route; no alt/telephony/Siri/default/compatibility route.
- Exact codec tuple match: AAC-LC, same sample rate (44100 or 48000), same
  channel count (2), same sample size/format semantics. No resample, remix,
  channel fold, gain/DSP/mix, or format conversion.
- Car negotiates/accepts the same compressed format for the target TX setup (not
  merely PCM consumability). `filter_audio_sample_rates` PCM checks are not
  sufficient authorization.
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
  headers) at 44.1 kHz / 1024 samples (23.22 ms) and 48 kHz / 1024 samples (20 ms).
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
  no conversion, packetization validated, timing validated, crypto rewrap validated,
  lifecycle validated);
- any mismatch/unknown (route, format, duplex/conversion, packetization, timing,
  crypto rewrap, lifecycle) rejects to an explicit PCM fallback reason;
- RTP sequence/timestamp step model matches 1024-sample AAC-LC frames and defines
  wrap/gap behavior (synthetic equivalence for timing arithmetic only).

No runtime wiring is added. Existing PCM path behavior remains unchanged.

## 5. Risks / unknowns blocking implementation

- Actual iPhone->dongle AAC-LC RTP packetization (frame boundaries, AU config,
  priming, packet sizes) not captured.
- Car-side acceptance of compressed TX on the mapped route not proven.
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
