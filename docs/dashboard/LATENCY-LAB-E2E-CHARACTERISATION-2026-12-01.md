
# Latency Lab: end-to-end characterisation and optimisation programme

**Orch #505 — 1 December 2026.** Research only; companion to
[LATENCY-LAB-DONGLE-STIMULUS-2026-12-01.md](LATENCY-LAB-DONGLE-STIMULUS-2026-12-01.md)
and #232/#240/#260/#281. Source audited at 82eefe2958356f67aacd02a485a63b33a5444333.
No target/device access, firmware or application code changes. All numerical
examples below are calculations, candidate targets or synthetic scenarios, not
measured V851SE, iPhone or Hyundai performance.

## 1. Product goal: a causal profiler, not a stopwatch

Measure separately: connection-to-ready, first audible output, steady media
presentation, discontinuity recovery, interaction response, A/V skew, and
speech round-trip. Optimising one can make another worse. Large intentional
media buffering can improve resilience and command responsiveness if control
semantics allow it; do not equate track seek/skip response with age of a media
sample. Music, navigation, alerts, calls, Siri and video need distinct budgets.
Initial active diagnostic scope remains non-duplex Media only; other classes
are passive research/future separate authorisation, never synthetic voice/call
injection or safety-alert experiments. Compare stock dongle, direct wired
iPhone and CatPlay only after explicit approval; these are alternative system
configurations, not interchangeable segments.

For each event use a generation, direction, actual original and mapped stream
types, format, extended media/sample index and bounded monotonic time interval.
Trace named boundaries (D=dongle, B=browser, H=external head-unit reference):

| ID | Boundary | Clock / observability |
|---|---|---|
| P0 | UI input / command dispatched, or scheduled synthetic sample | B, distinguish user interaction from graph reference |
| P1 | app graph output / phone OS rendering, encoder collection | graph sample index; OS/encoder generally opaque |
| P2 | sender RTP timestamp and packet availability | remote sample domain; not send wall-clock without verified anchor |
| R0 | first observed Wi-Fi ingress / kernel RX timestamp | D mapped kernel clock, target support unknown |
| R1 | userspace UDP batch received and per-datagram callback begins | D, timestamp syscall bracket and callback separately |
| R2 | successful authenticated/decrypted packet | D, rejected packets separate |
| R3 | codec decode begins/ends, committed source-ring DATA | D, preserve sample lineage and distinguish concealment |
| R4 | first decoded packet, startup deadline, Start event | D, explicit startup gate |
| Q0 | source sample consumed by proxy | D, source queue residence + wake delay |
| Q1 | matching frame committed to destination ring | D, copy/transform cost |
| E0 | complete packet available / consumed by recorder | D, destination residence and packet assembly |
| E1 | encode finished | D, wall and thread CPU sampled |
| E2 | encryption + header finished, encoded queue entered | D |
| E3 | media deadline, UDP deadline, eligible time, actual wake | D, intentional pacing vs scheduler lateness |
| S0 | accepted sendmmsg prefix bracket | D, host acceptance not wire |
| S1 | network device enqueue / dequeue / gadget aggregation | kernel D, optional source-verified trace |
| S2 | gadget request submit/complete and actual host-side USB delivery | D / H; completion not proof of HU app receipt |
| H0 | head-unit packet receive | H or unavailable on production HU |
| H1 | de-jitter/codec/mixer/DSP/output buffer/DAC | H if controlled emulator; real HU mostly opaque |
| A0 | physical speaker emission / acoustic arrival | calibrated external sample clock |
| C0 | phone microphone input / graph sample delivery | browser graph, capture offset generally unknown |
| C1 | UI result rendered | B, measurement display latency only |

Each duration must be conditional on a specific marker lineage. Same-clock
differences give defensible stage intervals even if global sync is poor.
For intervals a=[a_l,a_u], b=[b_l,b_u], duration is [b_l-a_u,b_u-a_l].
For one tracked frame, adjacent signed intervals telescope; correlated
timestamp errors cancel at shared boundaries. Do not add stage p95s and
call that the end-to-end p95. Compute per-trial totals then quantiles, and
report unmatched/rejected/missing markers separately. Cross-clock boundaries
use the affine interval mapping in the parent report. Keep sample clock,
kernel RAW/MONOTONIC/realtime, browser performance clock and external ADC
clock explicitly distinct. Use suspend/reconnect generation fencing.
A media timestamp is a lineage identifier, not a physical observation.

