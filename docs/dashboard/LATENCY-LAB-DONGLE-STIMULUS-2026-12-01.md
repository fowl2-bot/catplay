# Dongle-originated audio stimulus and downstream calibration

**Orch #505 — 1 December 2026 — offline research/design only.** Source baseline
`82eefe2958356f67aacd02a485a63b33a5444333`. Extends
[LATENCY-LAB-ONE-IPHONE-PRIOR-ART.md](LATENCY-LAB-ONE-IPHONE-PRIOR-ART.md)
(#232), the #240/#260 route probe (staging SHA 3b02287), and
[AUDIO-PIPELINE-OBSERVABILITY-2026-11-25.md](AUDIO-PIPELINE-OBSERVABILITY-2026-11-25.md).
No live observations, implementation, protocol capture or inferred CarPlay performance.

## Decision

Prefer a diagnostic-only substitution of a short deterministic, quiet PCM
marker into **existing, actively negotiated, non-duplex Media MainAudio**,
without opening another stream, changing timing, mixing, or installing a
local sound server. Reuse the normal recorder, codec, cipher and pacer.
This is a conditional design: no presently demonstrated mechanism establishes
all vehicle/voice/ducking preconditions, and no safe idle stream creation is
established. Do not wake paused or missing streams merely to run a test.
If no safe active silent interval exists, refuse; do not replace audible
programme material without explicit operator consent (initial design refuses).
AltAudio/navigation and MainHighAudio are excluded initially. A separate
native producer is not a shortcut around exclusive ownership or issue #281.
A calibrated external reference is the preferred route to an absolute
one-way result; one iPhone alone initially gives send-to-browser arrival
and relative differences, not absolute speaker emission time.

## 1. Audit of the current source

Paths relative to repository root, verified at the baseline:

* `c2a/catplay_c2a/src/audiov2/audio_proxy.rs` —
  `AudioProxyUtil::open_audio` maps negotiated PCM to AudioFormat, creates
  PcmProxyPlayer/Recorder, passes recorder and possible reverse mic pair to
  car.setup_audio, holds teardown guard and only reports configured after
  success. Duplex speech/telephony uses separate reverse ring. MainHighAudio
  is remapped to MainAudio before the later latency conditional; do not
  interpret the literals 32/75 ms as actual transport delay or select a
  stream by its post-remap type alone.
* `c2a/catplay_c2a/src/proxy/pcm_proxy.rs` —
  ProxyShared::synchronize is the exclusive owner of both ring endpoints,
  ready only when playing AND recorder_ready, uses transfer_from and
  added_data_to_ring, starts control when ready. Pause pauses control; Stop
  and Drop invalidate endpoints. Timeline count includes gaps and is not
  proof of actual sample transmission. Both init callbacks currently
  discard their format argument; a diagnostic must explicitly verify exact
  negotiated source AND destination frame layouts and generation. No
  second producer may write the SPSC destination. Existing queue telemetry
  is throttled and does not locate a tagged stimulus.
* `carplay/catplay_carplay/src/rtp/record/rtp_recorder.rs` —
  RtpRecorder::encode_all uses complete packets, skips gaps/overflow,
  advances a u64 extended timestamp in frames (not interleaved samples);
  wire timestamp truncates to u32. It queues up to 16 encoded buffers, then
  drain_encoded_with_clock calls the pacer and sends only its permitted
  prefix. A partial send/WouldBlock retains the suffix; encoding or pacer
  inspection timestamps are not transmission. RtpPacketMeta gives
  first_ts/end_ts, but stimulus correlation and accepted-send brackets
  need new diagnostic metadata. The ring has capacity of 50 packets,
  not a calibrated latency. `rtp_session_tx.rs` calls
  recorder.flush with peer.send_multiple; record brackets around this
  actual call and associate only the accepted prefix. Preserve pacing
  and backpressure. Codec failure, gaps, wrap ambiguity and partial marker
  delivery invalidate the trial.
* `carplay/catplay_carplay/src/carplay_tx/transmitter_impl.rs` —
  do_setup_audio rejects main/high while exclusive audio exists;
  do_setup_exclusive_audio_guarded rejects existing exclusive or connected
  main stream. Exclusive setup is a separate Media lease, not a second
  injection path into an existing normal stream.
* `c2a/catplay_c2a/src/airplay_audio_output.rs` —
  NativeAudioOutput::from_transport/adopt requires verified CarAudioAnchor;
  write_inner validates authority, epoch, age, exact frame timeline,
  constructs encrypted RTP and sends via lease or supplied socket. No
  ordinary proxy pacer is shared; alternate scheduling/codec can confound
  comparisons. `carplay/catplay_carplay/src/carplay_tx/exclusive_audio.rs`
  ExclusiveAudioLease::send_pcm checks live authority at the nonblocking
  send boundary, MainAudio payload, stereo frame alignment and length;
  errors close transport. Raw ExclusiveAudioTransport::response is NOT
  an authenticated sample-clock mapping. #281 is explicitly blocked on
  real sender/car sample-time evidence; #309's post-SETUP exchange does
  not supply that evidence. Neither arrival RTCP nor synthetic anchors
  may be promoted to production clock truth.
* `c2a/catplay_c2a/src/proxy_rpc/car_manager.rs` recognises
  DuckAudio/UnduckAudio commands; audio_diagnostics.rs reports ducking and
  input route as unknown. Do not infer unducked/no Siri/no call from
  ready status. Need reviewed authoritative inhibition and fail closed
  if unavailable. `docs/dashboard/tools/latency-route-probe.js` currently
  uses an analyser for live level, explicitly labels mic source unknown,
  requests DSP off (not proof), and limits capture to 15 s. It is not
  calibrated capture timing or a stimulus transport.

No local PipeWire/PulseAudio/ALSA device is required for the proxy proposal:
a generator produces native negotiated i16 frames directly inside the
existing worker. This does not establish that stock firmware can do it.

## 2. New public evidence (accessed 2026-12-01)

Prior art on browser MLS and route feasibility remains in #232; not repeated.

| Source and date | Transferable result / limit | Reuse |
|---|---|---|
| [Farina, AES convention paper 5093, 2000](https://aes.org/publications/elibrary/elibrary-page/?id=10211) | Exponential sweep and deconvolution distinguish linear impulse response and distortion; useful when HU DSP makes a single tone misleading. Not one-way clock calibration. | Paper citation only; no code/license assumed. |
| [Android 14 OboeTester documentation, android-14.0.0_r18 (2023 release series)](https://android.googlesource.com/platform/external/oboe/+/refs/tags/android-14.0.0_r18/apps/OboeTester/docs/Usage.md), [AOSP measurement guide](https://source.android.com/docs/core/audio/latency/measure?hl=en), [Oboe repository](https://github.com/google/oboe) | Repeatable emitted reference bursts and acoustic/electrical loopback; recognizable noise structure; native tester distinguishes glitches/latency. Round-trip, not a CarPlay send-to-speaker result. | Oboe Apache-2.0 per repository; verify per-file notices at pinned revision before any reuse. No Android dependency proposed. |
| [RFC 5905, June 2010, section 8](https://www.rfc-editor.org/rfc/rfc5905) | Four timestamps estimate offset and network round trip, filter samples. Low RTT reduces the worst asymmetry interval but does not establish symmetry. | Equations/ideas only; no RFC code copied. |
| [RFC 3550, July 2003, sections 5.1, 6.4.1](https://www.rfc-editor.org/rfc/rfc3550) | RTP is a sampling-time domain, RTCP sender reports pair reference and RTP clocks. Generic RTP does not verify a CatPlay negotiated mapping, physical output or current playout buffer. | Specification citation only. |
| [Linux 6.1 socket timestamping documentation](https://docs.kernel.org/6.1/networking/timestamping.html) (kernel 6.1 released Dec 2022) | Software TX, scheduling, and hardware TX timestamp points differ; optional kernel/driver instrumentation could further separate queueing. Error queue needs per-packet identity and clock mapping; support on V851SE/USB unverified. | Documentation only; no kernel code copied. |
| [W3C High Resolution Time WD, 25 Feb 2026](https://www.w3.org/TR/2026/WD-hr-time-3-20260225/) | Monotonic browser time and origin, with potentially reduced resolution. Not a shared hardware clock with dongle. | Specification only. |
| [W3C Media Capture and Streams CRD, 19 Nov 2026](https://www.w3.org/TR/2026/CRD-mediacapture-streams-20261119/) | Track latency setting is a target, not measured capture time; actual latency varies. | Specification only. |

For the already-cited Web Audio 1.1 draft (#232), the **new application** is
mapping capture frames: AudioWorklet currentFrame/currentTime belong to the
context render timeline; getOutputTimestamp maps **output**, not microphone
ADC time. No generic guaranteed physical mic sample timestamp follows.
Specification texts have their respective document copyright/terms; no
source copied here. No evidence of an existing drop-in CarPlay injector found
in the audited sources, not a comprehensive novelty claim.

## 3. Decision matrix

| Stimulus | Strength | Failure mode / verdict |
|---|---|---|
| Tapered band-limited chirp, e.g. 500–3500 Hz, 50 ms | Distinct correlation, smooth edges, native rate, modest amplitude | DSP/group delay and reflections; preferred first marker, known template generated directly at negotiated rate |
| Short seeded band-limited MLS/pseudonoise | Reuse #232 correlator ideas, broadband repeatability | MLS circular ambiguity, nonlinear AEC/AGC; use unique guard interval and linear correlation; second option |
| Single gated sine / impulse | Simple audible route check | Periodic ambiguity or broadband click; not preferred quantitative estimator |
| Farina-style sweep | Characterise DSP impulse response and distortion | Longer and more audible; later bench only |

| Injection/reference point | Includes in measurement | Decision |
|---|---|---|
| Substitute existing complete silent source frames inside proxy worker before destination commit | Existing car-bound ring, codec, pacer, socket, HU, speaker | Preferred; same packet ownership/rate/cadence. Preserve source consumption and timeline exactly. Does not measure phone-to-source ring |
| Replace already queued PCM just before encoding in RtpRecorder | Encoder onward; bypasses earlier queue if measuring generation there | Possible secondary experiment but generic recorder affects other paths; must tag correct session, no editing unread ring concurrently |
| Insert directly into RTP/socket | Socket and HU only, bypasses proxy queue/codec/pacer | Reject for first phase: ordering/crypto/pacing/ownership risk |
| Native bridge via exclusive NativeAudioOutput | Different sender and potentially different HU buffer policy | Not comparable by default; #281 blocks verified anchor; no parallel main lease, no new negotiation in this issue |
| External shared-clock electrical trigger + mic | Physical reference to acoustic arrival; separates browser capture | Gold-standard calibration if marker timing relative to send independently verified; hardware gated |
| Second independent sensor/phone | May avoid Safari capture changing route | Another unsynced clock alone not sufficient; shared trigger or independently calibrated clock/input required |
| Analog/digital loopback | Electrical or PCM-to-PCM segment; removes cabin propagation | May bypass HU DSP/speaker, inaccessible/unsafe on vehicle wiring; bench only with isolation and separate authorization |
| Dongle LED + calibrated camera/mic | Relative optical/audio arrival | Need LED edge tied to send clock and calibrated camera/mic; #232 optical method does not provide absolute anchor by itself |

## 4. Measurement model and clock mapping

All times in ms; use a single dongle monotonic clock D and phone monotonic B
with explicit boot/session IDs; no UTC subtraction. For one identified
stimulus first reference frame define:

- g = generated/template selected; q = committed to destination ring;
  e = packet encoded; s = accepted socket send of packet containing first
  marker frame; w = optional verified kernel/wire TX; a = speaker reference
  emission; m = acoustic arrival at chosen mic; c = correlated capture frame
  in browser context; b = delivery to JS. Record frame offset within packet,
  not assume its RTP header refers to first marker frame. Define reference
  as first nonzero tapered template frame; correlate full template and
  estimate that reference using known lag; distinguish direct arrival from
  dominant reflection. Packet acceptance is not playout or physical TX.
- g→q, q→e, e→s, q→s and g→s are identifiable in D if tagged through
  valid packets. s→a includes kernel/transport/HU buffering, codec decode,
  DSP and speaker response. w→a excludes measured host TX queue only.
- Model phone capture map M(c) = B time assigned to frame delivery at the
  graph boundary (not ADC). Let Lcap be actual acoustic-at-mic to that
  boundary latency, including hardware, OS, browser and map bias. Then:

  Y_s = M(c) - F(s) = (a-s) + Tair + Lcap + errors

  where F maps D into B and all duration terms are expressed at the B rate.
  D_speaker = Y_s - Tair - Lcap is identifiable only with calibrated Lcap,
  F, and acoustic path. Y_q and Y_g similarly include q→s or g→s.
  b-F(s) includes additional worklet/message/event-loop delays and is
  merely receipt latency; never substitute it for M(c).
  Relative Y_s differences can be useful without knowing a constant Lcap,
  but only after demonstrating stability and reporting residual uncertainty.
  Independent shared-clock electrical reference can instead directly
  estimate send-to-mic, then remove measured geometry.

Four-timestamp exchange (phone sends B1, dongle receives D2, sends D3,
phone receives B4); subtract measured server dwell. For near-equal clock
rates, offset D−B estimate = ((D2−B1)+(D3−B4))/2, delay r =
(B4−B1)−(D3−D2). With nonnegative forward/reverse delays the feasible
offset interval is [D3−B4, D2−B1], width r. Timestamp before/after actual
local request/response processing, include scheduling/serialization and
timer quantisation; use authenticated bounded local HTTPS requests,
nonce and boot epoch, monotonic stamps only. Select low-RTT samples, not
half RTT as known one-way delay; intersect conservative offset intervals
at a common reference time. Empty intersection indicates invalid model.
For drift use affine F(D)=alpha*D+beta, fit across bracketing bursts
(e.g. 8 exchanges before/after each short capture); expand intervals by
measured/independently bounded relative rate error rho × time since nearest
sync, plus fit/quantisation bounds. A fit residual alone does not bound
unobserved asymmetric network delay or drift. Illustrative 100 ppm bound
over 10 s gives 1 ms, not an observed oscillator spec. Reject negative
RTT beyond rounding, stale epochs, large/asymmetric uncertainty, sleep,
page hide, clock discontinuity, context restart or route change.

Map capture frame index n to context time n/Fs and estimate graph-clock
to B relationship using sampled context time and performance.now brackets;
worklet reports first frame index, block length and correlation lag, not
message arrival as sample time. Use output timestamp only as optional
context/output diagnostic, never as input anchor; reject discontinuities,
dropped/muted frames, unknown frame rate/clock relation, suspended contexts.
Retain calibration in RAM only for same exact route and context;
phone/vehicle mic identity and actual DSP settings may be unknown, fail
absolute mode if so. Request no echo cancellation/AGC/noise suppression,
verify settings and observed impulse response. The #260 route test must
be extended conceptually to confirm dongle sound still reaches car
speakers during mic capture even without Safari playback.

### Full-minus-downstream

Let phone-source marker full loop Ffull = U + Dq + A + C, where U is
phone reference through the source/destination commit boundary, Dq is
q→speaker, A propagation, C capture. Local marker Yq = Dq' + A' + C'
plus sync error. Difference estimates U only if both traverse the exact
same q boundary, stream generation/type, format, codec, frame placement,
pacing, HU buffering/DSP, mic route and geometry; calibrated reference
clock origins/rates and comparable sampling epochs; matched state/queue
occupancy and no stimulus-induced route change. If using Ys instead,
difference includes q→s (or measure/subtract same trial q→s). If using Yg,
remove generation→q to align boundaries. Browser full-loop playback
reference includes phone-side render scheduling by definition unless
separately calibrated. Pair/interleave runs with identical conditions,
compare distributions of paired differences, not difference of unrelated
medians. Var(Ffull−Yq)=Var(Ffull)+Var(Yq)−2Cov(Ffull,Yq);
shared biases may cancel, independent or anticorrelated errors may not.
Unmatched HU buffers or mic latency make U nonidentifiable; report
full and local arrival separately with caveats. No negative upstream
estimate silently clamped to zero.

## 5. Explicit uncertainty budget

All bounds below are terms to measure or conservative intervals, not a
claimed V851SE result. For s→speaker, sum systematic bounds (do not RSS
unknown biases), then separately report paired random spread/CI.

| Term | Estimate/bound | Contribution |
|---|---|---|
| Dongle event instrumentation | monotonic resolution + pre/post send bracket; per-batch span, accepted packet only | q→s and s→speaker |
| Clock sync | min/intersected RTT interval half-width + endpoint timestamp error + drift allowance | only cross-clock measurements |
| Marker frame alignment | exact index/packet interval; 1/Fs sample quantisation (0.021 ms at 48 kHz); unknown encode/filter group delay remains in downstream | frame identity and correlation |
| Graph mapping | context-to-B bracket/fit uncertainty, block discontinuities; e.g. 128 frames at 48 kHz = 2.67 ms, not universal render block size or capture delay | Y and absolute |
| Capture latency | independently calibrated same-route Lcap interval; unknown until calibrated | absolute speaker result unavailable if unbounded |
| Acoustic propagation | d/c, c approx 343 m/s at 20 C; distance/temperature and earliest-vs-strongest peak ambiguity | subtract measured air path only for speaker estimate |
| HU/DSP/speaker | actual target contribution; no subtraction from negotiated latency/queue values; frequency-dependent onset and changes | part of measured downstream, not clock error |
| Correlator/noise | synthetic accuracy plus measured SNR, sidelobe/multipath ambiguity; report repeatability | both relative and absolute |
| Marker generation/queue | observed g/q/e/s intervals; missing tag invalidates segment | included/excluded by named boundary |

Example solely for illustration: 8 ms sync RTT permits ±4 ms offset
before drift; 1 ms drift + 0.5 ms endpoint errors + 0.5 ms send bracket
+ 3 ms graph mapping + 1 ms correlation gives ±10 ms conservative
arrival budget. A separately measured ±5 ms capture calibration and
±0.3 ms air correction would expand to ±15.3 ms, not magically yield
sub-ms accuracy; if Lcap unknown, no finite absolute budget. Report
median, p10/p90, MAD, n valid/rejected and bootstrap paired 95% interval
(at least 20 valid trials per condition across bounded capture windows);
show systematic interval alongside statistical uncertainty. Initial
proposed acceptance for useful relative comparisons: 95% paired CI
and worst-case residual systematic bound each ≤5 ms or explicitly
label coarser resolution; not a guarantee or universal requirement.

## 6. Reversible diagnostic architecture (proposal only)

Default off; separate reviewed capability, local-only authenticated HTTPS
controller via the existing route-probe origin, no generic remote audio
upload, arbitrary waveform or volume API. Same-origin/CSRF/Host validation,
one owner and nonce/generation fencing; explicit parked operator and
authoritative vehicle/media state, reject unknown, non-Media, duplex,
ducked, Siri/call/nav/radio interruption, route changes or exclusivity
changes. Require live safe state before arm AND before each commit/send;
do not infer from silence alone. No phone AudioContext output needed for
dongle marker; browser graph must not feed back to speakers. If no reliable
duck/voice policy signal can be obtained, keep diagnostics disabled.

State idle→armed→injecting→awaiting capture→done or abort; one in-flight
marker, finite expiry and cancellation on disconnect, tab hide, permission
loss, Stop/Pause, generation change, queue pressure or operator stop.
Generate deterministic tapered ~50 ms PCM in current negotiated format,
initial peak cap -36 dBFS (not SPL guarantee), fixed ceiling -30 dBFS and
operator verified low HU volume; no automatic escalation, max one marker
per second, 15 s capture window and explicit rearm. Limits are proposed
conservative starting values, require bench review. Never override car
volume or audio policy. No new stream SETUP/RECORD, no resampler/mixer,
no audio server, no extra producer; consume exactly the existing complete
silent source frames and substitute equivalent count at destination
commit (no new frames, no gap concealment, no timeline rewind).
Require exact packet/frame provenance, capacity and silence check without
retaining source media. If silence insufficient or span cannot be safely
reserved without buffering, abort; no arbitrary ring flush. Bounded
preallocated template (50 ms at 48 kHz stereo i16 is 9600 bytes) and
small fixed metadata table; no unbounded queue or real-time lock/IO added.
In-flight already accepted packets cannot be recalled; after cancel no
new marker frames admitted, unsent tagged diagnostic packets must not be
sent if policy revoked; preserve normal stream timeline by reviewed
silence substitution before encoding where possible, otherwise abandon
trial and use existing safe teardown policy, never discard arbitrary
user audio or restart stream silently. Residual playback bounded only
after HU buffering measured; immediate local cancellation is not
guaranteed instant acoustic silence.

Telemetry: session/boot/generation/type and verified format; trial ID,
template version/seed/rate/channels/frame count; g,q,e,s brackets and
extended RTP first/end/frame offset, wire seq/SSRC (session-scoped only),
accepted count, gap/error/abort reason, capture/context epoch and
clock-exchange bounds; optional w separately labelled; no payload, phone
identifier, credentials, raw samples or retained mic recording.
In browser process correlation in bounded RAM only; stop tracks/context
and zero/discard temporary buffers on every exit, no upload, persistent
storage, hidden capture or media logging; aggregate results optional
explicit local export. No hidden-tab polling. Ordinary proxy unchanged
when off. Existing private observability is contextual, not a new
diagnostic control API.

## 7. Staged falsification / approval gates

All stages are proposed; no tests run on hardware or code implemented.

| Stage | Pass criteria / failure action |
|---|---|
| A. Offline synthetic estimator | Exact known delays 20/50/200 ms recover within one sample in ideal convolution; varying sample rates and stereo mapping; simulate clock offset/drift/asymmetric RTT and verify true offset inside reported intervals; unknown Lcap forces unavailable absolute; test reflections, clipping, AGC, missing frames, duplicate markers, no-signal (reject ambiguous), covariance and unmatched full/local paths. |
| B. Offline mock proxy/recorder | No diagnostic bytes unless policy/format/generation verified; zero changes to normal path when off; exact frame consumption and no gaps inserted, correct u32/u16 wrap, partial sends/WouldBlock not stamped as accepted, tag invalidated on gap/codec failure; prove bounded memory, no audio policy bypass, no send after revoke, teardown race and unchanged non-diagnostic stream ownership. Simulate cancellation at each stage and ensure no raw samples persisted or sent to browser/server. If impossible to preserve queue semantics, redesign, do not ship. |
| C. Independent design review | Review this addendum, especially safety policy availability and #281 separation; approve separate implementation issue only with explicit operator authorization. No implementation or firmware change under #505. |
| D. Separate explicit authorization before ANY live device/radio/hardware access | Parked bench, reservation via Orch, verify routes before/during/after mic, no calls/Siri/duck; test stop/abort at low HU volume. If mic commandeers route, stop and use external reference. No precision result in this stage. |
| E. Separate authorized calibrated bench | Shared-clock electrical/optical reference + mic; establish Lcap/air and send marker timing; inject known delay increments, compare recovery and reported intervals; 20+ valid trials per condition and pre/post calibration drift within declared budget. If cannot bound capture/clock, only relative or receipt results. |
| F. Separate authorized full-path paired experiment | Interleave full vs dongle markers, same negotiated path/frame position/geometry and state; validate with external reference and introduced upstream/downstream delays; upstream increment changes only full path, downstream increment affects both equally within error. Otherwise subtraction is invalid. |

No target tests, code changes, live radio, firmware or activation performed.
Open questions: reliable parked and voice/duck interlock; access to an
active silent Media stream; exact per-marker frame-to-packet mapping under
gaps; phone mic selection and same-route capture calibration; #281 real
clock evidence for native exclusive variant. These are implementation
and experiment gates, not asserted capabilities.

## 8. Deeper audit: direct upstream observation and common-clock calibration

Follow-up, 2026-12-01; source baseline unchanged. This section refines the
earlier recommendation, not an implementation or authorization. Prioritize a
pass-through phone-origin marker as well as a substituted dongle marker.
The former may answer the upstream question more directly than subtracting
two uncalibrated acoustic measurements.

### 8.1 Exact ingress and egress observation

The receive-side `carplay/catplay_carplay/src/rtp/play/rtp_player.rs` commits
decoded PCM to its output ring (`write_commit(decoded_samples)` in the
normal decode and separate concealment paths; only normal decode may establish marker lineage). A marker detector scoped to the
negotiated phone Media generation at that commit can give a decode-to-ring
boundary r, including phone render/encode, network and receive jitter/decode.
Alternatively detect only inside the C2A proxy worker as it consumes the
source (boundary p); p includes source ring residence and worker scheduling.
These are different metrics. A timestamp on a callback after correlation
completes is not a timestamp for the first marker sample. Record monotonic
brackets on each contributing committed chunk and logical sample ranges,
then resolve the detected marker's first-frame interval retrospectively.
If detection spans chunks, retain bounded metadata and a bounded matched
filter state, not media recordings. Do not claim finer wall-clock arrival
precision than the timestamp brackets, even with sample-accurate matching.

Preferred first design order:
1. Passive ingress marker observation and accepted-send marker metadata.
   No audio injection required; unaffected media path by construction
   (still needs bounded cost, policy/privacy review, separate implementation
   authorization). Only inspect during an explicit test and match the known
   nonce-derived marker, not arbitrary programme content.
2. Local substitution through the existing PCM proxy when safe.
3. External calibrated reference for absolute downstream. Browser mode
   remains useful for changes even without absolute calibration.

The exact ring hazard is in `carplay/catplay_ring/src/ring_buffer.rs`:
`transfer_from` walks Data, Gap and Overflow, consumes only the available
timeline, and advances missing samples as gaps. Gap is NOT digital silence.
`RingSegments` advances consumption unless explicitly abandoned. A generic
read/modify/write replacement is therefore unsafe. Prefer a scoped
transform of verified Data segments before destination publish, with
explicit sample/channel alignment, unchanged gap handling and no change to
source consumption. Do not wait for a full 50 ms silent span at the expense
of normal forwarding. If only packet-sized silent runs can be certified
without buffering, use a shorter coded marker or cancel; do not introduce
latency to measure latency. An unexpectedly non-silent continuation aborts
the trial without replacing it; prefix already sent is not retractable.
Require destination sample offsets to be published with their metadata
before the recorder can observe the committed data (release/acquire
ordering); a second asynchronous telemetry queue that races PCM publication
is insufficient. Use generation plus logical interleaved sample index, not
a wrapped physical ring address. At recorder input, verify the tag lies in
the consumed Data interval, divide by channel count for RTP frame index,
and explicitly invalidate any skipped gap/rewind/encode failure.
Ordinary off-state must retain the existing transfer path.

`rtp_recorder.rs::drain_encoded_with_clock` samples the pacer clock BEFORE
the send callback, commits only the accepted prefix and retains a suffix
after WouldBlock. `rtp_session_tx.rs::flush_recorder` delegates to
`UdpSocketPeer::send_multiple`; `async/catplay_udp/src/udp_helper_task.rs`
uses socket sendmmsg. Bracket that actual callback, associate tag metadata
with the accepted prefix, not pacer commit time, and never assign the
unsent suffix a send timestamp. Multiple packets accepted in one call
have a common conservative bracket, not inferred per-packet spacing.
A later optional TX timestamp would require verification that it describes
the actual USB/network egress, not just a Linux virtual interface. It cannot
remove head-unit jitter/playout delay from the metric.

### 8.2 An overdetermined measurement rather than a subtraction

For a phone marker A, observe browser scheduled graph reference P, dongle
decoded marker r_A (or proxy consume p_A), destination commit q_A, accepted
send s_A, and acoustic capture index c_A. For a dongle marker B, observe
q_B, s_B, c_B in the SAME generation and uninterrupted capture. Define
F(D)=alpha D+beta mapping dongle monotonic to browser monotonic and M(c)
mapping capture frame to browser time. Treat each event as an interval.

* Direct upstream U_r = F(r_A)-P. No microphone, no HU and no #281
  exclusive anchor. Still includes the phone graph-to-actual-CarPlay
  render/encode path and decode; P is a logical reference, not DAC time.
  U_q and U_s analogous. Clock offset remains a bounded uncertainty.
* Dongle-local residence Q_A = s_A-r_A (or s_A-q_A) is entirely on D.
* Acoustic difference residual R =
  (c_B-c_A)/f_capture - alpha*(s_B-s_A). In common units this is
  (D_B-D_A)+(air_B-air_A)+(capture_B-capture_A), where D is s-to-speaker.
  Browser/dongle clock OFFSET cancels exactly; rate error remains.
  Use actual capture frame intervals, not JS callback intervals.
* If geometry and capture latency are stable, R measures the CHANGE in
  downstream delay. It does not measure its absolute level. A shared
  unknown constant added to both D terms and subtracted from capture
  produces identical observations. No amount of repetitions or low RTT
  resolves that structural ambiguity.
* Closure check: (M(c_A)-P) - U_s - (M(c_B)-F(s_B)) = -R in
  consistent units. This is an algebraic identity for the same observations,
  not independent validation. Compare the differential result against
  independently inserted known delays or an external reference instead.
* A passive phone marker alone also gives a direct upstream estimate and
  the combined send-to-capture residual; local marker B is valuable to
  verify downstream independently of phone waveform generation and to
  repeat without upstream timing variation.

Illustration only, not observed: suppose A sends at D=1000 ms, B at
D=1600 ms, microphone detects them 612 ms apart, and alpha=1. Then the
downstream residual is +12 ms for B. A 20 ms clock-offset mistake has
no effect on that residual. At 100 ppm relative rate uncertainty the
600 ms interval contributes ±0.06 ms, but changed mic buffering by 8 ms
would explain 8 ms of the residual. It would be invalid to label the
12 ms the absolute downstream latency. A direct r_A observation avoids
that capture ambiguity for upstream.

Run A/B and B/A (or ABBA blocks), randomize gaps and keep marker spectral
content, frame position and state matched. Keep reference timing constant
when changing experimental conditions. AEC may treat a phone-origin
signal differently from one generated inside the dongle: phone A can be
present in the phone's echo reference while B is absent. Compare
correlation shapes, amplitude and rejection rates, not merely lag. If
processing differs, A/B subtraction is invalid even with unchanged
reported settings. Prefer same marker envelope and band, with orthogonal
nonce coding or non-overlapping guard windows; test that cross-template
correlation is low after codec and DSP. Do not make ultrasonic markers
the default: speakers, filters, mics and AEC may remove them.

### 8.3 A better physical calibration option: a simultaneous reference

Room EQ Wizard's [measurement/timing reference guide](https://www.roomeqwizard.com/help/help_en-GB/html/makingmeasurements.html)
(accessed 2026-12-01; undated rolling documentation) is relevant prior
art: timing from an electrical loopback or a different reference speaker
can stabilize repeated impulse responses, and asynchronous clock drift
must be accounted for. Its acoustic reference measures delay relative
to the reference path, not necessarily an absolute system delay.
No REW implementation or proprietary assets reused; license not assumed.

A bench reference can eliminate BOTH network clock offset and browser
capture-latency bias for the calibrated measurement. Two simultaneous
inputs of one audio interface (not two independent USB microphones):
channel 1 a safely isolated electrical event or photodiode viewing an
existing controllable indicator, channel 2 the cabin microphone. The
reference event must be causally tied to the tagged accepted send,
with calibrated signed offset delta_ref=t_ref-s and bounded jitter.
If reference and speaker responses are recorded at indices n_ref,n_mic:
D_speaker=(n_mic-n_ref)/f_ADC + delta_ref - T_air - delta_channels.
Calibrate interchannel skew, sample rate and reference path before and
after. If reference is optical, include LED driver/photodiode/amplifier
delay; if an acoustic reference transducer is used instead, include its
emission latency and separate propagation geometry. An existing dongle
LED is only a candidate after source/board capability and timing are
verified; do not open, wire or repurpose the device here. A GPIO pulse
without isolation is not an approved bench connection. A network command
to a laptop to emit a beep is not a simultaneous timing reference unless
its variable network/scheduling/DAC latency is independently measured.

A two-channel capture with calibrated send reference gives absolute
downstream without depending on Safari mic route. To calibrate Safari
itself, record the same actual car-emitted marker in the reference
microphone and Safari concurrently; require independently bounded
mapping between their clocks and known geometric offset, or use a
shared reference observable in both recordings. A measured differential
between two reference signals in both recordings aligns rates and
relative changes, but does NOT by itself identify the fixed offset of
Safari's ADC-to-graph delivery. Never infer that offset from matching
one acoustic event with freely fitted clock origins.

### 8.4 Is there a better browser timestamp than AudioWorklet?

New leads, verified 2026-12-01:
- [W3C WebRTC Encoded Transform, WD 2026-03-19](https://www.w3.org/TR/2026/WD-webrtc-encoded-transform-20260319/)
  sections 3/4 specify a sender-side captureTime and receiver-side RTP
  absolute capture time (possibly interpolated or absent), relative to
  performance.timeOrigin when exposed. This is worth an offline design
  spike for a **local-only** RTCPeerConnection/encoded transform; it is
  not proof Safari supplies hardware ADC provenance, nor that encoded
  frame timing corresponds exactly to the AudioWorklet sample index.
  Require runtime feature detection and known sample/codec alignment,
  no STUN/TURN/external peers, no media upload, close on abort; if truly
  local-only transport cannot be guaranteed, reject. No WebRTC dependency
  in the first mode. Specification reference only.
- [Pinned WebKit CoreAudioCaptureUnit.cpp, eaba1c267428516c010a7ede5ae9844a4c8f9ed3](https://chromium.googlesource.com/external/github.com/WebKit/webkit/%2B/eaba1c267428516c010a7ede5ae9844a4c8f9ed3/Source/WebCore/platform/mediastream/mac/CoreAudioCaptureUnit.cpp)
  (commit date not verified; inspected 2026-12-01), lines 609–620:
  CoreAudio host/sample timestamps are available internally, but the
  audioSamplesAvailable call forwards a sample-derived MediaTime. This
  supports investigating the path, NOT assuming host clock provenance
  survives browser IPC, WebRTC encoder and graph. Pinned upstream source
  is not the installed iOS build. No code copied; retain source notices
  and verify per-file license if any future reuse is proposed.
- Apple's archived [route change guide](https://developer.apple.com/library/archive/documentation/Audio/Conceptual/AudioSessionProgrammingGuide/HandlingAudioHardwareRouteChanges/HandlingAudioHardwareRouteChanges.html)
  (2017-era archive), [AVAudioTime](https://developer.apple.com/documentation/avfaudio/avaudiotime),
  [inputLatency](https://developer.apple.com/documentation/avfaudio/avaudiosession/inputlatency)
  and [currentRoute](https://developer.apple.com/documentation/avfaudio/avaudiosession/currentroute)
  (undated API docs, accessed 2026-12-01) give a native iOS alternative:
  record the input tap's host/sample timestamp validity and sample rate,
  current physical route, session mode, input latency and route-change
  notifications. Native code still needs independent timing validation,
  and session activation may disrupt CarPlay. This is a contingency,
  not a requirement to ship a native app. API citations only; no sample
  code reused.

### 8.5 Additional proposed falsification gates

Offline design fixtures (not executed here; research-only):
- An injected 30 ms upstream delay before r must change U_r and full
  loop by 30 ms, leave same-state send-to-mic residual unchanged.
  A 30 ms HU delay must change both acoustic markers by 30 ms if applied
  to both, so A/B differential remains zero: an intentionally important
  negative control. If introduced between A/B, residual changes by 30 ms.
  A 30 ms capture delay has identical acoustic effects to HU delay;
  external reference or direct ingress observation distinguishes them.
- A constant +20 ms clock offset changes absolute estimates but leaves
  R unchanged; 100 ppm skew over 600 ms gives 0.06 ms error. Test both
  signs and interval arithmetic. A stable 25 ms unknown input delay
  must never be silently zeroed. Even a perfect correlation score does
  not fix unobservable latency.
- Test partial markers at ring boundaries, split stereo frames, gaps,
  destination capacity changing, cancellation races, accepted send
  prefix versus unsent suffix, encoder failures and packet wrap. Require
  exact unchanged off-state transfer/packet behavior; reject incomplete
  marker IDs rather than reconstructing missing intervals.
- Define the correlator decision before collecting data: estimate the
  earliest plausible direct arrival AND strongest peak, retain both
  when distinguishable, report no unique estimate if competing peaks
  exceed a predeclared ambiguity threshold. Calibrate threshold against
  negatives (no marker, different marker, codec, cabin reflections,
  clipped and voice-processed capture); use >=1000 independent negative
  windows offline with zero false accepts as an initial gate (rough
  95% upper probability bound ~0.3% for zero events under independence).
  Do not interpret synthetic performance as a vehicle result.
- Assess the practical noise floor using paired differences and report
  test-retest systematic bound separately. An uncalibrated microphone
  may suffice for detecting large regressions (e.g. a controlled +50 ms
  buffer change), even if absolute one-way values remain unavailable.
  If route or AEC changes, invalidate the entire paired block.

Decision refinement: prioritize a passive tagged phone marker at ingress
and send boundaries (no injection needed), then a bounded in-stream local
marker, and only then physical absolute calibration. This yields a useful
software-only upstream diagnostic and downstream change detector earlier.
Separate review and authorization still required for implementation and
for any live activity; #281 remains a distinct exclusive-audio clock issue.

## 9. End-to-end optimisation programme

See [LATENCY-LAB-E2E-CHARACTERISATION-2026-12-01.md](LATENCY-LAB-E2E-CHARACTERISATION-2026-12-01.md)
for the detailed stage-by-stage source audit, low-perturbation profiling,
USB/RF/HU/codec/buffer optimisation hypotheses, interaction/A-V extensions
and controlled experiment design. See also
[LATENCY-LAB-EVIDENCE-ADDENDUM-2026-12-11.md](LATENCY-LAB-EVIDENCE-ADDENDUM-2026-12-11.md)
for the review-response clock register, frame-state accounting, source
pinning and proposal labels. This is still research only.
