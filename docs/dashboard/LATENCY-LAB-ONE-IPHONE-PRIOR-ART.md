# Single-iPhone CarPlay Latency Lab — prior art and feasibility gates

**ISSUE-232 · 25 November 2026 · Research only; no target/device or recording operations**

This report incorporates the completed T3 Beam free-model public-source investigation (`ses_def944a42fferVMYQWS6DBJYR3`, original [T3 thread](https://app.t3.codes/threads/d1d6300a-6b4c-4426-b7bf-89eea62dd7a4/mcp%3Aa465f28e-7430-426f-8a0b-051d31d7a62c)) and an **independent GPT-6 source audit**. In particular, it *corrects* the research agent's assertion that one-iPhone Web Audio + microphone capture through active CarPlay is already proven feasible and its outdated Safari `AudioContext.outputLatency` compatibility claim. The paper and browser sample demonstrate **generic** round-trip estimation, **not** CarPlay-specific routing or absolute speaker latency. Public-source verification cannot replace an on-device test.

## 1. Decision

**Recommend a minimal, parked-car, one-iPhone routing feasibility experiment first; then adapt the existing MIT-licensed browser MLS test.** Do not build a full Latency Lab or deploy to the V851SE before route/capture behavior is observed on the exact iPhone/iOS/head unit. Fallback to a camera-first optical or record-then-analyse mode if Safari microphone capture interrupts CarPlay. Keep all computation local, with no mic or camera samples uploaded to the dongle or saved by default.

The core unknown is not cross-correlation, which is established. It is whether Safari can **send a measurement sequence through the CarPlay path while simultaneously capturing car-speaker sound with the iPhone's own microphone** and leaving the head unit's audio route unchanged. WebKit [bug 282939](https://bugs.webkit.org/show_bug.cgi?id=282939), reported **11 November 2024**, documents microphone acquisition changing the output device to the iPhone speaker on iOS 17.6.1/18.1; a 2025 comment describes an `audioSession` reset workaround, but this is not a proven CarPlay solution. The [Apple CarPlay Developer Guide](https://developer.apple.com/download/files/CarPlay-Developer-Guide.pdf), revised **13 October 2026**, says recording generally isn't supported in CarPlay apps and can interfere with car audio, Siri and calls (section “Audio / Recording,” printed page 30). That rule concerns CarPlay apps; it is **not** a verified Safari prohibition, but raises the severity of the routing test.

## 2. Prior art (relevant, not reinvented)

| Existing work | Date | What it actually establishes | Transfer to CatPlay |
|---|---|---|---|
| [Gil Panal et al., MLS round-trip latency, WAC 2025](https://doi.org/10.5281/zenodo.17642262) and [MIT web app](https://github.com/gilpanal/weblatencytest) | paper 2025; repo 2024 onward | Browser audio stimulus and microphone cross-correlation estimate **total playback→capture loopback** delay; includes reliability checks and repeated trials | Reuse stimulus, correlator, rejection logic and MIT notices. No CarPlay routing validation. |
| [Hi-Audio/latency-test web component](https://github.com/idsinge/latency-test) | available 2026 | Alternate browser packaging of the MLS method | Compare implementation cost; not independent evidence of CarPlay. |
| [Web Audio API 1.1 Working Draft](https://www.w3.org/TR/webaudio-1.1/) | 22 September 2026 | Audio graph and timing APIs, including `getOutputTimestamp` and `outputLatency` semantics | Timing instrumentation, **not** hardware-confirmed end-to-end delay. |
| [WebKit bug 282939](https://bugs.webkit.org/show_bug.cgi?id=282939) | 2024-11-11; workaround comment 2025-02-10 | `getUserMedia({audio:true})` can change input/output route, disrupt external playback | Critical one-iPhone CarPlay viability gate; require observed output route before/after. |
| [WebKit bug 285826](https://bugs.webkit.org/show_bug.cgi?id=285826), [MDN compatibility data](https://chromium.googlesource.com/external/github.com/mdn/browser-compat-data/+/HEAD/api/AudioContext.json) | fixed January 2025; Safari **18.4** | `AudioContext.outputLatency` is implemented in modern Safari (iOS mirrors desktop support) | Agent report's “unsupported” claim is **outdated**. Still an estimated subpath only, not speaker latency; feature-detect and treat as diagnostic. |
| [Apple Developer Forum: residual WebKit AudioContext and wireless CarPlay](https://developer.apple.com/forums/thread/828298) | May 2026 | One developer's report of audio stuttering if WKWebView leaves an AudioContext alive | Anecdotal CarPlay-specific risk; close/stop contexts and tracks in `finally`. |
| [WebKit bug 218012](https://bugs.webkit.org/show_bug.cgi?id=218012) | 2020 onward; 2023 workaround | Microphone permission changes iOS playback volume/routing; `navigator.audioSession.type` can affect routing | Feature-detect. Do **not** blindly toggle categories in a production CarPlay session. |
| [MDN getUserMedia](https://developer.mozilla.org/en-US/docs/Web/API/MediaDevices/getUserMedia) | current documentation | Camera/mic permission and **secure context** required | Local raw `http://192.168.x.x` dashboard is **not** an acceptable capture origin; use trusted HTTPS or genuinely phone-local localhost. |
| [Catchin' Sync](https://quietart.co.nz/catchinsync/) | app since 2012; per-iOS offset table updated through 2026 | iPhone camera/video + acoustic events can estimate **A/V sync**; clapper calibrates camera-vs-mic offset | Proven *native-app* concept. Native 240-fps calibration offsets must **not** be applied unmodified to Safari camera capture. |
| [Šmíd & Matas, rolling-shutter flash synchronisation](https://cmp.felk.cvut.cz/~smidm/rolling-shutter-camera-synchronization-with-sub-millisecond-accuracy.html), [code](https://github.com/smidm/flashvideosynchronization) | article Dec 2016; VISAPP 2017 | Flash row positions can synchronize **calibrated camera streams**, sub-frame resolution | Not proof that phone-web-camera→head-unit response is measurable to sub-ms: exposure/readout and stimulus timing must be calibrated. |
| [AVLatency/Latency-Measurement](https://github.com/AVLatency/Latency-Measurement) | public repository; date not verified | Open hardware/software techniques for consumer-device latency measurement | Alternate methods and test vectors; no direct browser+CarPlay drop-in. Verify license before reuse. |

**Novelty:** The signal-processing algorithms, rolling-shutter approach and calibration are established. A small CatPlay-specific integration (time-aligned actual C2A ring telemetry and one-phone sensor-based *relative* measurements) could be useful, but is not a novel general latency measurement method. No patent freedom-to-operate conclusion is claimed.

## 3. Alternatives, evidence level and verdict

| Mode | Stimulus and single-iPhone measurement | Result it can honestly report | Principal blocker | Priority |
|---|---|---|---|---|
| **A. Web Audio MLS/chirp + Safari microphone** | Phone web page plays via **confirmed** CarPlay output; same phone mic captures car speaker; MLS correlation | **Closed-loop** browser playback→physical speaker→mic→browser delay, relative wired/wireless or setting deltas | `getUserMedia` may reroute audio or select **vehicle** microphone; browser cannot force exact output device | **First, only as route feasibility spike** |
| **B. Camera-only + CatPlay-native visible flash** | Dongle's existing/native dash generates known flash *on the actual head-unit display*; phone's rear camera observes it; web page logs trigger + capture data | Trigger→display **response** (including web request, dongle/UI, display and capture) with uncertainty. With repeated light events, compare relative display paths | A Safari phone-screen flash is **not** itself a CarPlay-screen flash; requires an actual HU-rendered source. Cross-device clocks/HTTP RTT prevent absolute transport decomposition | **Best fallback if mic path disrupts CarPlay** |
| **C. Single iPhone camera+mic captures paired HU flash and beep** | Dongle drives simultaneous optical/acoustic markers while phone records both | **A/V arrival difference** after calibrated camera/mic offset; it does not uniquely measure absolute latency of either | Whether mic recording alters CarPlay, whether HU can simultaneously generate both, WebKit track timestamp fidelity | **Second-stage experiment** |
| **D. Record externally on same iPhone, analyse afterwards** | Parked car: native iPhone Camera records HU screen/speakers while HU runs autonomous test; later select local file in browser for local analysis | Relative A/V timing for captured event; no live web mic permission; calibrate camera offset with a clapper | Native recording itself may alter active CarPlay route; test. Source stimulus must not depend on foreground Safari. | **Low-cost manual fallback** |
| **E. Phone-only local speaker→mic baseline** | No active CarPlay; reproduce browser MLS with built-in speaker/mic | Device/browser loopback baseline **for that routing mode** | The mic/audio category may differ when CarPlay is connected. Subtracting this baseline may be invalid. | **Calibration/control, not a CarPlay result** |

One phone **does not automatically mean** one synchronized timestamp domain. The sensor frame timestamps, audio render sample clock, UI `performance.now()`, dongle clock and physical stimulus are different reference points. In a closed-loop experiment a same-device source/reference can estimate total delay; isolating the **one-way CarPlay contribution** requires a demonstrably stable input latency/baseline or another calibrated timestamp/hardware reference. Treat any derived one-way figure as *model-dependent*, not physically measured ground truth.

## 4. Accuracy and calibration budget

Use a model, not an unsupported “±1 ms” headline:

`T_observed ≈ T_scheduled→iPhone_output + T_CarPlay_transport + T_HU_processing + T_speaker + T_air + T_phone_mic_capture + T_browser_capture`.

- **Acoustic propagation:** ~343 m/s at room temperature, hence **~2.9 ms/metre** (or ~0.9 ms at 30 cm). Record phone-to-speaker distance and cabin temperature if precision matters. Reflections and speaker group delay can dominate first-peak selection.
- **Digital correlation:** at 48 kHz, an individual PCM sample is **0.0208 ms**, but this is **signal index resolution**, not end-to-end timing accuracy. iOS capture DSP, hardware buffering, route changes and waveform ambiguity may add tens of milliseconds of bias. The WAC 2025 method does **not** establish a universal one-iPhone CarPlay error bar.
- **Video capture:** 30/60/240 fps nominal frame periods are **33.3/16.7/4.17 ms**, but Safari's actual supported capture fps and timestamp mapping must be measured. Sub-frame rolling-shutter claims require row-period, exposure and source flash calibration. Display refresh (often 60 Hz) introduces another **0–16.7 ms** phase uncertainty at 60 Hz.
- **Sync bias:** calibrate the iPhone's *chosen capture path* using an instantaneous local sight+sound event (e.g., clapper) before and after a session. Catchin' Sync's published offsets are for its native camera workflow; they do not validate a WebKit capture path.
- **Statistical reporting:** ≥20 valid trials per condition; show `n`, median, spread (p10/p90 or median absolute deviation), and a bootstrap 95% interval. Reject/flag ambiguous correlation peaks according to measured peak-to-sidelobe ratio and clipping/AGC evidence; “+18 dB” from a cited MLS implementation is a candidate algorithm threshold, **not** a universal acceptance criterion. Keep rejected trial count. Never display a false decimal-millisecond certainty from camera frames.
- **Difference measurements:** compare A vs B with the **same route, microphone, geometry, audio category and calibration**. If a route changes between runs, label the comparison *incomparable*, not “CarPlay latency improvement”. Cross-reference current C2A `audio-v1` and `audio-pipeline-v1` observations by device/generation and timestamps; their queue milliseconds are **not** independent speaker-arrival timing evidence.
- **Web audio reported latency:** Safari 18.4+ exposes estimated `outputLatency`; capture and display it as an optional explanatory field only. It omits downstream car transport/HU/speaker effects and can be zero/unavailable. Do not subtract it to manufacture “true latency”.

## 5. Safe phased proof of concept (parked car only)

**Phase 0 — route feasibility, no precision claims.** A standalone trusted-HTTPS page, not the production dongle HTTP origin, first confirms permissions/feature detection. Explicit user tap to play 1 short modest-level test tone through the selected system route; verify *audibly* it comes from car speakers. Then request microphone input, check `getSettings()` and `enumerateDevices()` where available, play another short tone and ask the human where it came from. Show resulting route changes, ability to capture a chirp, and error/permission reasons. Do not use hidden audio recording, automatic upload, live car radio/Siri/calls, or long-lived AudioContexts. If CarPlay playback moves to the phone speaker or recording commandeers the car mic/voice path, **fail and stop**, rather than alter iOS audio categories behind the user's back.

**Phase 1 — acoustic browser MLS only if Phase 0 passes.** Adapt only the MIT MLS generator/correlator into a tiny client-only module; request mic once with echo cancellation/noise suppression/AGC *requested off* (verify actual settings; hints can be ignored); run 20+ brief trials, compute within phone, show closed-loop distributions and ambiguous-peak warnings. Store no raw media; use opt-in aggregate export if desired. Compare PCM pipeline snapshots as separately observed contextual data with **no implied shared clock**.

**Phase 2 — camera-only optical** (if duplex fails, likely valuable regardless). CatPlay native dashboard emits an explicit safe, non-distracting, parked-only patterned flash on the **head-unit** display; Safari camera points at HU screen. Time-align camera observations with a request/ack trigger, including measured request RTT bounds rather than inferring a zero-latency network. Distinguish trigger→appearance responsiveness from display transport latency. Camera work is transient, permission-gated and all frame processing local.

**Phase 3 — A/V synchronisation.** Reuse native HU output markers and one iPhone's simultaneous camera+mic (if iOS permits) or record on the same iPhone and analyse a file chosen by the user later. Calibrate camera-vs-mic delay with a local clapper, use paired repeated markers to estimate relative A/V offset. Report visible and audible route state changes; do not run calibration while driving.

**Only later** consider deeper C2A/CarPlay protocol timestamp instrumentation and controlled audio stimulus generation. If a feature would inject or record microphone/audio at firmware level, demand a separate reviewed permission/safety plan first.

## 6. Falsification and acceptance tests (source-only design; not yet run)

1. **Origin/security:** raw `http://<dongle-ip>` lacks `getUserMedia`; trusted HTTPS succeeds after a browser permission prompt. No silent fallback to remote uploading.
2. **User gesture:** no automatic playback/capture before explicit tap; cancel and deny leave no active tracks/contexts.
3. **Output before mic:** confirm audible test tone actually comes from car speakers, not handset/receiver.
4. **Output after mic:** verify CarPlay output route remains car-bound; if it changes, stop and classify acoustic approach *not viable on this configuration*.
5. **Mic input identity:** check whether the input is built-in iPhone mic vs car mic; absence of trustworthy identity is `unknown`, not assumed iPhone mic.
6. **Route hygiene:** close AudioContext/stop MediaStream tracks on success, error, tab hide, page exit; native radio/voice call state preserved.
7. **Capture constraints:** test whether `echoCancellation:false`, `noiseSuppression:false`, `autoGainControl:false` were honored; warn if DSP remains active.
8. **Synthetic latency:** offline convolution of known MLS with known 20/50/200 ms delays returns the expected peak within *one sample* without hardware; ambiguity and clipping tests must fail closed.
9. **Physical loopback repeatability:** 20+ trials at fixed location; present full distribution and invalid trials, not only a mean; compare two sessions with stable routing.
10. **Geometry:** move sensor by a measured ~1 m; the acoustic path adds approximately 2.9 ms if all else is fixed; if no change, investigate route/multipath/peak selection.
11. **Delay calibration:** phone-local speaker/mic baseline repeated before/after; no baseline subtraction if routes/categories differ from CarPlay.
12. **Browser version:** feature-detect `outputLatency` and record whether it is finite; do not use it for downstream absolute timing.
13. **Flash target:** screen flash must appear on the physical HU, not merely in Safari's iPhone viewport; camera rejects a source phone-screen flash as HU evidence.
14. **Camera timing:** measure actual Safari FPS, frame drops, exposure and calibration offset; test 30 vs 60 fps and mark high-frequency claims unsupported.
15. **A/V calibrator:** local clapper sound/flash agrees after capture-specific offset within a pre-declared CI; don't import native app offsets untested.
16. **Clock drift:** compare first/middle/last trial and timestamp order; reject source timestamps from wrong sessions and inconsistent clocks.
17. **Stimulus safety:** small volume/limited short pulses, parked-car confirmation, no visible flashing while driving; stop on tab hide/interruption.
18. **Privacy:** no uploaded media, IndexedDB/localStorage raw chunks, logs containing mic/camera sample bytes, or persistent permissions beyond browser controls. Typed aggregate metrics only, optional export.
19. **Fallback:** if WebKit makes audio duplex impossible, camera-only and manual capture/import modes remain usable and are not mislabelled as CarPlay-audio full-path tests.
20. **Discrepancy:** C2A PCM queue occupancy changes without an acoustic timing change, or vice versa, are displayed as observational differences, not causal proof.

## 7. Explicitly unverified / corrected claims from the free-model report

- “One iPhone can run browser MLS through CarPlay while recording from its own mic” — **unverified** and contradicted as a safe assumption by real iOS route reports and Apple recording guidance. Treat as a falsifiable first gate, not implemented feasibility.
- “`AudioContext.outputLatency` is unavailable on Safari” — **incorrect for modern Safari**: MDN compatibility data reports support from **Safari 18.4** (WebKit bug 285826 resolved in January 2025). Support ≠ reliable complete CarPlay output measurement.
- “Camera rolling-shutter yields sub-ms timing on iPhone Safari” — research demonstrated synchronization of calibrated cameras, **not** a single phone's web camera and head-unit pipeline. No transferable absolute accuracy established.
- “100 ms Safari browser loopback,” “188 ms iPhone loopback,” “±1–2 ms accuracy,” “1–3 s wireless CarPlay” — **not to be treated as CatPlay performance estimates**. Reported numbers are from other systems, anecdotal workflows, or unverified marketing; no V851SE audio-device trial exists.
- “Head-unit can render a timestamped test marker by flashing Safari UI” — **false without an explicit rendering path** into CarPlay/native dashboard. Phone Safari is not automatically mirrored to the HU.
- “Absolute one-way measurement categorically impossible with one iPhone” — too strong: a *calibrated model-based estimate* can be produced, but input/output/speaker calibration or independently clocked hardware is required to attribute one-way components confidently. Default output should be **closed-loop total/relative difference**, not one-way.
- The paper citation and MIT repo are directly corroborated; some third-party product URLs and fine-grained accuracy figures in the unreviewed agent bibliography were **not independently confirmed** and are omitted rather than presented as evidence.

**Verdict:** useful, established signal-processing prior art; **no confirmed CarPlay single-iPhone web measurement yet**. A tiny parked-car routing test is the highest-information next step. The outcome—not another speculative UI panel—should decide whether to pursue acoustic, camera-only, or offline capture.