For a phone-generated marker, an ingress matched detector maps the marker's
first frame to received/decode packet(s), then tags the same content through
Q1/E/S. Thus the phone-to-R3 interval is measurable with B↔D clock bounds
even without recording audio; phone rendering, encoding and Wi-Fi cannot
be individually decomposed from it unless extra phone-side evidence exists.
A dongle-generated marker removes those upstream terms. A simultaneous
electrical/optical timing reference plus microphone gives calibrated S0→A0.
A controlled head-unit emulator can observe H0/H1 with calibrated DAC loopback,
but its buffer policy is not that of the real Hyundai.

## 2. Source audit: concrete optimisation hypotheses

### 2.1 Receiver negotiation, startup and drift

`carplay_rx/sink/receiver.rs` clamps phone-provided audio_latency_ms to
32..2000 ms before RtpReceiver::new; `msg/stream_desc.rs` converts legacy
latency_min (frames) to ms with a 250 ms floor. `rtp/play/rtp_session.rs`
emits Anchor on first datagram even if invalid, but waits for successful
decode and `RtpPlayer::start_deadline()` before Start. That deadline is
first successful normal decode's decode_start + buffer_ms. Anchor is
therefore NOT a valid playback origin. The commented _write_latency_frames
is not called. Record requested vs effective latency, first valid decode,
deadline, Start and actual Q0 separately. Lower startup threshold only
after arrival variation and quality characterization, respecting negotiated
semantics. Do not edit the clamp as a generic performance fix.

RtpPlayer::new allocates receive ring for latency+1000 ms (multiplied by
channel count); ring uses power-of-two rounded capacity plus platform
alignment. 48k stereo i16 at a 32 ms requested effective latency: 99,072
samples requested, next power of two 131,072 samples = 256 KiB logical data
capacity, 1365.3 ms of audio; physical RSS/mmap alias overhead must be
measured, not assumed. At 2000 ms, requested 288,000 samples rounds to
524,288 = 1 MiB logical capacity. Neither is necessarily filled. Capacity
is overflow tolerance, not playback target. Measure high-water and residence,
then reduce capacity independently from startup target. Existing observability
only samples queue after transfer at ≤4 Hz and can miss transients.

RtpPlayer processes packets as received, rejects late timestamps and advances
timeline on gaps, using optional codec concealment; the comment "de-jitter"
does not establish a reorder buffer or adjustable playout controller.
Audit behavior under reordering, duplicated sequence, loss bursts,
concealment length and timestamp wrap. The second write_commit in
write_silence_gap is **concealment**, not an alternate normal decode;
do not detect/attribute a synthetic marker in concealed data.
Record decode/PLC cost, expected vs actual frame counts, gap duration and
late/duplicate discard separately; sequence gaps are not necessarily actual
network loss. Track a long-run slope of source/output queue occupancy;
100 ppm relative rate error gives 6 ms/min accumulation (288 frames/min at
48 kHz). Fixed smaller buffers alone cannot cure sustained clock mismatch.
Do not use packet drops, discontinuous timestamp adjustment, or hidden
resampling as first optimisation. Determine clock authority, actual rate
and permitted correction; a verified asynchronous rate matcher or controlled
clock discipline is a separate design requiring review. #281 pertains to
exclusive negotiated anchor provenance; generic RTP arrival time cannot
establish it. Measure over long sessions and pause/resume independently.

### 2.2 UDP ingress, scheduling and proxy

