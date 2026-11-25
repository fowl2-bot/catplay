# Reviewed native dashboard integration handoff

ISSUE-197 was approved at a2ec080946b2cccb34265729bba2f9a481033df0.
ISSUE-234 records this follow-up. No shared branch writes or live actions.

## Exact source pins

- Common base / runtime: 490b7a9ebc4ba6cf2bd4a2a8fb9935130ef7a960
- Reviewed native: a2ec080946b2cccb34265729bba2f9a481033df0
- Web/status: 84f95b5f420977eb6276ae17634cbf078037ccc2
- AirPlay: 526b15707b9fb9c42fbf2e654ac1b8953cfafc62

Read-only git merge-base, diff --name-only and three-argument merge-tree
comparisons against the local published bare repository:
native vs web overlaps only car_manager.rs (no textual conflict marker);
native vs AirPlay overlaps car_manager.rs and overlay_manager.rs (four
textual conflict blocks in the latter). This does not establish a clean
three-way combined build or behavioral compatibility.

## Integration requirements

Integration owner should merge exact reviewed commits into its isolated
integration checkout, preserve the web new_with_status constructor and
publish_status observations, and resolve OverlayManager around one
screen authority and one native encoder ticket policy. Preserve AirPlay
authority, revocation, restoration acknowledgment and projection priority.
Never combine native and mirror frame submission paths independently.
On every owner change invalidate native capture, pairing token and cache;
drain the actual blocking worker. Evaluate current authority and pairing
request before presenting, and preserve phone HID forwarding. Do not
restore legacy arbitrary-input pairing consent in native opt-in mode.
CarManager passes modes.has_screen() to the combined reconciliation and
HID paths. An actual display ACK remains unavailable.

## Status reuse

Use typed in-process observations from status.rs, not another JSON polling
loop. Preserve StatusPublisher / CarStatusSession and StatusReader::read
freshness. Map fresh phone link observations to explicit phone states;
unsupported or unknown link values must remain unknown. Map projection
from the actual phone display stream, not offered/negotiated as active.
Keep the separate pairing-agent readiness field: it does not mean
Bluetooth radio/link connected. Only expose Wi-Fi readiness from a fresh
authoritative observation, not from the existence of CarPlay. Vehicle
data remains unknown. Do not display phone identifiers or error payloads.
Keep native view redraw coalescing; no new probe or file publisher.
Status producer currently resides on the separate web branch.

## Acceptance

After integration rerun native dashboard suite, BlueZ identity tests,
AirPlay ownership/revocation tests and status/diagnostic tests. Include
combined fake-peer scenarios: native render in flight during mirror
reservation; car or phone owner revokes mirror; pending pairing is
replaced during render; no stale input after ownership restoration.
Test default (native disabled), native enabled, and mirror admission
without verified stationary authority. Keep unsupported configurations
fail-closed. Real i30 HID descriptors and frame timing require separate
authorized hardware evidence; no flashing or enablement in this task.

## ISSUE-236: native + reviewed web source candidate
Merged exact published web tip 84f95b5f420977eb6276ae17634cbf078037ccc2
with native documentation tip 9b0762966389cccf3b325a65d3af2e679308b738
on the native-owned branch. No textual conflicts. The native status view
now reads the shared in-process, generation-scoped phone invitation state.
Stale sessions return Unknown; Wi-Fi and vehicle telemetry remain Unknown.
The native renderer, input fences and status publisher remain intact.
Combined C2A host suite: 116 passed, zero failed, one ignored (preview export).
AirPlay not merged: its published tip remains under active development and
requires independent review before combined integration. The later audio
pipeline producer work is not included in the pinned web tip.
No firmware repin, production activation, target or hardware tests.

## ISSUE-239: reviewed audio telemetry convergence

