# Latency Lab: evidence-accounting addendum (review response)

**Orch #505 - 11 December 2026 - offline research/design only.** Read at main
`709cd09a817259511948a5634c068b905782afb4`. This addendum extends
[LATENCY-LAB-DONGLE-STIMULUS-2026-12-01.md](LATENCY-LAB-DONGLE-STIMULUS-2026-12-01.md)
and
[LATENCY-LAB-E2E-CHARACTERISATION-2026-12-01.md](LATENCY-LAB-E2E-CHARACTERISATION-2026-12-01.md),
and reuses
[LATENCY-LAB-ONE-IPHONE-PRIOR-ART.md](LATENCY-LAB-ONE-IPHONE-PRIOR-ART.md)
(#232) rather than repeating them. No device, vehicle, audio route, radio,
firmware or production access; no live observation; no code. Every hardware
or route statement below is a proposal, not a guarantee.

## 0. Status of the reviewed research

Both parent documents are byte-identical at main `709cd09a` to PR #116
revision 3 head `3f78bbc232a250948002a944c6671b18d2a3c91e`. That revision is
reachable from main through integration commit
`c06d211361abc5bac92bfa562d09d92a8d6fdc05` ("Integrate frozen PR116 rev3
latency research"), even though the Orch PR record is closed and records no
merge SHA. The research is therefore already published in main; this
document does not restate it.

The outstanding review asks for tighter evidence accounting, not new
research. Section 1 maps each request. No measurement result changes,
because no measurement was made.

## 1. Review-response matrix

| Requested evidence item | Existing coverage | Added here | Residual limit |
|---|---|---|---|
| Exact PCM/frame ground truth and source-clock provenance | DONGLE sections 4, 6, 8.1; E2E boundaries P0-P2 | Section 2 | Physical presentation remains unobservable without a reference |
| Separate USB/host, stream, sample and capture clocks | E2E boundary table and clock-distinction rule; DONGLE section 4 | Section 3 | Production head-unit clock authority is unknown |
| Conservative uncertainty and identifiability limits | DONGLE sections 4, 5, 8.2; E2E section 5 | Section 4 | Unknown capture latency prevents any finite absolute budget |
| Distinguish buffered from presented frames | DONGLE "packet acceptance is not playout"; E2E buffer-capacity vs playout-target | Section 5 | Presentation requires a calibrated external reference |
| Pin external-source provenance/version | DONGLE sections 2, 8.3, 8.4; E2E section 7 | Section 6 | Several sources are rolling or undated and cannot be retroactively pinned |
| Label all hardware/route safety guarantees as proposals | DONGLE sections 6, 7; E2E section 8 | Section 7 | No hardware evidence exists in #505 |

## 2. PCM/frame ground truth and source-clock provenance

### 2.1 Frame identity

A frame is one sample for each channel; a stereo i16 frame is two
interleaved samples. A trial frame is identified by the tuple

```
(generation, direction/stream type, template_id, template_sha256,
 template_frame_index, rtp_extended_frame_index, wire_seq, wire_ts_u32,
 packet_frame_offset, channel_count, sample_format)
```

No field may be inferred from another by assuming a nominal rate, packet
duration or channel count. A packet header timestamp identifies a media
timeline, not the first marker frame inside it.

### 2.2 Template manifest (proposal)

Before a trial, record:

- generator version, seed and algorithm;
- negotiated sample rate, channel count, sample format and interleaving;
- exact frame count, taper and first nonzero reference frame;
- SHA-256 of the exact PCM bytes and of the per-packet frame-offset manifest;
- expected packet count and per-packet frame offsets.

Acceptance requires the observed bytes and frame indices to match the
manifest exactly. A correlation peak alone is not ground truth.

### 2.3 Source-clock provenance

"Source clock" means the clock that produced the PCM frames; it is not
necessarily the clock that paces their consumption.

- For a dongle-generated marker, generation is timestamped on D (dongle
  monotonic). The frame's media index belongs to the negotiated stream/sample
  domain. Consumption and commit are paced by the destination timeline, so q
  is not g plus a nominal duration.
- For a phone-generated marker, generation belongs to the phone graph
  timeline (B / AudioContext render timeline), and any D observation is mapped
  with an affine interval map, never assumed equal.
- Record g, template frame index, q, e and s separately. Do not derive one from
  another by nominal rate. A media timestamp is a lineage identifier, not a
  physical observation.

### 2.4 Frame events

| Event | Definition | Observable evidence | Effect on the trial |
|---|---|---|---|
| Drop | A manifest frame index is absent from the forwarded sequence | Index discontinuity; ring gap; accepted-prefix shortfall | Invalid |
| Repeat | The same frame index is forwarded twice | Non-monotonic or duplicate index | Invalid |
| Underrun | The consumer needs frames but the producer has none | Empty source ring; silence/concealment insertion | Invalid |
| Overrun | The producer has frames but the destination is full | Ring overflow; blocked producer; discarded data | Invalid |
| Reorder | Frame indices arrive out of order | Sequence/index inversion | Invalid unless explicitly reassembled and proven |
| Concealment | Decoder synthesizes frames not present in the source packet | Decoder error/concealment path | Invalid; never attribute a marker to concealed data |
| Truncation | Only part of an encoded packet is accepted | Accepted-prefix bracket shorter than packet suffix | Invalid for the unaccepted suffix |

Detection combines sequence and extended-timestamp continuity, ring
gap/overflow counters, codec error/concealment flags, accepted-prefix
bracketing and template correlation stepping by exactly one frame. An
affected trial is reported invalid; missing intervals are never
reconstructed.

### 2.5 Acceptance rule

A valid trial has a contiguous, monotonic run of exactly the manifest frames,
with verified channel mapping and no drop, repeat, underrun, overrun,
reorder, concealment or unaccepted suffix. Partial markers, wrap ambiguity
and generation changes invalidate the trial. Anything else is reported as
"no valid estimate", not as a latency.

## 3. Clock register

Each timestamp belongs to exactly one clock and carries its clock ID, boot
or session epoch and generation. The same identifier is never reused across
a restart, suspend, route change or page hide.

| ID | Clock/domain | Authority | What it timestamps | What it cannot establish |
|---|---|---|---|---|
| C-usb | USB host controller and gadget/NCM timing | Host kernel/controller | URB submit/complete, aggregation timing | Head-unit receipt, playout or speaker emission; usbmon time is not precise wire time |
| C-dongle (D) | Dongle monotonic (kernel RAW/MONOTONIC) | Dongle kernel | g, q, e, s, ring and pacer events | Phone render/encode time, head-unit DAC or acoustic time |
| C-stream | RTP media/sample domain (extended frame timestamp; u32 on wire) | Stream sender timestamp | Packet media timing, deadlines, decode timeline | Wall-clock send time or playout without a verified anchor (#281) |
| C-sample | PCM sample clock at source/destination rings | Negotiated stream/codec domains | Frame indices, ring occupancy, packet assembly | A shared oscillator between source and destination; nominal rate equality is not calibration |
| C-hu (H) | Head-unit receive/decode/mixer/DSP/DAC/playout | Head unit | H0/H1, playout buffer, DAC | Anything on a production head unit without an external reference |
| C-browser (B) | Browser performance clock and AudioContext render timeline | Browser/OS | Worklet frame indices, context time, message delivery | Microphone ADC time or acoustic onset |
| C-capture | Capture/ADC clock and OS/browser input path | Device/OS/browser | ADC sample index, graph delivery | Speaker emission; a reported latency property is not an independently measured capture time |
| C-ext | External reference ADC clock (bench only) | Authorized bench interface | Reference-event and microphone sample indices | Nothing outside a separately authorized bench |

Rules:

- Never subtract timestamps from different clocks without an explicit affine
  interval map, a stated validity epoch and a propagated rate uncertainty.
- Same-clock intervals are defensible even when global synchronization is
  poor. Cross-clock intervals are only as good as their mapping bounds.
- Rate error accumulates: an illustrative 100 ppm over 10 s is 1 ms, and over
  one minute is 6 ms. A fit residual is not a bound on unobserved asymmetry or
  drift.
- USB/host, stream, sample and capture are distinct domains. Equal nominal
  rates, a shared packet timestamp or a matching buffer length do not make
  them one clock.
- Use UTC or wall-clock time for display only, never for durations.

## 4. Conservative uncertainty and identifiability

The measurement model and error-budget table remain DONGLE sections 4 and 5.
This section states the admissibility rules for any number derived from them.

For marker frame f, in the parent notation:

```
Y_s(f) = M(c(f)) - F(s(f)) = (a - s) + T_air + L_cap + e_sync + e_corr
D_speaker = Y_s - T_air - L_cap   only if F and L_cap are calibrated
```

Rules:

- Report intervals, never a bare point: each timestamp is [lo, hi]; durations
  telescope as [b_lo - a_hi, b_hi - a_lo].
- Sum systematic bounds conservatively; report random spread and confidence
  intervals separately. Do not root-sum-square unknown biases.
- If capture latency L_cap is unknown, there is no finite absolute budget and
  no absolute speaker latency claim. Relative differences require demonstrated
  stability and a reported residual systematic bound.
- Shared unknown constants (clock offset, capture latency, geometry) are not
  resolved by repetition. A/B blocks cancel offset exactly but not rate error
  or changing buffers.
- A closure identity is algebra, not independent validation. Validate with an
  inserted known delay or an external reference.
- Do not infer calibration from nominal sample rates, buffer capacity,
  negotiated latency values, RTP/RTCP arrival timestamps or kernel timestamp
  availability alone.

Identifiability matrix:

| Quantity | One iPhone plus dongle | Calibrated external reference needed | Notes |
|---|---|---|---|
| g->q, q->e, q->s, g->s | Yes, on D, if the tag survives | No | Same-clock intervals |
| Phone P->r (ingress) | Yes up to B<->D mapping bounds | No | Includes phone render/encode |
| s->a (head unit plus air) | No absolute value | Yes | A/B gives change only |
| a->c (capture) | No | Yes | Structurally confounded with s->a |
| c->b (graph delivery) | Yes, on B | No | Receipt latency only |
| Absolute speaker emission | Non-identifiable | Yes | Requires F, L_cap and air path |
| Head-unit buffer vs capture delay | Non-identifiable | Yes | Identical acoustic effect |
| Full-minus-local upstream U | Only under matched conditions | Recommended | Requires matched paths, rates, clocks, state and correlated-error analysis |

## 5. Buffered versus presented frames

| State | Meaning | Evidence that may establish it | What it does not establish |
|---|---|---|---|
| Generated (g) | Template frame selected by the generator | Template manifest plus D bracket | That it entered the stream |
| Committed (q) | Frame written to the destination ring | Ring commit metadata with logical index | Encoding or sending |
| Encoded (e) | Frame is part of a complete encoded packet | Recorder metadata | That the packet was sent |
| Accepted (s) | Packet prefix accepted by the socket call | Send bracket around the actual callback | Kernel/USB transmission, head-unit receipt or playout |
| Buffered | Frame resident in any source, destination, encoded, kernel, USB or head-unit queue | Queue occupancy and oldest-frame age | That it left the queue or is audible |
| Presented | Frame consumed by the output device (DAC) | Not observable from the sender | Acoustic emission |
| Emitted (a) | Frame physically emitted at the speaker | Calibrated acoustic or electrical reference | Capture-side timing |
| Captured (c) | ADC frame delivered into the browser graph | Worklet frame index and correlation lag | Acoustic onset at the speaker |
| Delivered (b) | Result delivered to JavaScript | B timestamp | Anything about presentation |

Rules:

- Reserve "played", "presented", "emitted" and "heard" for their exact
  states. Say "accepted for transmission" when only s is known.
- Accepted or encoded frames are upper bounds on presentation, not evidence
  of it. Queue occupancy is buffered evidence; it does not prove presentation.
- Presented-frame count can never exceed accepted-frame count, but accepted
  does not imply presented.
- Head-unit playout buffering is bounded only experimentally, and its bound
  enters the uncertainty budget. Immediate local cancellation is not proof of
  immediate acoustic silence.
- Presentation and emission claims require an external-reference evidence ID
  and are out of scope for #505.

## 6. External-source provenance and version pinning

Every citation records the exact URL, title, version or date, access date,
pin state, the claim it supports, whether it is documented prior art or a
project assumption, and any reuse limit. Code reuse additionally requires
per-file license verification at the pinned revision.

- **Pinned** means an immutable identifier: RFC number, kernel documentation
  version, AOSP tag, commit SHA, dated W3C draft, paper number or WWDC session.
- **Rolling** means the URL serves "latest", "current" or undated API content.
  Record the access date, quote narrowly and re-verify before each revision.
- **Unverified** means a pin exists but its date, status or applicability was
  not verified. It is not established evidence.

Pinned or dated sources already cited by the parent documents:

- **RTP/RTCP and network time:** [RFC 3550](https://www.rfc-editor.org/rfc/rfc3550) (July 2003),
  [RFC 5905](https://www.rfc-editor.org/rfc/rfc5905) (June 2010),
  [RFC 5481](https://www.rfc-editor.org/rfc/rfc5481.html) (March 2009),
  [RFC 7005](https://www.rfc-editor.org/rfc/rfc7005.html) (September 2013),
  [RFC 8868](https://www.rfc-editor.org/rfc/rfc8868.html) (January 2021).
  Pin: RFC number. Documented prior art for RTP/RTCP clocks, offset/RTT
  estimation, PDV and de-jitter vocabulary.
- **W3C specifications:**
  [High Resolution Time WD](https://www.w3.org/TR/2026/WD-hr-time-3-20260225/) (25 February 2026),
  [Media Capture and Streams CRD](https://www.w3.org/TR/2026/CRD-mediacapture-streams-20261119/) (19 November 2026),
  [WebRTC Encoded Transform WD](https://www.w3.org/TR/2026/WD-webrtc-encoded-transform-20260319/) (19 March 2026).
  Pin: dated WD/CRD. Documented prior art for monotonic browser time,
  capture-latency semantics and encoded-transform timestamps. Availability
  on the target remains an assumption.
- **Linux kernel documentation:**
  [6.1 socket timestamping](https://docs.kernel.org/6.1/networking/timestamping.html),
  [6.6 ftrace](https://www.kernel.org/doc/html/v6.6/trace/ftrace.html),
  [5.18 timerlat](https://www.kernel.org/doc/html/v5.18/tools/rtla/rtla-timerlat-top.html),
  [6.8 gadget testing](https://kernel.org/doc/html/v6.8/usb/gadget-testing.html).
  Pin: kernel version in the URL. Documented prior art for distinct TX
  timestamp points, trace clocks, IRQ versus thread delay and NCM qmult.
  Target availability is unverified.
- **Android/Oboe:**
  [OboeTester at android-14.0.0_r18](https://android.googlesource.com/platform/external/oboe/+/refs/tags/android-14.0.0_r18/apps/OboeTester/docs/Usage.md).
  Pin: AOSP tag. Documented prior art for reference bursts, loopback and
  glitch/latency distinctions; not a CarPlay result. The
  [AOSP measurement guide](https://source.android.com/docs/core/audio/latency/measure?hl=en),
  [Oboe repository](https://github.com/google/oboe),
  [LatencyTuner](https://google.github.io/oboe/classoboe_1_1_latency_tuner.html) and
  [low-latency guide](https://developer.android.com/games/sdk/oboe/low-latency-audio?hl=en)
  are rolling; re-verify before use. Oboe is Apache-2.0 per repository, with
  per-file notices to check.
- **Stimulus and measurement prior art:**
  [Farina, AES convention paper 5093](https://aes.org/publications/elibrary/elibrary-page/?id=10211)
  (2000): pin by paper number; sweep/deconvolution separates linear impulse
  response and distortion; no code or license assumed.
  [Room EQ Wizard measurement guide](https://www.roomeqwizard.com/help/help_en-GB/html/makingmeasurements.html)
  is undated rolling documentation: electrical or acoustic reference
  stabilizes repeated impulse responses and drift must be handled; it is not
  an absolute system-delay measurement.
- **Pinned source code:**
  [WebKit CoreAudioCaptureUnit.cpp at `eaba1c2`](https://chromium.googlesource.com/external/github.com/WebKit/webkit/%2B/eaba1c267428516c010a7ede5ae9844a4c8f9ed3/Source/WebCore/platform/mediastream/mac/CoreAudioCaptureUnit.cpp)
  (commit date unverified),
  [NetEQ design at `f90a3ad`](https://webrtc.googlesource.com/src.git/%2Bshow/f90a3ad3b334dd164656bed05fd04f2b9b9a3937/modules/audio_coding/neteq/g3doc/index.md)
  (commit date unverified) and
  [NetEQ API branch 6422](https://webrtc.googlesource.com/src/%2B/refs/branch-heads/6422/api/neteq/neteq.h)
  (mutable branch ref). Pin: SHA for the first two; branch head is not immutable.
  Source inspection only, not the installed build. Per-file license
  verification is required before reuse.
- **Apple material:**
  [WWDC23 session 10150](https://developer.apple.com/videos/play/wwdc2023/10150/) (2023),
  [archived route-change guide](https://developer.apple.com/library/archive/documentation/Audio/Conceptual/AudioSessionProgrammingGuide/HandlingAudioHardwareRouteChanges/HandlingAudioHardwareRouteChanges.html)
  (2017-era), [AVAudioTime](https://developer.apple.com/documentation/avfaudio/avaudiotime),
  [inputLatency](https://developer.apple.com/documentation/avfaudio/avaudiosession/inputlatency),
  [currentRoute](https://developer.apple.com/documentation/avfaudio/avaudiosession/currentroute)
  (undated API pages). WWDC is dated public guidance, not a negotiated
  protocol; the API pages are unpinned and recorded by access date only.

Rolling or unverified sources already cited:

- [usbmon](https://cdn.kernel.org/doc/html/latest/usb/usbmon.html) serves
  "latest": URB submit/complete semantics, with timestamps not necessarily
  precise wire time. Provisional.
- [June 2021 NCM stable patch](https://lkml.iu.edu/2106.1/07594.html) is a
  pinned message. The [17 August 2026 NCM patch proposal](https://lists.openwall.net/linux-kernel/2026/08/17/1825)
  is a proposal, not accepted evidence; status and target applicability are
  unverified.

Project assumptions, distinct from prior art:

- That the V851SE/USB path exposes useful host or wire timestamps.
- That Safari's context-to-performance mapping is stable on the target.
- That the head-unit playout policy is stable across paired trials.
- That AEC/AGC treat phone-origin and dongle-origin markers similarly.
- That nominal 48 kHz implies matched oscillators.
- That an accepted send implies head-unit receipt.

Each assumption is labeled as such, is falsifiable, and must be tested or
rejected before it supports a claim.

## 7. Proposal labels for hardware and route safety

Every hardware, route or audio-policy statement is `[PROPOSED]` unless it
carries an evidence ID from an authorized measurement. Promotion is an
evidence event, not a wording change.

| Claim | Current label | Evidence required to promote | If evidence is absent |
|---|---|---|---|
| A silent, active Media MainAudio interval can be found safely | PROPOSED | Authoritative stream/duck state plus a certified silent span on a bench | Refuse; never wake a paused stream or replace audible audio |
| Marker substitution preserves ownership, format, pacing and ducking | PROPOSED | Offline mock proof plus bench trace of unchanged off-path behavior | Redesign or abort |
| Parked/no-call/no-Siri/no-nav/no-radio/no-duck state is authoritative | PROPOSED | Reviewed interlock source with fail-closed unknown handling | Keep diagnostics disabled |
| Microphone capture does not change the car audio route | PROPOSED | Route probe before, during and after capture on an authorized bench | Stop; use an external reference |
| The marker is effectively inaudible at the chosen volume | PROPOSED | Calibrated low-volume measurement | Do not run; never escalate volume automatically |
| Stop/abort bounds residual playback | PROPOSED | Measured head-unit buffering bound and teardown test | Do not claim instant silence; abandon the trial |
| Exclusive negotiated ownership is preserved | PROPOSED | Source-level and bench evidence; #281 remains separate | Reject the implementation |
| Bounded memory, no real-time I/O and no added lock in the audio path | PROPOSED | Offline allocation/latency proof against a target budget | Reject the implementation |
| No new stream SETUP/RECORD, audio server or extra producer | PROPOSED | Code review of the exact implementation | Reject the implementation |
| Head-unit buffering is stable enough for paired A/B | PROPOSED | Repeated paired runs with a test-retest bound | Report relative results as invalid |
| Full-minus-downstream subtraction identifies upstream delay | PROPOSED | Matched paths, rates, clocks and state plus correlated-error analysis | Report non-identifiable |

No row is a guarantee. Any live test, implementation or route change needs
separate explicit authorization; this document grants none.

## 8. Focused validation

Offline checks on this document only, at the checkout recorded in the PR:

- `git diff --check` for whitespace errors.
- Every relative Markdown link resolves to a file in this checkout.
- Every external URL in this document already appears in the parent documents
  (no new external source was introduced).
- Required section headings are present.
- Safety words ("guarantee", "safe", "verified", "proven") are negated,
  qualified or labeled PROPOSED.

No Markdown linter, link checker or documentation test target exists in the
repository, so no other documentation validation was run. No code, device,
route, radio, firmware, production or CI activity occurred.

## 9. Non-claims and disposition

This addendum contributes no measurement, no code, no device or route access,
no firmware change and no production change. It tightens terminology and
evidence accounting only. Its parent research remains the reviewed source for
the design; the PR is left open for coordinator disposition.