`async/catplay_udp/src/udp_multimsg.rs`: Linux recvmmsg uses MSG_DONTWAIT
and null timeout (not a wait to fill a batch); msg_control is null, so no
per-packet ancillary timestamp/overflow data is collected by this path.
`udp_helper_task.rs`: 64-datagram batch, loop drains readable socket until
empty/error. Callback decrypt/decode happens sequentially; potentially
later packets in a burst acquire userspace wait behind earlier decodes.
The non-Linux branch bounds work per readiness event. Audit Linux fairness
under continuous input: capture R1 batch size, syscall duration, callback
index/service time, time to reconcile/deadline/cancel. A bounded batch
budget/yield is a hypothesis; it may worsen packet loss and is not a blanket
recommendation. Use kernel RX timestamps where supported (ensure timestamp
clock is mapped; never label receive callback time as wire arrival), optional
SO_RXQ_OVFL with counter-wrap handling, actual socket buffer size and
qdisc/driver counters. Count missing ancillary metadata explicitly.
Changing receive buffers can trade socket drops for queue age.

`rtp_receiver.rs` uses spawn_fork for audio paths; `async/catplay_async/
src/runtime.rs::spawn_fork` creates named threads with single-thread Tokio
runtimes. PCM proxy uses a separate tokio::spawn on its caller's runtime,
Notify and a mutex shared with lifecycle callbacks. Do not assume that
all audio runs on one audio thread. Timestamp notifications (coalescing
is intentional), runnable→run and mutex entry/acquire/release, actual
copied sample count, readiness and buffer-full state. Collect wall time
and sampled thread CPU time separately (preemption and locks inflate wall).
Use lightweight metadata first, ftrace sched_wakeup/sched_switch or
timerlat/osnoise only in a separately authorised profiling run and only
if built into kernel. On low-core/64MiB target, dedicated realtime thread,
CPU affinity, priority or governor changes may starve Wi-Fi/USB/system
tasks; do not apply blind SCHED_FIFO, busy waiting or permanent max clocks.

First candidate: reduce cross-runtime handoffs, copies or notifications
only if measured queue residence/wake p99 dominates. Existing direct
SPSC transfer already avoids new allocation and preserves gaps; retain
ring role/ownership and exact frame ordering. A zero-copy/shared-ring or
same-thread pipeline changes teardown/backpressure semantics; require
proof of safe publication and no hidden lock/contention/latency regression.
Do not use a general-purpose local audio server for this already-negotiated
proxy unless independent functional needs justify its extra queues.

### 2.3 Encoder, packet assembly and pacer

`rtp/record/rtp_session_tx.rs`: outgoing linear PCM forces 352 frames/packet;
other codecs use negotiated codec ASBD frame count. At 48k stereo i16,
352 frames = 7.333 ms and 1408 raw PCM bytes; full RTP/crypto/UDP/IP header
budget and actual path MTU must be checked before changing. The frame
position matters: for continuously generated samples, theoretical wait
for remaining samples to fill a packet lies in [0,7.333) ms, but burst
arrival and prebuffering change that distribution. Characterise E0 from
last required frame arrival and first frame age separately.
At 48 kHz, illustrative 176/352/704 frames represent 3.67/7.33/14.67 ms
and approximately 273/136/68 packets/s; 704 stereo i16 bytes = 2816
payload, generally above standard Ethernet MTU; not an approved choice.
Only test packet sizes/formats accepted by both endpoints and negotiated
protocol; no fragmentation or silently changed format. Smaller packets
may increase syscalls, IRQs, USB aggregation, network overhead and wakeups.

RtpRecorder::new allocates 50 packets' worth of samples (rounded) and 16
encoded packet buffers. 48k stereo PCM example 35,200 samples rounds to
65,536 = 128 KiB / 682.7 ms capacity; 16 × 352 frames = 117.3 ms nominal
media span. Combined capacity is not actual delay; can represent gaps,
partial data or already transmitted lead. Queue age (oldest valid frame),
not occupancy alone, determines freshness. Measure per-marker residence
and high-water, then investigate bounded encode-ahead (without starving
send) and smaller memory pool. Existing encode_all loops until no complete
packet or empty buffer unavailable, then sends; large batches can delay
first ready packet behind many encoded packets. Compare interleaved
encode/drain budgets vs current batching offline with identical input
timelines and actual accepted send behavior. Avoid increasing syscall count
without measuring energy/CPU and tails.