Merged the exact independently approved ISSUE-229 commit
ce8eaefe88d21e42404a0df048c3dbccda8a55a5 from the web owner's local Git
objects into the reviewed native/web candidate
7a8cba0dad9315c9dd8f0a98da507970a6a5a26f. No textual conflict;
no changes to the web owner's branch, no later unreviewed commits imported.
Combined C2A host suite: 125 passed, zero failed, one ignored (preview export).
Targeted Node audio-pipeline tests passed. Snapshot export stays opt-in.
This source candidate does not repin the separately owned firmware route or
assets. AirPlay ISSUE-198 remains separate pending review.

## ISSUE-242: reviewed latency research and updated AirPlay integration preflight

Merged exact approved research-only web tip
8c42092731337e64ad3bd432df1ff9051be1e79d (ISSUE-232) into approved
native/web/audio tip 29b351ad23779d434df02291531e00997e41fc2e.
The web delta is only LATENCY-LAB-ONE-IPHONE-PRIOR-ART.md and its README
link. No microphone probe code or firmware changes are included.

Read-only comparison of published AirPlay tip
685446060afaebb472c524a4c114c35d74d2e9d4 against 29b351a, common base
490b7a9ebc4ba6cf2bd4a2a8fb9935130ef7a960:
three overlapping files (lib.rs, car_manager.rs, overlay_manager.rs);
five textual conflict blocks (one in car_manager, four in overlay_manager).
ISSUE-198 is not approved; this is a preflight, not a reviewed merge.

The latest AirPlay transaction adds admitted-source retention, normal
TEARDOWN drain, exclusive SETUP, delayed-result fencing and independent
restoration acknowledgment. Combined reconciliation must preserve those
transaction receivers and matching epoch checks, including uncertain
SETUP cleanup. Normal output is blocked for the entire non-normal
ownership phase, including RestoreRequired. On reservation invalidate
native capture, render policy and cache immediately, but retain and drain
the actual in-flight encoder completion without scheduling another job
or awaiting a legacy sink. Do not copy AirPlay's clear_render_queue:
that would drop observation of an already-running blocking encoder.
Preserve mirror revocation on HID activity before normal HID routing;
while normal output is forbidden, do not process local menu or pairing
confirmation. Only restore ordinary input/rendering once the authoritative
restoration gate passes and normal screen setup succeeds. A phone
keyframe request is not itself proof of restoration.

Combined regressions should exercise late normal encoder completion during
exclusive SETUP, delayed exclusive SETUP after revoke, HID-triggered
revoke without pairing approval, cleanup acknowledgment without
independent restore, and restoration while a prior native encode is
still outstanding. Recheck all exact source pins after AirPlay approval.

Documentation-only convergence; no Rust or Node code delta, no new host
test execution. Previous combined result remains 125 Rust tests and four
targeted Node tests. No target action.

## ISSUE-257: reviewed AirPlay convergence

Merged exact independently approved ISSUE-198/245 source
fb7e9fb15a5f0200e0920082e708b05afb1f86de into reviewed native/web/audio
7e595b56d620dc6e7ac55705d848ddb92d7859bf. Later AirPlay descendants
(including unreviewed audio work) are excluded.

Resolved CarManager and OverlayManager conflicts around a single display
authority. Mirror reservation invalidates the native epoch, capture and
cached frame but retains observation of the outstanding encoder. While
normal output is forbidden, reconcile drains stale completions and
discards phone frames without submitting a legacy frame or starting another
encoder. Normal SETUP completion conflicts revoke the mirror. HID and
force-keyframe commands during mirror ownership/restoration revoke and
acknowledge without acting on an unseen menu or pairing screen.
Connected phone peers prevent mirror admission; an arriving phone revokes
an existing mirror. Normal setup and rendering remain gated by the
matching exclusive teardown and independent restoration acknowledgment.
The shared web status publisher and native typed phone state are preserved.

Combined C2A host suite: 209 passed, zero failed, one ignored (preview
export). Two added OverlayManager regressions verify retained encoder
tickets through reservation/revoke/restore and HID revocation without
local consent. These are simulated ownership/ticket tests, not full
CarManager mock-peer or physical display tests. The standalone AirPlay
linked peer suite evidence (96 tests) is from its original reviewed
revision; not independently rerun here. No production mirror owner
port or listener enabled. Parking evidence, remote restoration evidence,
iOS timing interoperability and target performance remain unverified.
No firmware repin or deployment.

