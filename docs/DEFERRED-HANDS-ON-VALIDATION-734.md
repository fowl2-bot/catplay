# Deferred hands-on validation checklist (issue #734)

This document records which CatPlay behavior is **merged to main but hardware-unverified**, the exact revisions and evidence behind that claim, and the manual procedures that remain. It is a documentation-only pass: no build, install, device, radio, audio capture, firmware, production, or hardware action was performed, and no case below is marked validated.

Main snapshot used for the original pass: `f60909f8c1a8f27cb78cf7622fd8110497e3e8c3` (base of Orch workspace `ws-1462-r5wngw`, checkout `chk-1450-w8haf6`, branch `orch/ws-1462-r5wngw`).

Follow-up pass (this update, issue #951 follow-up to #734): main snapshot `b3398f954935b648eedd2ace9638408662e2bdfc` (Orch workspace `ws-1893-03wses`, checkout `chk-1880-9mnym2`, `git log --oneline -1` on main). Newly merged PRs were identified from `git log --oneline --merges f60909f8..b3398f95` on main and verified against Orch PR records (`orch pr view`). Case IDs `WB/WT/WA/WM/WV/WR` below refer to [WINDOWS-RECEIVER-BENCH-CHECKLIST.md](WINDOWS-RECEIVER-BENCH-CHECKLIST.md), which defines the evidence format and pass rule.

## Evidence rules

- A result is recorded only when a merged main commit, an exact PR revision, and a reported check/outcome are all available. Otherwise the gap is named, not inferred.
- "Reported" means the result is in an Orch PR description/review or a recorded Orch operation log; it is not a result reproduced by this documentation pass.
- Closed or unmerged PRs are never listed as merged. Where their content later reached main by another route, the route and exact main commits are recorded and the missing merged-PR revision is called out.
- A build/check is not an artifact. No Windows installer, portable ZIP, or other runnable artifact identity/hash exists for these entries in the available evidence.
- `not-run` is not a pass. Every hands-on case stays open until executed against an exact main build and recorded with evidence.

## Merged behavior inventory

| ID | Behavior | Orch PR revision (pinned ref) | Head / merged SHA | Main commit | Hardware state |
|---|---|---|---|---|---|
| DV-01 | Windows receiver setup defaults and log viewer (#713/#715) | PR #329 rev/2 `refs/orch/prs/329/rev/2` | `d24ba72cec635ded4902e4cce7d530275cafe0fe` / same | `d24ba72c` | unverified |
| DV-02 | Desktop receiver black-frame flicker / decoder-resync retention / ownership clearing (issue #475) | No merged PR revision; see lineage below | PR #97 rev/5 `547a7edd28f2b5bd35d308598e754f95318a3e71` (closed, unmerged) | `d252454b`, `4fff638f`, `32bec4ef`, `547a7edd`, `89a15ee7` | unverified |
| DV-02a | Receiver invalid-timestamp telemetry aggregation (issue #475) | PR #449 rev/1 `refs/orch/prs/449/rev/1` | `eb938f2275d8ad577696e395759f331ab8de41eb` / `1ad947038629c2128e303bf15cec67da59f504fd` | `1ad94703` | unverified |
| DV-03 | Replacement phone admission waits for real RTSP TEARDOWN acknowledgement (issue #833) | PR #475 rev/1 `refs/orch/prs/475/rev/1` | `829e0d319307ade196e3b32b5b3cf834d2c0a827` / `ca407d1e555ca65c751e25e21efb9a7596dd2777` | `ca407d1e` | unverified |
| DV-04 | Split microphone focus at receiver recorder leases (issue #875) | PR #471 rev/2 `refs/orch/prs/471/rev/2` | `5165987a2f292c38b65fc670647e05ba72b0949c` / `9d7b46e3c637980a53fb2d2fd2a1e07c119a6474` | `9d7b46e3` | unverified |
| DV-04a | Desktop microphone capture lifecycle (issue #464) | No merged PR revision; see lineage below | PR #92 rev/13 `0bbdb504ca3cbcea319e5153f20fdf830d52f74d` (closed, unmerged) | `a1cf893f`, `d7bbe1a9`, `c508fb58` | unverified |
| DV-05 | Screen proxy detachable across selected-output epochs (issue #888) | PR #489 rev/2 `refs/orch/prs/489/rev/2` | `b5a95c79ebeccbfff5e23d6222bc221080483fc9` / `42bf5f8398a10ce4b44f3e5df122daa103748b7c` | `42bf5f83` | unverified |
| DV-06 | Startup fallback only after actual paging failure and confirmed receiver shutdown (issue #872) | PR #497 rev/1 `refs/orch/prs/497/rev/1` | `0926bb378d376919c237a8572ccd521cc4579974` / same | `f60909f8` (current main tip) | unverified |
| DV-07 | Allocation-free NV12 composition benchmark with verified fixtures (issue #877) | PR #472 rev/1 `refs/orch/prs/472/rev/1` | `99132c2b3c29d56da43d20234fd5ac691f14cf58` / `e2d4450fe8ad22fc5a5245ab5aff91c7bdbfaa99` | `e2d4450f` | host-only evidence |
| DV-08 | Synthetic GNSS fixture and RX subscription guards (#574) | PR #528 rev/1 `refs/orch/prs/528/rev/1` | `d24968c61e16519b0c9d367eff7b495aec501f6c` / `883b84f15f288ac076e7c8c8e4fb7ddb0dbb132e` | `883b84f1` | unverified (no live GNSS) |
| DV-09 | RX GNSS feed gated to requested supported sentences (#574) | PR #544 rev/1 `refs/orch/prs/544/rev/1` | `2cd77ed6f1b81c06bbea6d33e7f8061198fc76d9` / `1267daa80075fc07bfda1c3a283773e471b87a57` | `1267daa8` | unverified (no live GNSS) |
| DV-10 | Runtime in-session view-area transitions with confirmed in-band crop (#629) | PR #498 rev/2 `refs/orch/prs/498/rev/2` | `76260440d7f621e13d9fb79c2e4d1a29dfccffff` / `a159e93a9cd5ef12ff94804880e7b0c22843ca48` | `a159e93a` | unverified |
| DV-11 | One-shot retry for iAP2 IdentificationRejected (#644) | PR #546 rev/3 `refs/orch/prs/546/rev/3` | `efecd6db8145d643babbe97571900a8eed25aa50` / `63f8e7e8e067a2dbcce6bd7a4b9588d4d6b4b2cb` | `63f8e7e8` | unverified |
| DV-12 | Staged view-area editor integrated into Settings/Lab (offline, #728) | PR #548 rev/6 `refs/orch/prs/548/rev/6` | `5129c08bddc978d908211395e41d800f3a3dca8e` / `2dc56ebb030d0644c9d8c5aee5a3b2207c42eea2` | `2dc56ebb` | unverified (UI/hardware) |
| DV-13 | Live data on idle dashboard (#733) | PR #552 rev/1 `refs/orch/prs/552/rev/1` | `30511729b48ae213baaddd332310ccc513469607` / `8b61c44dfa74a0398882bd8319069d36dcb5c089` | `8b61c44d` | unverified (UI) |
| DV-14 | Fence split capture grants on native presenter exit (#885) | PR #564 rev/1 `refs/orch/prs/564/rev/1` | `ac03de275acf4392bfe1d136d95078cdf19ae36b` / `cb8dbf972e389f137fee54246a3fb4c9275f01d8` | `cb8dbf97` | unverified |
| DV-15 | Windows receiver logs/picker DPI/text layout reflow (#627) | PR #515 rev/4 `refs/orch/prs/515/rev/4` | `915d5a9114f28aebec1c723a5f2362ceaf2db414` / `85a4afc65e4001b3b2ab3576c22274e72f34ee11` | `85a4afc6` | unverified (Windows visual) |
| DV-16 | Mocked audio output device recovery seam (#471) | PR #560 rev/1 `refs/orch/prs/560/rev/1` | `29477a8216f20c4938660c12aed55bfc910b7d54` / `b8dff2e5208a073c49d7a791813667264da29337` | `b8dff2e5` | offline seam only |
| DV-17 | Fail-closed video acceleration capability seams (#472) | PR #559 rev/1 `refs/orch/prs/559/rev/1` | `2ec5f9cf96737108b0c310941549e743ee36d5ee` / `3d8f821643ee653ba3f7ce26947e4190f726e2f3` | `3d8f8216` | offline seam only |
| DV-18 | Compressed audio passthrough feasibility gate/matrix (#781) | PR #584 rev/2 `refs/orch/prs/584/rev/2` | `9d20bbbf636bd41aa359f22f3997d3469dfa8417` / `146ddeeb3743b3b1c967a540c26657343138443b` | `146ddeeb` | offline gate only |
| DV-19 | RX RTP clock seam and synthetic baseline (#782) | PR #586 rev/1 `refs/orch/prs/586/rev/1` | `c28336af69d3f6bf2e50d6751945849c22f3f60d` / `516dd88d8abe8654d9109441806a001b3024bdde` | `516dd88d` | offline synthetic only |
| DV-20 | HEVC transmit configuration metadata / fail-closed config (#820) | PR #409 rev/4 `refs/orch/prs/409/rev/4` | `f4a0c73cfc69f5246a9dc661b06521467ca5af38` / `b3398f954935b648eedd2ace9638408662e2bdfc` | `b3398f95` | unverified (HEVC hardware) |
| DV-21 | Offline audio backend evaluation slice (#720) | PR #542 rev/1 `refs/orch/prs/542/rev/1` | `6becdfc6c79265952b996c4a38380ae7ad2b3e8c` / `724566bc3653d28f0873c2ed759ddf0f0e8cdd15` | `724566bc` | offline evaluation only |
| DV-22 | Selectable duplex route probe test/mocks (#717) | PR #594 rev/1 `refs/orch/prs/594/rev/1` | `335a5719702726aa57292838770344a97caada7a` / `8a251f002788b62cdc8d0be735a2f10336d2bfdf` | `8a251f00` | offline mock only |

Note on identifiers: PR #475 (issue #833, replacement admission) is a different record from issue #475 / PR #97 (flicker). Earlier issue comments that called "PR #97 / issue #475" unmerged refer to the flicker work, not to merged PR #475.

### DV-01 — setup defaults and log viewer

Checks actually reported at rev/2: `cargo check --locked --offline --tests` passed on Linux with synthetic pkg-config metadata (no link); a focused pure-logic harness over the exact `setup.rs`/`log_server.rs` sources passed 22 tests in both default and `desktop-mic` configurations. Full `cargo test --locked --offline` was blocked because `libdbus-sys` could not find system `dbus-1` (ALSA/X11 development libraries also absent); Windows-native interactive verification was unavailable. An independent rev/2 approval is recorded.

Outstanding hands-on: build and install the exact main commit on supported Windows; exercise fresh-setup defaults (microphone on only when `desktop-mic` is built, multitouch on), confirm an explicit saved `false` remains `false` and unsupported builds stay fail-closed; generate and filter logs by level/component/search, restart, and confirm viewer filter persistence in `windows-log-viewer.json` is independent of the producer logging preset. Record OS/build/device/audio-backend context, timestamps and logs.

### DV-02 — flicker / decoder resync / ownership clearing

Lineage: PR #97 (issue #475) is **closed and unmerged** (`refs/orch/prs/97/rev/5`, head `547a7edd28f2b5bd35d308598e754f95318a3e71`); it has no `merged_sha`. Its content is present in main through the commits `d252454b` (black-frame flicker and queue timing), `4fff638f` (presentation test compile and ownership telemetry), `32bec4ef` (pending-frame retention stall and pacing/trace guards), `547a7edd` (invalid-timestamp telemetry snapshot) and the phase-2 batch integration `89a15ee7`, all ancestors of `f60909f8`. **No Orch PR revision records this merge** — the exact main commits are the available lineage evidence.

Checks actually reported at PR #97 rev/5: op-1301-257bq7 succeeded — locked offline `catplay_desktop` 12/12 and `catplay_desktop_receiver` 11/11, including `far_future_pts_is_dropped_as_invalid_timestamp`; the independent approver explicitly left live flicker/latency and full feature-enabled display integration unverified. Earlier rev/1–rev/3 findings (presentation test compile errors, stale pending-frame retention stall, failing far-future PTS regression) were resolved by rev/4/rev/5. The PR description's 6/6 and 7/7 are earlier-revision results and are not main-tip results.

Outstanding hands-on (priority): on a supported Windows bench with the exact main artifact, connect a real CarPlay session and observe video through decoder resync and screen-ownership change. Confirm no black-frame flicker, that the last valid frame is retained only within the same ownership epoch, and that ownership revocation clears immediately. Capture categorical telemetry (ownership revocations/clears, retained frames, invalid timestamps, black submissions, overflows, keyframe requests) with timestamps, logs, device/OS/GPU/backend details and reproduction steps.

### DV-02a — invalid-timestamp telemetry aggregation

Checks actually reported: `git diff --check` passed. The targeted receiver test could not build in that environment (`alsa-sys` needs system `alsa.pc`); `cargo fmt --check` was blocked by pre-existing receiver-crate formatting differences. The independent review was source-only because a clean pull failed on workspace ownership. No hardware test was performed; the automated receiver test must be rerun where ALSA development headers exist.

### DV-03 — replacement admission after real TEARDOWN acknowledgement

Checks actually reported: op-6923-0csgbg — focused `relay_replacement_waits_for_actual_alt_screen_teardown_ack` 1 passed / 0 failed; op-6928-2es275 — full `catplay_c2a` suite 246 passed / 0 failed / 1 ignored; op-7080-dyj469 — 247 passed / 0 failed / 1 ignored (reported in the PR #489 review). The test drives a loopback synthetic head unit with a real alternate-screen RTSP SETUP/EOF/TEARDOWN sequence; no physical phone, radio, or live activation was used. The reviewer did not rerun tests.

Outstanding hands-on: with two real phones on the bench, confirm phone B is not admitted while phone A's screen teardown acknowledgement is withheld, then that B is selected only after the real acknowledgement; record RTSP/event logs and timing against the exact main commit.

### DV-04 / DV-04a — microphone focus and capture lifecycle

DV-04 checks actually reported: op-6884-yaznvn — offline real receiver lease integration test `split_microphone_focus_fences_real_recorder_leases` 1 passed / 0 failed (`MIC_REJECT reason=reconnect_or_split_focus`, prior lease revoked, `MIC_EVENT capture_gate_failed`); no native capture, radio, or device access. Review was read-only and did not run builds/tests. Native focus selection and speaker integration are separate work.

DV-04a lineage/gap: PR #92 (issue #464) is **closed and unmerged** (`refs/orch/prs/92/rev/13`, head `0bbdb504ca3cbcea319e5153f20fdf830d52f74d`, no `merged_sha`). Its frozen content reached main through batch commits `a1cf893f`, `d7bbe1a9` and `c508fb58` (ancestors of `f60909f8`); again **no merged PR revision exists** for that route. Checks actually reported at rev/13: op-1439-p99x7k succeeded — core 134 unit + 2 integration, mic 16, receiver 6 passed (plus earlier op-1108-g6t6hq 10/10 for the test-only delta). The PR record contains an author follow-up, **not an independent approval**, and earlier revisions carried unresolved lifecycle/transport findings.

Outstanding hands-on: on supported Windows with the exact main artifact and explicit opt-in, exercise negotiated Start, pause/resume, ownership loss, capture stop and call uplink quality; also mic-denied/unavailable behavior. Record device/OS/audio backend, capture and RTP logs, timestamps and reproduction evidence (WM-01–WM-03, WA-01–WA-04).

### DV-05 — screen proxy detach across output epochs

Checks actually reported: op-6996-rdn1b7 — focused `switchable_screen_discards_standby_and_cancels_old_ack` 1 passed / 0 failed; op-7080-dyj469 — 247 passed / 0 failed / 1 ignored. The rev/1 `request_changes` was explicitly withdrawn as non-blocking; the rev/2 approval was source-only and did not rerun tests.

Outstanding hands-on: on the bench, change the selected output epoch during an owned session and confirm the old frame acknowledgement is cancelled, no standby frames are queued, non-keyframes are gated until a fresh keyframe, and the owner discards the detached receiver before requesting a keyframe. Record video logs/timestamps.

### DV-06 — startup fallback handoff

Checks actually reported: 14 targeted tests (policy, control, session arbitration, paging outcome) and a locked Windows MSVC all-targets `cargo check` (op-7091-2mtp7v) passed at the exact head, which equals the current main tip `f60909f8`. This is a check, not a produced artifact. Native runtime and idle-dashboard integration remain outstanding and issue #872 remains open.

Outstanding hands-on: on the bench, induce a real paging failure, confirm receiver shutdown before fallback handoff, and verify manual override cancellation and ordered saved-identity revalidation; record supervisor logs and exit codes.

### DV-07 — NV12 composition benchmark

Checks actually reported: op-6892-yfdrct succeeded with `verified=true` for packed and padded 300-iteration runs and 1-iteration sanity runs (host heap mappings, logical read/write bytes, warm cache). The review explicitly excludes dongle, DMA, codec, cold-cache and DRAM-bandwidth claims and did not run builds. No device or presentation-quality result is implied.

Outstanding: if target-hardware throughput or visual quality is needed, it must be measured on the bench with the exact main artifact; do not substitute these host numbers.


### DV-08 — synthetic GNSS fixture and RX subscription guards

Checks actually reported (PR #528 description/review): `cargo check ... --lib --tests --offline` PASS and standalone fixture/validator tests PASS (5/5); the full crate test binary could not link due to missing native dbus/system libraries. The independent Orch review (rev/1, approve) verified scope/read-only diff and did not independently rerun checks; no hardware/device/radio/firmware actions.

Outstanding hands-on: no live GNSS source/sensor/API was added. If GNSS is wired to a real source later, validate on bench hardware with explicit opt-in and record that no precise-location payloads are logged; until then there is no live-location behavior to validate.

### DV-09 — RX GNSS feed gated to requested supported sentences

Checks actually reported (PR #544 description): PR description states mixed-NMEA per-sentence filtering and Start/Stop packet-handling tests were added and resolves request_changes review #874 on PR #530. The last recorded Orch review in the PR record is `request_changes` (rev/1, reviewer: `t3:thread:delegated-task:...:4b8030fd-47cf-4e9d-91a1-83f1870512cb`) noting two new tests assert `Ok(None)` for an empty but open `UnboundedReceiver` channel where `try_next()` returns `Err(TryRecvError::Empty)`; no independent approval review is recorded in the Orch PR record. PR #547 (merged, `fca17901e5a949432e02152ddcb00b186138b4f0` / `770ab23ad4faac8f1a7c116975c6f5d841dd8caf`, rev/2, approve) subsequently corrected those two empty-channel assertions to `try_next().is_err()`; PR #547 reported `cargo test -p catplay_carplay_rx_gadget iap2_session --lib` compilation blocked by missing system `dbus-1`/`dbus-1.pc`.

Outstanding hands-on: no real GNSS/location source or device/radio action. On a supported bench with real iPhone CarPlay session and an authorized location source, confirm only requested/supported sentences are forwarded, unrequested/invalid sentences are dropped, and Stop clears subscription; record logs without raw coordinate payloads.

### DV-10 — runtime in-session view-area transitions

Checks actually reported (PR #498 description, rev/2): `cargo test -p catplay_carplay --lib` 203 passed; `scripts/test-desktop-receiver.sh --no-run` compile; `scripts/test-desktop-receiver.sh --lib` 48 passed (author-reported). Independent rev/2 approval (diff-first) did not rerun suites. Feature is default off behind `CATPLAY_VIEW_AREAS_EXPERIMENTAL` + explicit opt-in.

Outstanding hands-on: on a supported Windows bench with exact main artifact and experimental opt-in explicitly enabled, exercise real in-session `requestViewArea` transitions; confirm only declared/adjacent indices are accepted, invalid indices are refused, drag/scroll defers apply, and active area commits only when in-band `VideoConfig` crop matches the declared rectangle. Record video/crop logs and device/OS/iOS details. No hardware/radio/firmware action was performed.

### DV-11 — one-shot retry for iAP2 IdentificationRejected

Checks actually reported: Orch rev/3 approval verified the rejection-strip/retry/one-shot/fatal-second-rejection behavior by diff-first review in a fresh detached checkout; no test/build rerun recorded in the review. (PR description body was empty in Orch record; evidence is the rev/3 review body.)

Outstanding hands-on: on bench with a real iPhone/carplay session that can produce `IdentificationRejected`, confirm one-shot retry omits rejected parameters/IDs and that a second rejection fails cleanly without loops; record iAP2 logs. No device/radio/firmware action was performed.

### DV-12 — staged view-area editor integrated into Settings/Lab

Checks actually reported (PR #548 description): `cargo test --manifest-path experiments/catplay_desktop/Cargo.toml` (215 passed) reported at head 679ae95b; rev/6 approval notes author-reported default-feature `cargo test` (223 passed) and `git diff --check` not rerun by reviewer. Reviewer noted desktop feature was not compiled in that environment (ALSA missing) and key mapping was checked against minifb 0.29.0 source but not built there. Offline/staged only; no protocol advertisement, live switching, persistence, or hardware.

Outstanding hands-on: on supported Windows desktop build, exercise Settings/Lab staged view-area editor keys/modes (rename/resize/safe-inset), confirm layout at 800x480/1024x600/1920x1080 and no status-band overlap, and confirm no live protocol/view-area switching occurs. Record build/OS/display-scale details.

### DV-13 — live data on idle dashboard

Checks actually reported (PR #552 description): `cargo test --manifest-path experiments/catplay_desktop/Cargo.toml` (214 passed), author-reported. Rev/1 approval was diff-first from fresh detached checkout; tests not rerun.

Outstanding hands-on: on supported Windows bench with exact main artifact, confirm idle dashboard shows phone link/projection/screen ownership/generation/microphone status from live observations, missing observations render as unknown, and dashboard ownership/fullscreen GPU/video path behavior is unchanged. Record screenshots/logs.

### DV-14 — split capture grants fenced on native presenter exit

Checks actually reported (PR #564): deterministic synthetic recorder coverage through the same `Backend` lifecycle seam described in PR (cancel keeps recorder running/grant valid; finish fails recorder, invalidates grant, keeps receiver bound and consent enabled). Rev/1 approval was exact-head diff-first; test suites not rerun. Reviewer noted non-blocking follow-ups: panic in run_loop/Window::new skips finish (no drop guard); no test drives `run()` through finish with a real `SplitBinding`.

Outstanding hands-on: on supported Windows/native presenter bench, confirm transient focus loss/resize/layout change does not revoke capture, while terminal presenter exit revokes split microphone focus grants and live recorder lease before cleanup; reopening requires explicit new grant. Record mic/capture logs and device/audio backend.

### DV-15 — Windows receiver logs/picker DPI/text layout reflow

Checks actually reported (PR #515): Windows cross-compilation was reported blocked by missing MinGW/MSVC tools; no native visual/hardware test. Rev/4 approval was independent diff-first (no tests/builds rerun); PR remained draft but was merged.

Outstanding hands-on (native Windows required): at 100/125/150/200% DPI and with long localized labels, confirm log-viewer search/filter/component row and bottom action buttons do not clip/overlap, minimum window sizing prevents crush, and saved-phone/profile picker is resizable/readable. Confirm native Win32 controls/tab order/accessibility/high-contrast/system theme behavior unchanged. Record Windows build/DPI/display settings/screenshots.

### DV-16 — mocked audio output device recovery seam

Checks actually reported (PR #560): deterministic unit tests reported in PR covering stale-event ignore, default-device change, device-lost/error handling, generation discard, reopen clearing, mock event draining. Rev/1 approval was diff-first; no test reruns, no hardware/WASAPI/device validation. Offline seam only; no live capture/playback wiring changed.

Outstanding hands-on: on native Windows with real audio endpoints, validate default-device change, device loss, and stream-error recovery/end-to-end reinit behavior. This seam alone does not establish hardware recovery.

### DV-17 — fail-closed video acceleration capability seams

Checks actually reported (PR #559 description): `cargo test --locked --features software-video` reported as 237 software-video library tests passing (author-reported); desktop ALSA and Windows/GPU compile limitations disclosed. Rev/1 approval diff-first; no rerun. No Windows GPU/D3D11/Media Foundation runtime validation.

Outstanding hands-on: on supported Windows GPU bench, validate explicit unsupported MF/D3D11 requests fail closed, Auto fallback behavior, and actual hardware decode/presentation only where supported. No acceleration performance/visual claim is valid without hardware evidence.

### DV-18 — compressed audio passthrough feasibility gate/matrix

Checks actually reported (PR #584 description/review): `cargo test -p catplay_carplay --lib backend_eval -- --nocapture` (13 passed, 0 failed; 207 filtered out) author-reported at rev/1; rev/2 approval notes author reported 14 passed. Rev/2 was diff-first, no rerun. Offline-only gate/doc; no runtime fast path, no live device/radio tests; PCM default preserved.

Outstanding hands-on: none for the gate itself (offline). Any future compressed passthrough runtime path requires separate implementation and live device/radio/protocol evidence; this entry does not validate passthrough.

### DV-19 — RX RTP clock seam and synthetic baseline

Checks actually reported (PR #586 description): `cargo test --locked --offline -p catplay_carplay rtp:: --lib` -> 42 passed (35 existing, 7 new). Rev/1 approval diff-first, no rerun. Offline synthetic baseline only; production signatures/output unchanged.

Outstanding hands-on: RX-side synthetic only; does not establish real head-unit/carplay RTP behavior. Real-session timing/latency/jitter/drift/stall recovery still requires bench evidence with exact main artifact.

### DV-20 — HEVC transmit configuration metadata / fail-closed config

Checks actually reported (PR #409 description): `cargo test -p catplay_carplay --lib` — 171 passed; `cargo test -p catplay_c2a headunit_video_profile --lib` — reported in PR description (full command shown in PR body). Rev/4 approval diff-first, no tests run. Reviewer confirmed unknown/missing explicit profile fails closed to AVC-only and ambiguous auto-match does not expand capabilities.

Outstanding hands-on: on supported Windows bench with a real HEVC-capable iPhone/session and exact main artifact, confirm hvcC/SPS/PPS/VPS metadata is accepted by the receiver, invalid/missing config fails closed (no empty config frame), keyframe/random-access behavior is correct, and Auto/AvcOnly head-unit profile selection behaves as configured. Record receiver/decoder logs and device/iOS/GPU details.

### DV-21 — offline audio backend evaluation slice

Checks actually reported (PR #542 description/review): `cargo test -p catplay_carplay backend_eval` (7 passed) author-reported at head `6becdfc6c79265952b996c4a38380ae7ad2b3e8c`. Rev/1 approval diff-first. Offline evaluation only; no negotiation/masks/hardware decode enabled.

Outstanding hands-on: none for this offline evaluation. Any enabled compressed backend requires hardware/protocol validation on bench.

### DV-22 — selectable duplex route probe test/mocks

Checks actually reported (PR #594 description/review): `git diff --check` and `node --test docs/dashboard/latency-route-probe.test.cjs` (25 passing) author-reported. Rev/1 approval diff-first. Offline source/mock tests only.

Outstanding hands-on: none claimed. Real iPhone/Safari/browser/device/hardware routing and CarPlay latency remain untested.

## Offline verification addendum (issue #735, main `4cbaf952`)

Issue #735 comment 4301 reports an offline Linux synthetic verification pass at exact main HEAD `4cbaf95228248e4f541ca4d7a11ea427fbfafd2c` (workspace `ws-2370-1s1ech` / checkout `chk-2343-h21fwb`, clean tree before and after, zero code edits). This addendum records that reported receipt; it did not rerun the tests. Reported results: receiver `--lib` 7 passed (including `speaker_focus_loss_and_regain_discard_overflowed_backlog_without_stale_audio`), `catplay_desktop_mic --features cpal-capture` 10 passed, and receiver `--features cpal-capture` microphone/transport 3 passed — 20 passed, 0 failed, 0 ignored. Conditional presentation tests (`experiments/catplay_desktop --features desktop --lib presentation::tests::`, 15 tests) were not run because X11 development files (`x11.pc`, `/usr/include/X11`) are absent in the offline environment. This supersedes the earlier missing-ALSA blocker for the targeted receiver/mic tests, but Windows WASAPI/MSVC verification (#464) and live hardware/audio/flicker acceptance (#734, DV-02/DV-04a) remain unproven; the 20/20 result is offline synthetic evidence only and not a hardware pass.

### Follow-up offline verification at main `b328d6b7` (issue #735)

A later offline Linux synthetic pass at exact main HEAD `b328d6b77dbaaf601891ca87a2fab77d8a7c57c8` (workspace `ws-2547-j67hpj` / checkout `chk-2518-xkg3mk`, clean tree before and after, zero source edits) reported 35 passed, 0 failed, 0 ignored at that HEAD: receiver `--lib` 7, `catplay_desktop_mic --features cpal-capture` 10, receiver `--features cpal-capture` 3, and the conditional `catplay_desktop --features desktop --lib presentation::` suite 15. The 15 presentation tests ran despite `pkg-config --modversion x11` failing and `/usr/include/X11` being absent: `x11-dl` build metadata treats missing X11 pkg-config entries as optional, and these tests are synthetic in-process without opening a native window or display. Only a private offline sysroot under `/tmp/opencode` with ALSA 1.2.8 and dbus-1 1.14.10 was used (no installs or shared-directory writes). This corrects the earlier addendum's implication that conditional presentation tests require X11 development files. It remains offline synthetic evidence only: Windows WASAPI/MSVC (#464) and live hardware/flicker/microphone/call-quality acceptance (#734) remain unproven, so #735 is not closed by this result.

### Follow-up offline verification at main `17f21cb7` (issue #735)

Issue #735 comment 4685 reports a later offline Linux synthetic pass at exact main HEAD `17f21cb74ab170c61bc2e6e5cb6f61cc05d59506` (workspace `ws-2611-18jmgn` / checkout `chk-2582-b1s6qm`, clean tree before and after, zero source edits): 35 passed, 0 failed, 0 ignored — receiver `--lib` 7, `catplay_desktop_mic --features cpal-capture` 10, receiver `--features cpal-capture` 3, and `catplay_desktop --features desktop --lib presentation::` 15. The receiver, microphone and desktop trees are byte-identical to `b328d6b7` (`git diff --quiet` succeeds); the only code delta since that receipt is the Windows receiver portability change, plus documentation. This remains offline synthetic evidence only: Windows WASAPI/MSVC (#464) and live hardware/flicker/microphone/call-quality acceptance (#734) remain unproven, so #735 is not closed by this result.

### Follow-up offline verification at main `8abab198` (issue #735)

This pass reruns the minimal offline Linux synthetic suite at exact main HEAD `8abab1981b5ae58a7f307fea74cade73b2377c11` (workspace `ws-2729-dh34t9` / checkout `chk-2697-eer2b1`, clean tree before and after, zero source edits): 50 passed, 0 failed, 0 ignored. Groups: receiver `--lib` 7; `catplay_desktop_mic --features cpal-capture` 10; receiver `--features cpal-capture` 3; `catplay_desktop --features desktop --lib presentation::` 15; and `catplay_desktop --features desktop --lib dashboard` 15. This is the first receipt at `8abab198`: the receiver and microphone trees are byte-identical to the `8135275f` receipt (`git diff --quiet` succeeds), while `catplay_desktop/src/{presentation,gpu_present,dashboard}.rs` changed via #723 (idle-dashboard repaint on live values), so the presentation and dashboard runs are the meaningful delta; the new `dashboard_data_tests::idle_surface_identity_includes_live_data_and_navigation` test from #723 passed. Environment: private offline sysroot under `/tmp/opencode/sysroot-735-8abab198` (ALSA 1.2.8, dbus-1 1.14.10; `x11.pc` absent and non-blocking), cargo/rustc 1.100.1, `CARGO_NET_OFFLINE=true`, `CARGO_BUILD_JOBS=3`, private `CARGO_TARGET_DIR`; all tests synthetic/in-process with no device opened and no live audio/display.

A Windows-target prep check was also attempted in `catplay_desktop_mic`: `cargo check --offline --features cpal-capture --target x86_64-pc-windows-msvc --lib`. It is blocked in dependency build scripts, not by project code: `ring v0.17.14` and `fdk-aac-sys v0.5.0` require an MSVC C toolchain (`cc-rs: failed to find tool "lib.exe"`), and no `clang-cl`/`lld-link`/MinGW cross tools exist on this host. This is consistent with the earlier `op-10370-79d75a` failure; no Windows compile or WASAPI/MSVC runtime evidence was produced. Windows WASAPI/MSVC verification (#464) and live hardware/flicker/microphone/call-quality acceptance (#734) remain unproven, so #735 is not closed by this result.

## Evidence gaps (do not infer results)

- No Windows main build/install artifact path or hash was produced or recorded in either pass; no builds were run. Every hands-on case must first record the exact main commit and artifact identity.
- No hardware, device, radio, audio-capture, firmware, production, or live CarPlay action was performed here. All cases remain `not-run` / unverified unless explicitly labeled host/offline-only evidence.
- Flicker (DV-02) and desktop mic capture (DV-04a) reached main by batch commits, not through a merged Orch PR revision; PR #97 and PR #92 remain closed/unmerged. Their exact main commits are recorded above instead of a merged `rev`/SHA.
- DV-01 full `cargo test` is blocked by missing `dbus-1` and ALSA/X11 development libraries; DV-02a targeted receiver test is blocked by missing `alsa.pc`. Both need an environment with those headers before their automated gates can be treated as complete.
- PR #97 rev/5 approval left live flicker/latency and full feature-enabled display integration unverified; issue #475's earlier live-flicker evidence predates the current main composition.
- DV-04 has no native focus-selection or speaker-integration evidence; DV-04a has no independent approval on its PR record and no Windows/native mic runtime evidence.
- DV-03, DV-05, DV-06 and DV-07 are offline/synthetic, check-only, or host-only; none establishes physical-phone, real-teardown, native-runtime, or target-hardware behavior.
- DV-09 (PR #544) is merged but the last recorded Orch review on rev/1 is `request_changes` (empty-channel assertion issue); PR #547 corrected the two affected assertions but reported its own dbus-1 compile block. No live GNSS/hardware evidence exists.
- DV-15 (PR #515) was merged as a draft PR; Windows cross-compilation was reported blocked by missing MinGW/MSVC tools and no native visual/DPI smoke was recorded.
- DV-10/11/12/13/14/20 add runtime/UI behavior but have no supported-Windows or real-device validation recorded. DV-16/17/18/19/21/22 are offline seams/gates/tests/evaluations only and must not be treated as hardware/runtime validation.
- No single CI/build receipt covers the whole exact main commit as a bundle; evidence is per-PR/per-review/per-reported-check only. This follow-up pass did not rerun builds or tests.

## Remaining manual procedures

Do not execute until a supported Windows bench and the exact main artifact are available and authorized. For every case use the evidence format in `docs/WINDOWS-RECEIVER-BENCH-CHECKLIST.md` (`case`, `result`, `commit`, `build`, `env`, `steps`, `expected`, `observed`, `evidence`, `notes`) and never record Wi-Fi passphrases, pairing secrets, MFi material, or private keys.

1. **Artifact baseline (all entries):** record exact main SHA (`f60909f8…` for original-pass entries or `b3398f95…` / the validated follow-up SHA for follow-up entries), clean-tree/patch state, build command and artifact path/hash, Windows version/build, GPU/driver, audio endpoints, microphone device, iPhone model/iOS version, network mode, and signer/state profile (no secrets). Without this, no result is attributable.
2. **Native Windows build/visual gate (DV-01, DV-12, DV-13, DV-15):** build the exact main commit on supported Windows (not cross-compile-only). Verify setup/log-viewer defaults/persistence (DV-01), staged view-area editor layout/keys at normal and scaled DPI (DV-12), idle-dashboard live status rendering/unknown handling (DV-13), and logs/picker DPI/text reflow at 100/125/150/200% with long labels/high-contrast (DV-15). No native Windows visual evidence exists.
3. **Live receiver/video gate (DV-02, DV-02a, DV-03, DV-05, DV-10, DV-20):** connect a real CarPlay session (WV-01/WV-02); force decoder resync and screen-ownership change; confirm no black-frame flicker, correct same-epoch frame retention and immediate clear on revocation; sample categorical telemetry; run the two-phone real TEARDOWN-acknowledgement sequence; exercise selected-output epoch switches; exercise runtime view-area transitions (experimental opt-in only) and confirm crop/adjacency/commit rules on real video; validate HEVC config/metadata/profile selection on a real HEVC-capable session. Record video/event logs with timestamps and device/OS/GPU/backend details. No live receiver evidence exists.
4. **Microphone/call gate (DV-01, DV-04, DV-04a, DV-14):** enable explicit opt-in; verify negotiated Start, pause/resume, ownership loss, capture stop and call uplink quality; verify mic-denied/unavailable handling; verify output endpoint behavior and silence after stop (WA/WM cases); confirm native presenter exit fences split capture grants/recorder lease while transient focus/layout changes do not. Record audio backend, device and RTP/capture logs. No microphone/call runtime evidence exists.
5. **Radio/wireless gate (DV-03, DV-10, DV-20 and any CarPlay session case):** perform only when authorized bench hardware/radio environment is available; record transport/radio mode, adapter/phone identity, and connection logs. No radio/wireless validation was performed in these passes.
6. **Hardware acceleration / device-specific gate (DV-17, DV-20):** validate D3D11/MF/HEVC behavior only on supported Windows GPU hardware with exact artifact; unsupported explicit requests must fail closed. No GPU/codec hardware evidence exists.
7. **Location/GNSS gate (DV-08, DV-09):** no live GNSS source is wired. If/when enabled, validate with authorized bench/location setup that only requested supported sentences are forwarded, Start/Stop subscription gating works, and no raw coordinate payloads are logged. No live GNSS evidence exists.
8. **Startup fallback (DV-06):** verify real paging failure, confirmed receiver shutdown, fallback handoff, manual override cancellation and saved-identity revalidation; record supervisor logs/exit codes.
9. **Offline-only entries (DV-07, DV-16, DV-17, DV-18, DV-19, DV-21, DV-22):** no hands-on runtime claim is made. Use these only as recorded offline evidence; any real behavior they inform requires separate bench validation.
10. **Pass/fail:** a case is `pass` only with observed evidence on real hardware against the exact recorded build/commit. `not-run`, blocked, offline-only, or synthetic evidence is not a pass. File defects as separate issues with commit SHA, logs and reproduction steps, and update this document only with the recorded result.