`rtp_tx_pacer.rs`: independent media and GCRA UDP limits; first accepted
packet establishes local media anchor (not real remote playout). Zero
write-ahead except MainHighAudio 150 ms; initial credit at least one packet.
UDP interval min(packet_duration/2,1 ms) with 4-packet burst. Deadline
is max(media deadline, UDP deadline); partial send retains FIFO suffix;
pause shifts anchor and UDP schedule. Record both deadlines, actual
wake, accepted prefix and retry reason. Distinguish intentional dwell
E3−E2 from lateness S0−E3 and socket backpressure. If reducing pacer
delay increases HU receive drops or just moves a queue to the car, no gain.
A higher write-ahead can reduce starvation but increase HU buffered age;
do not tune based solely on local queue occupancy. Instrument start/stop/
pause and deadline misses, long-run drift and burst recovery. Never bypass
encryption, nonce/sequence safety or ownership to improve speed.
`audio_proxy.rs` ignores _latency for car output, requests 32 ms, remaps
MainHighAudio to MainAudio before a later unreachable 75 ms condition.
Investigate source/car stream-type and requested vs returned metadata
as separate policy, not automatically "fix" to 75 ms. The reported 32 ms
is not a measurement of HU latency.

`carplay/catplay_audio/benches/audio_codecs.rs` already benchmarks AAC/Opus
throughput (five 200 ms aggregate timings after warm-up); reported p95 is
a percentile of those block averages, not per-packet deadline tail.
Extend proposed benchmarks to actual negotiated codec pairs, per-frame
p50/p95/p99/max, cold init, first valid output, codec priming/lookahead,
steady impulse response, PLC, quality and target ARM release-build cost
with video/USB contention. Codec algorithmic delay (sample index shift)
is distinct from CPU time. ALAC/AAC/Opus/PCM only where negotiated;
no forced codec downgrade or unverified encoded pass-through. Pass-through
could eliminate decode/re-encode only if exact codec, packetization,
sample clock, crypto rewrap and all ownership/control semantics agree;
not current default and distinct research track. DSP-free local PCM marker
generation itself should be negligible compared with buffering but measure.

### 2.4 USB network path and RF

`usb/catplay_iap2_usb/src/ncm_helper.rs` configures IPv6 link-local CDC NCM.
Verify the actual V851SE firmware, USB controller, active gadget function,
link speed, kernel commit and NCM implementation first. Linux gadget queue
length multiplier (qmult), NTB aggregation and TX timeout may affect
bulk service latency vs throughput; never assume a 480 Mbps bus guarantees
sub-ms packet delivery. Upstream f_ncm stable patch June 2021 changed
aggregation timer behavior; a 2026-08-17 proposal discusses restart on
empty TX freelist. Neither proves present target kernel has either behavior.
Trace network enqueue/dequeue, NTB fill/flush, usb request submission/
completion; distinguish gadget-side events from host usbmon URB events.
Actual bus capture or host instrumentation needs independently authorised
hardware/controlled HU; do not retain payload. Match by trial tag, socket
packet identifier and trace request/aggregate membership, not nearest
timestamp. Probe audio/video/control competition; evaluate latency under
small audio packets and bursty video traffic. Queue priority/qdisc,
aggregation timeout, qmult and MTU are candidate knobs only if supported;
change one at a time with readback, rollback and loss/fairness checks.
Consider video head-of-line and control starvation; never bypass USB roles
or disturb device during offline research.

For upstream Wi-Fi: log actual band/channel/width, signal, PHY rates, retry
and airtime statistics, power save, AP driver queue metrics, BT coexistence
and changes in traffic. Throughput is not latency. Use packet delay
variation per RTP sample intervals, burst loss and time-varying distributions;
cannot infer one-way propagation from ping RTT. Wi-Fi packet ingress minus
sender RTP sample time needs verified sender sample↔clock mapping; otherwise
relative transit variation only. Compare 2.4/5 GHz only on legal,
supported regulatory configuration and separately authorised bench; no
forced channel/power change, no intentional RF jamming. Replay synthetic
arrival traces on host first. Investigate non-inference passive link stats
rather than continuous high-rate probes during audio. A background throughput
test can manufacture the latency being measured. Use matched load controls.

