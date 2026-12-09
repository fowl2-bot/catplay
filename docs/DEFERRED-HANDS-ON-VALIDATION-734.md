# Deferred hands-on validation checklist (issue #734)

This document records which CatPlay behavior is **merged to main but hardware-unverified**, the exact revisions and evidence behind that claim, and the manual procedures that remain. It is a documentation-only pass: no build, install, device, radio, audio capture, firmware, production, or hardware action was performed, and no case below is marked validated.

Main snapshot used for this pass: `f60909f8c1a8f27cb78cf7622fd8110497e3e8c3` (base of Orch workspace `ws-1462-r5wngw`, checkout `chk-1450-w8haf6`, branch `orch/ws-1462-r5wngw`). Case IDs `WB/WT/WA/WM/WV/WR` below refer to [WINDOWS-RECEIVER-BENCH-CHECKLIST.md](WINDOWS-RECEIVER-BENCH-CHECKLIST.md), which defines the evidence format and pass rule.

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

## Evidence gaps (do not infer results)

- No Windows main build/install artifact path or hash was produced or recorded in this pass; no builds were run. Every hands-on case must first record the exact main commit and artifact identity.
- No hardware, device, radio, audio-capture, firmware, production, or live CarPlay action was performed here. All cases are `not-run`.
- Flicker (DV-02) and desktop mic capture (DV-04a) reached main by batch commits, not through a merged Orch PR revision; PR #97 and PR #92 remain closed/unmerged. Their exact main commits are recorded above instead of a merged `rev`/SHA.
- DV-01 full `cargo test` is blocked by missing `dbus-1` and ALSA/X11 development libraries; DV-02a targeted receiver test is blocked by missing `alsa.pc`. Both need an environment with those headers before their automated gates can be treated as complete.
- PR #97 rev/5 approval left live flicker/latency and full feature-enabled display integration unverified; issue #475's earlier live-flicker evidence predates the current main composition.
- DV-04 has no native focus-selection or speaker-integration evidence; DV-04a has no independent approval on its PR record and no Windows/native mic runtime evidence.
- DV-03, DV-05, DV-06 and DV-07 are offline/synthetic or check-only; none establishes physical-phone, real-teardown, native-runtime, or target-hardware behavior.
- No single CI/build receipt covers the whole exact main commit as a bundle; the evidence above is per-PR and per-operation only.

## Remaining manual procedures

Do not execute until a supported Windows bench and the exact main artifact are available and authorized. For every case use the evidence format in `docs/WINDOWS-RECEIVER-BENCH-CHECKLIST.md` (`case`, `result`, `commit`, `build`, `env`, `steps`, `expected`, `observed`, `evidence`, `notes`) and never record Wi-Fi passphrases, pairing secrets, MFi material, or private keys.

1. **Artifact baseline (all entries):** record exact main SHA `f60909f8…` or the validated follow-up SHA, clean-tree/patch state, build command and artifact path/hash, Windows version/build, GPU/driver, audio endpoints, microphone device, iPhone model/iOS version, network mode, and signer/state profile (no secrets). Without this, no result is attributable.
2. **Receiver/video (DV-02, DV-02a, DV-03, DV-05):** build/install the exact main commit; connect a real CarPlay session (WV-01/WV-02); force decoder resync and screen-ownership change; confirm no black-frame flicker, correct same-epoch frame retention and immediate clear on revocation; sample categorical telemetry; run the two-phone real TEARDOWN-acknowledgement sequence; exercise selected-output epoch switches; save video/event logs with timestamps and device/OS/backend details.
3. **Microphone/audio (DV-01, DV-04, DV-04a):** enable explicit opt-in; verify negotiated Start, pause/resume, ownership loss, capture stop and call uplink quality; verify mic-denied/unavailable handling; verify output endpoint behavior and silence after stop (WA/WM cases); record audio backend, device and RTP/capture logs.
4. **Setup/log viewer (DV-01):** verify fresh defaults, explicit saved-false persistence, fail-closed unsupported builds, log search/filter behavior and viewer filter persistence across restart (WB-02, relevant WR cases).
5. **Startup fallback (DV-06):** verify real paging failure, confirmed receiver shutdown, fallback handoff, manual override cancellation and saved-identity revalidation; record supervisor logs/exit codes.
6. **Pass/fail:** a case is `pass` only with observed evidence on real hardware against the exact recorded build/commit. `not-run`, blocked, or offline-only evidence is not a pass. File defects as separate issues with commit SHA, logs and reproduction steps, and update this document only with the recorded result.