## ISSUE-258: independently reviewed standalone route probe

Merged approved ISSUE-240 exact 3b022874ad15cad473d4763c5889934261b2e8f6
into da84d547c9578414d906e5d1f1201b275212a81e. The delta is confined
to standalone dashboard tools, documentation and tests. No production
SPA, firmware or Rust source changed. All 18 targeted Node tests passed.
The prior 209-test runtime result was not rerun; ISSUE-257 review stays
pinned to da84d54. Real iPhone microphone/output routing remains
unverified. AirPlay ISSUE-246 audio source remains outside this merge
until independently reviewed.

## ISSUE-276: reviewed AirPlay A/V and restricted control convergence

Merged approved ISSUE-246/247 AirPlay tip
2d5185393a31ab18f34037b238530dfdc916535b into the approved dashboard
convergence fc2072b95eba11bcbfe7f43b54582c15a3522b19.
The exact disjoint source ranges were reviewed separately:
ISSUE-246 fb7e9fb..de190766 and 9437642..2d51853;
ISSUE-247 de190766..9437642. No later AirPlay descendants included.

Resolved two CarManager conflicts: connected normal phone remains an
admission blocker and revokes pending/active mirror on arrival or mode
reconciliation. Retained the combined native renderer epoch, input
fences, exclusive restoration gate and existing web status publisher.
Removed redundant peer-connect revocation introduced by the merge.
No change to default activation policy.

Combined offline C2A host suite: 222 passed, zero failed, one ignored
(preview export). Earlier 128 linked AirPlay tests and 124 linked
restricted-control tests were reviewed from owner receipts, not rerun
independently. This does not establish full CarManager loop coverage,
real source/car sample anchors, physical restoration, trusted parking
or iOS interoperability. Later web HTTP changes not incorporated by
this merge. No firmware repin, advertisement, or deployment.

## ISSUE-278: reviewed WebUI expiry and real HTTP acceptance convergence

Merged exact approved WebUI tip 86e1a3908b8f3e33d2691ff4fdf342add974f129
into approved combined A/V runtime 124fbbfd3d4beb27196ee62491b646130953c873.
No conflicts. Includes PCM expiry, hidden-tab fencing, deep-diagnostics
and phone-capability expiry, and real firmware HTTP/strict embedded
browser acceptance harnesses. All 124 dashboard Node tests and five
Python harness tests passed. Runtime Rust code unchanged; previous 222
passing C2A tests not rerun.

ISSUE-275 recorded strict embedded host browser acceptance against
approved firmware 45f33e57693406ea82a1074b7d6e33343bc57073, dashboard
3d57643 and harness 86e1a39. That evidence was not rerun or extended to
this source merge. Firmware repin and artifact validation remain with
integration owner. AirPlay full manager loop ISSUE-271 remains separate;
no hardware, endpoint staging, advertising or activation.

## ISSUE-282: reviewed CarManager transaction regressions

Merged exact approved ISSUE-271 test-only tip
11c609528a922ebe765ebf483fa9d7eae7e1bc5f into approved convergence
4c9131a45c2e012b2e60b4c42314f2414b426a1d. Resolved the sole Cargo.toml
conflict by retaining both existing offline postcard benchmark and local
catplay_tokio test dependencies. No production behavior changes.

Combined locked offline C2A host suite: 227 passed, zero failed, one
ignored (preview export). This independently reruns all five new
CarManager loopback transaction tests on the combined dashboard runtime:
normal display drain before mirror setup, revocation while draining
or negotiating, queued setup cancellation on normal phone arrival,
and explicit restoration after teardown acknowledgment. Tests drive
actual manager reconciliation and serialized transactions with synthetic
authority and loopback peers, not a physical head unit or the complete
production scheduler. Previous WebUI 124 Node and five Python tests
remain applicable (no web delta). No firmware repin or activation.