### 2.5 Head unit and acoustics

Head-unit receive/jitter buffer, decode, mixer, sample-rate conversion,
DAC, DSP/EQ, amplifier and speaker are usually a black box on stock HU.
S0→A0 includes transport and all of these. External reference removes
capture clock ambiguity, not magically splits HU internals. A controlled
emulator instrumented at H0, decode, queue, DAC/loopback yields a known
reference and validates instrumentation, but does not identify actual HU
buffering. Measure real HU response to markers of different lengths,
arrival spacing (within negotiated pacing, no arbitrary burst), frequency
bands, channel, quiet volume and audio modes. Characterise frequency-dependent
group delay, direct/strongest arrival, impulse tail, spatial variation,
response to sustained load, startup vs steady, route switch/recovery.
A chirp through non-linear time-varying DSP is not a literal impulse
response; check repeatability and clipping. Never remove genuine DSP group
delay from user-facing latency as "measurement error." Geometry correction
only subtracts propagation to estimate speaker reference emission. Compare
direct wired and wireless through same HU and phone application, same
format and audio mode if possible. Wired baseline changes negotiation,
phone transport and buffers; subtracting it is a system-level incremental
difference, not proof of dongle-only delay. Stock dongle baseline may have
opaque internal phases. Record versions, session modes and uncertainty;
do not fabricate comparative results.

Apple WWDC23 describes enhanced/main buffered audio as a faster-than-real-time
transfer with up to two minutes of buffer, intended to improve resilience
and responsiveness. This is not a two-minute unavoidable output latency.
Source `carplay_tx/transmitter.rs` contains MainBuffered feature in a list
while `msg/streams.rs` has BufferedAudio type commented out. Audit whether
advertised capability and actual receive/forward implementation correspond,
without assuming runtime advertisement or support. Treat buffered music as
separate protocol/semantics study, not reduce all music queues to minimum
interactive-audio latency. Apple also recommends 5 GHz and interference
handling; not evidence of V851SE 5 GHz capability or performance.

## 3. Extend characterisation to perceived responsiveness (future gated scope)

The audio path shares CPU, radio and USB with screen/input. Record passive
contention telemetry as part of audio experiments; separate issue and explicit
authorisation for interactive or video marker work. `proxy_rpc/proxy_screen.rs`
sends screen frames on unbounded channel but awaits per-frame consumed ACK
(timeout 500 ms). `overlay_manager.rs` ACKs even for rejected/dropped frames;
ACK is not proof of send or display. `screen/tx/screen_tx_session.rs`
default max pending frames 8, actual configured limit must be logged;
at 60 fps eight frames represent ~133 ms of media time, not measured
display delay. Trace input receipt/forward (car_manager HID), phone UI
reaction, received encoded frame/PTS, proxy enqueue/ACK with outcome,
keyframe request, screen TX queue/TCP accepted and physical display.
Observe frame age and TCP head-of-line during concurrent audio. Do not
drop arbitrary interdependent H.264/HEVC delta frames; preserve keyframe
recovery and screen owner. Do not assume all frames render. External camera
or photodiode measures pixel change; input trigger and display must share
a calibrated clock. 60 fps camera quantization alone can be ~16.7 ms per
frame; rolling shutter/display scanout matter. Audio-video simultaneous
marker and common external recorder (photodiode + mic) measures A/V skew
without mapping phone clock; calibrated marker source A/V scheduling
required for end-to-end skew. Do not optimise audio latency independently
if lip sync deteriorates. Track command-to-audible (play/pause/seek), input-
to-photon, first frame after reconnect and skew as different endpoints.
Speech round trip and car mic direction need independent authorization,
privacy safeguards and different negotiated paths; no voice/call tests here.

## 4. Profiling design: low perturbation and clear lineage

Three levels, all default off, separate from existing audio-v1 snapshots:
A passive health aggregates, B bounded marker-specific event traces,
C offline/authorized bench kernel tracing. A uses counters/histograms,
queue age, deadlines, gaps, losses and generation with fixed-size per-stream
snapshots, no per-packet serialization. B uses preallocated per-producer
SPSC metadata rings with bounded event count and no I/O, allocation,
formatting, mutex shared across producers or raw audio in hot path.
Fixed-size event example 48 bytes (monotonic ns, trial ID, generation/
stream local handle, logical sample interval, event kind, status/flags,
auxiliary bracket ID); 2048 entries = 96 KiB per ring; cap total proposed
≤256 KiB including marker workspace and export staging, adapt count to
actual memory budget, no unlimited per-stream rings. Do not use raw SSRC,
addresses, device identifiers, media payload or credentials in export.
Store only temporary local RAM; drop trace events rather than block normal
audio; explicit sequence gaps and overflow make affected trials invalid.
Control path snapshots outside real-time worker. No hidden-tab polling,
persistent captured media or uploads. Existing private status export
is not sufficient for fine-grained tracing; preserve its read-only contract.
C uses bounded timestamp-only events, not packet/media capture. Calibrate
monotonic call cost, per-event write cost, kernel trace clock mapping,
timer resolution and trace-loss reporting on host before target.

Measurement observer effect experiment: instrumentation fully off,
compiled in but off, counters only, marker traces and kernel traces separately
under identical replay conditions. Proposed initial gate (not measured):
off-state identical frame/packet/lifecycle behavior; enabled marker
mode median additional local residence ≤0.25 ms and p99 ≤1 ms or explicitly
report larger effect and reduce sample rate, no new gaps, no increased
deadline-miss rate beyond confidence bound. CPU delta ≤2 percentage points
and bounded RAM on actual target are aspirational gates, calibrate against
baseline variance and device headroom; no target claim before approval.
Collect wall and CPU time, scheduling, RSS/PSS (aliased mmap distinction),
thermal/frequency, wakeups/s, interrupts, network bytes/packets and energy
where measured. Avoid sampling every packet during broad stress unless
necessary; use triggered ring around sparse markers and stratified sampling.
Sampled events must not hide tails; count all cheap error/deadline counters.
Measure control/export overhead independently. No production activation.

## 5. Experiment design and optimisation objective

Offline-first trace replay: deterministic virtual time of input RTP packet
arrival, payload-free sequence/sample indices, separate service-time models
and constraints. Simulate startup prefill, source and dest queue, encoder
packet completion, pacer media and GCRA deadlines, socket acceptance
including partial sends, and virtual HU playout. Use existing unit-test
patterns and pure mock fixtures, not target access. Compare same stimulus
and random seeds across variants. In simulation enforce ordered samples,
exact gap semantics, no invented timestamps, unchanged off-path operation,
bounded memory, stop/pause/lifecycle cancellation and no nonce reuse.
Inject known delay at EACH boundary independently and verify only expected
observables change; also combined delays, drift ±25/100/300 ppm,
reordering/duplicates, packet loss 0/0.1/1% and burst losses, burst arrivals,
scheduler stalls 1/5/20/50 ms, CPU pressure, partial sends, USB service
vacations and HU buffering. These values are synthetic stress inputs,
not assumptions about actual rates. Record false positives in markers
and unobservable components. Replay scenarios with independent clocks,
asymmetric sync paths, missing telemetry, and route/generation changes.
Use monotonic timestamps for durations even under wall clock adjustment.

Bench plan after review and separate authorisation:
(1) repeatably controlled sender→emulated receiver with known delay, (2)
dongle→controlled HU with shared-clock reference, (3) real HU direct wired
baseline, (4) stock wireless baseline, (5) CatPlay baseline, (6) selected
candidate changes, (7) regression/soak. No physical test now.
Characterize cold start, warm steady playback, pause/resume, seek/skip,
transition, reconnect, idle, low/moderate/high representative video
load, thermal stabilization, and legitimate background traffic. Separate
startup and stable-state distributions. Include sample rates, codec pair,
packet duration, stream flags, real buffer policy, versions, CPU load,
radio conditions, USB speed, HU state and volume in each stratum. No calls,
Siri, nav alerts or moving-car experiments. Stop on route change, audio
policy uncertainty, unexpected playback or any safety/quality regression.

Design of experiments: paired randomized ABBA blocks baseline vs candidate,
same audio template and physical geometry; randomized marker gap to
avoid phase-locking to packet/timer periods; explicitly stratify marker
frame position. Establish test-retest baseline on independent sessions,
warm-up and thermal state. Screening with fractional factorial only if
interactions and confounds explicitly listed; follow with full factorial
for suspected interactions (packet size × pacing, video × Wi-Fi,
NCM batching × queue multiplier, codec × CPU frequency). Do not change
many knobs and attribute result to one. For each candidate compare paired
effect on total and stage residence, not only mean. 20 valid trials
initially enough for exploratory median, not p99. Aim ≥1000 independent
or effectively independent samples per condition for rough tail estimate;
time-correlated data require session/block bootstrap and effective sample
size; report max and deadline-miss counts with uncertainty. Zero errors
in 1000 independent opportunities implies upper ~0.3% 95% event probability,
not zero risk. For 15 s short capture windows, aggregate many independently
rearmed windows; no policy bypass or high-volume marker streams to reach n.
Passive timing/controlled replay can collect many samples without audible
stimuli. Long-session passive soak estimates drift and burst loss separately.

Optimise a Pareto frontier: median/p95/p99 E2E and first-audio delay,
dropouts/lost/deadline-miss duration, A/V skew, CPU/RAM/energy, recovery,
perceived responsiveness, stability. A candidate is acceptable only if
it improves named latency endpoint beyond measurement uncertainty while
meeting predeclared non-regression bounds for quality, policy, security,
protocol correctness and responsiveness. Audible dropouts independently
detected via test stimulus or external measurement, not inferred from
ring overflow alone. No optimisation of calls/alerts by disabling policy.
Do not chase sub-ms local savings when HU dominates and uncertainty is
larger than gain. Report unidentifiable phases explicitly.

Adaptive buffer research: estimate arrival delay variation distribution
relative to RTP media time with drift removed; consider quantile plus
safety margin, slow decrease after stable period and fast recovery on
late loss, bounded by negotiated requirements and memory. Initial proposal
for evaluation only: evaluate 32/64/128/256 ms synthetic startup targets
and multiple jitter regimes; values outside negotiated contract are simulator
only. Differentiate buffer capacity from actual playout target. A buffer
cannot shrink already accumulated media age without verified rate correction,
allowed discontinuity or restart; no hidden drop/time-stretch. NetEQ is
useful prior art for adaptation/metrics, not a drop-in CarPlay replacement;
it may time-scale audio and has a different decoder/clock model. Tune
first static policy using measurements, only then consider a reviewed
bounded controller with hysteresis, minimum observation period, no rapid
flapping, rollback on quality degradation and opt-in. RFC 7005/5481
give vocabulary for nominal/max de-jitter delay and PDV; do not emit
unnegotiated RTCP XR or claim HU supports it.

## 6. UI and deliverables

A future local dashboard should show waterfall per matched trial with
measured/unobserved intervals, median/tails, confidence and calibration state,
packet timeline and deadline vs actual wake, queue occupancy AND oldest
frame age, xrun/gap/loss/PLC, device load/thermal, configuration fingerprint,
route state and paired comparison matrix. Report "unknown", "relative only",
"same-clock", "calibrated absolute" per metric. No stacked percentile bars.
Show cold/warm/steady separately; trace event counts and rejection reasons.
Offer bounded offline replay/export of anonymized metadata (explicit opt-in)
without raw media. Do not mix demo data and live values. Separate actual
measured latency from protocol-advertised target, theoretical capacity,
and estimated lower/upper bounds. Calibration version and source evidence
visible. Render derived metrics on phone/host where feasible; target
only records minimal timestamps/counters.

Proposed follow-on implementation slices, not created/authorized here:
1. Host-only trace/replay + event schema + synthetic golden fixtures
   including observability/identifiability and percentile tests.
2. Passive timing and marker detection through existing negotiated PCM,
   accepted send and queue/deadline telemetry; validate instrumentation cost.
3. Reversible local marker substitution after interlocks and design review.
4. Shared-clock reference calibration protocol and separately authorized
   benchmark, real-vs-emulated HU and direct/stock baselines.
5. Static startup/queue/codec/pacer optimisation based on real evidence;
   then USB/RF/CPU scheduling and adaptive policy separately, each with
   rollback and independent review.
6. Separate perceived interaction/video/A-V and reverse audio research.
Acceptance of #505 does not approve any implementation or hardware action.

## 7. New references and provenance (accessed 2026-12-01)

These supplement, not repeat, the parent research. No third-party code copied;
specs/Apple docs cited for facts, verify applicable copyright/license before
reuse. Upstream Linux source GPL-2.0-only as applicable to kernel files,
verify pinned notices; WebRTC BSD-style project licensing, Oboe Apache-2.0,
verify exact file notices before reuse. Source dates where available.

- [Apple WWDC23 Optimize CarPlay for vehicle systems, 2023](https://developer.apple.com/videos/play/wwdc2023/10150/),
  audio and connectivity chapters: buffered media, simultaneous stream mixing,
  enhanced Siri, 5 GHz and resilience. Public guidance, not a negotiated
  protocol or proof of actual car feature support.
- [RFC 5481, March 2009](https://www.rfc-editor.org/rfc/rfc5481.html),
  distinguishes packet-delay-variation metrics; [RFC 7005, September 2013](https://www.rfc-editor.org/rfc/rfc7005.html)
  describes de-jitter buffer reporting; [RFC 8868, January 2021](https://www.rfc-editor.org/rfc/rfc8868.html)
  provides congestion evaluation metrics. Concepts only.
- [Linux 6.6 ftrace docs](https://www.kernel.org/doc/html/v6.6/trace/ftrace.html)
  (6.6 released 2023), trace clocks and user/kernel marker correlation;
  [Linux 5.18 timerlat](https://www.kernel.org/doc/html/v5.18/tools/rtla/rtla-timerlat-top.html)
  (2022) separates IRQ and thread delay. Availability on target unverified.
- [Linux 6.8 gadget testing](https://kernel.org/doc/html/v6.8/usb/gadget-testing.html)
  (2024), NCM qmult attribute; [usbmon](https://cdn.kernel.org/doc/html/latest/usb/usbmon.html)
  rolling docs, host URB submission/completion semantics, timestamps not
  necessarily precise wire time. [June 2021 stable patch](https://lkml.iu.edu/2106.1/07594.html)
  NCM aggregation timer starts on first packet; [17 August 2026 patch proposal](https://lists.openwall.net/linux-kernel/2026/08/17/1825)
  discusses 300 µs NTB timer and empty TX freelist; proposal status and target
  applicability unverified. Investigate actual pinned target sources before
  any optimisation.
- [NetEQ design, pinned WebRTC source](https://webrtc.googlesource.com/src.git/%2Bshow/f90a3ad3b334dd164656bed05fd04f2b9b9a3937/modules/audio_coding/neteq/g3doc/index.md),
  commit date unverified, adaptive jitter and inter-arrival statistics.
  [NetEQ API branch 6422](https://webrtc.googlesource.com/src/%2B/refs/branch-heads/6422/api/neteq/neteq.h)
  reports relative arrival delay and buffer metrics. Do not port time-scaling
  or assume CarPlay permits it.
- [Android Oboe LatencyTuner](https://google.github.io/oboe/classoboe_1_1_latency_tuner.html)
  and [low-latency guide](https://developer.android.com/games/sdk/oboe/low-latency-audio?hl=en),
  rolling documentation: quantized buffer sizes, xrun-guided tuning; relevant
  methodology, not a runtime dependency or CarPlay protocol model.

## 8. Research closure and blockers

Source proves explicit local gates/capacity/pacer behavior, not dominant
measured latency or actual negotiated car response. Highest-leverage initial
decision is instrument the existing paths before tuning. Passive ingress
detection + exact send lineage + external calibration reduces uncertainty;
one-phone relative mode remains useful. Missing safe active stream and
authoritative interlocks, actual browser capture route/latency, #281 exclusive
anchors, pinned target kernel/USB instrumentation and real HU observability
are genuine gates. The controlled-emulator and real vehicle experiments
are distinct. No code/test execution on device, no implementation, no
activation, no resource reservation or changed radio settings in #505.
