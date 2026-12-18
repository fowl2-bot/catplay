# V851SE V4L2 Dashboard Encoder Hardware-Gated Validation (#1042)

Offline-prep runbook for the remaining hardware-gated validation tracked by Orch issue #1042 (follow-up to #811/#1041). This document is **hardware-only** prep: it defines the procedure and evidence format. It does **not** claim validation without real on-device evidence and does **not** authorize any hardware action.

## Status / scope boundary

- Merged offline software scope (complete, #1041 / PRs #812, #814, #818, #819, #821, #822): Annex-B splitter, probe-aware Cedrus V4L2 seam, UiRenderer NAL serialization, driver-contract negotiation, lifecycle/errors/fencing, and committed offline test scaffolding.
- Remaining scope (this issue only): real Cedrus M2M encode on V851SE hardware through actual control/poll/buffer ioctls and negotiated-stride buffer allocation.
- **No production or hardware claim.** #811/#1041 remain closed as historical umbrellas; #1042 carries only this hardware-gated validation.

## Hard holds (do not violate)

- Do **not** run without an approved Orch lease for the target device/resource.
- Isolated RAM-only boot of the identified V851SE with the four-patch kernel only. **No flashing. No persistent boot changes.**
- No active phone session during validation.
- Watchdog/recovery ready before the first encode run.
- Preserve all hardware/device/firmware/transfer holds from the parent issues.
- Do not record secrets, pairing material, or unrelated device data.

## Known unresolved evidence to confirm or disprove (from #811 comment 4705)

Every run must record the exact kernel/candidate identity because these are candidate-specific:

- 320x240: capture-buffer-0 header corruption (first 31 bytes, rotating buffer 0) — confirm fixed or capture evidence.
- 800x480 RGBA: IOMMU read fault (0/90 packets) — confirm fixed or capture evidence.
- 800x480 / 1280x720 NV12: pre-PR#592 vs #835 candidate #5 decoding 90/90 — record which kernel/candidate was used.

## Preconditions (record before first run)

- Orch issue: #1042; this runbook revision (git SHA).
- Approved Orch lease id/resource and operator confirmation.
- Exact target identity (V851SE unit id / serial as allowed).
- Exact kernel identity: build/commit, patch set = four-patch kernel, boot mode = RAM-only, boot timestamp.
- Exact userspace/build identity: catplay commit SHA, build command, artifact path/hash, feature flags.
- Recovery state: watchdog armed/ready, rollback/power-cycle path confirmed.
- Baseline system state: `uname -a`, `cat /proc/cmdline`, `free`/`/proc/meminfo` (CmaFree/MemAvailable), `ls -l /dev/video*`, relevant dmesg tail (clean).

Use `scripts/v851se-v4l2-validation-capture.sh` on the target to capture the baseline/after-run system records (read-only).

## Acceptance criteria (issue #1042)

All required before closing #1042:

1. **320x240 (first gate):** 8/8 decodable frames.
2. Exactly **one IDR per input** with **no P slices**.
3. Matching SPS/PPS and **independent per-frame decode**.
4. Geometry/colour match (expected vs decoded).
5. No dmesg DMA/IOMMU errors attributable to the encode path.
6. CmaFree/MemAvailable/IRQ/latency records captured.
7. Repeated start/stop (no leak/stuck state across runs).
8. Then repeat evidence ladder for **800x480** and **1280x720** (record format/stride; RGBA vs NV12 as applicable).

A run that misses evidence fields is incomplete, not passing.

## Procedure (operator, on approved target)

### 0. Baseline capture

```sh
# On target (read-only capture)
sh scripts/v851se-v4l2-validation-capture.sh baseline /tmp/v4l2-val/baseline
```

Confirm clean dmesg (no pre-existing DMA/IOMMU errors), record CmaFree/MemAvailable.

### 1. 320x240 gate

- Configure encoder for 320x240 with the negotiated Cedrus V4L2 contract (GOP_SIZE=1, FORCE_KEY_FRAME per input as validated offline, single slice, no frame skip, driver-reported bytesperline/sizeimage).
- Encode 8 frames (distinct inputs / deterministic pattern per frame so decode independence is meaningful).
- Capture encoded Annex-B outputs (one file per frame) and decoder output hashes/frames.
- Verify:
  - 8/8 frames decode independently (fresh decoder per frame or equivalent proof).
  - Exactly one IDR per input, no P slices (NAL/type audit).
  - SPS/PPS present/consistent as expected; per-frame decode does not depend on prior frame.
  - Geometry 320x240; colour/format matches expected input.
- Capture post-run system record:

```sh
sh scripts/v851se-v4l2-validation-capture.sh after-320x240 /tmp/v4l2-val/after-320x240
```

- Check dmesg for DMA/IOMMU errors; record CmaFree/MemAvailable/IRQ/latency.

**Stop if 320x240 fails.** Do not proceed to larger modes until 320x240 evidence is understood.

### 2. Repeated start/stop (320x240)

- Run at least 3 start/encode/stop cycles.
- Confirm no leaked buffers/state, no stuck fds, no growing CMA loss beyond expected steady state, clean dmesg after each cycle.
- Capture a system record after the final cycle.

### 3. 800x480

- Record pixel format under test (RGBA and/or NV12) and the negotiated stride/bytesperline/sizeimage.
- Repeat the same evidence set as 320x240 (8/8 decodable, one IDR/input, no P, SPS/PPS, independent decode, geometry/colour, no DMA/IOMMU, Cma/Mem/IRQ/latency, start/stop).
- For RGBA path: specifically confirm no IOMMU read fault (known prior failure mode).
- Capture system record.

### 4. 1280x720

- Repeat the same evidence set.
- Record NV12 candidate identity where applicable (known pre-PR#592 vs #835 candidate #5 context).
- Capture system record.

## Evidence bundle (per run)

Store under a run directory named with date, commit, kernel identity, and mode:

```
<run>/
  meta.txt                      # commit, build, kernel/candidate, lease, operator, timestamps
  baseline/                     # v851se-v4l2-validation-capture.sh output
  320x240/
    frames/*.h264                 # per-frame Annex-B
    nal-audit.txt                 # NAL types per frame (IDR only, no P)
    decode-log.txt                # independent decode results (8/8)
    geometry-colour.txt           # geometry/colour check result
    perf.txt                      # latency/IRQ notes
    dmesg-delta.txt
  start-stop/
    cycles.txt
    dmesg-delta.txt
  800x480-<format>/
    ...
  1280x720-<format>/
    ...
  summary.md                      # pass/fail/blocked per acceptance criterion
```

Minimum fields per case in `summary.md`: case, result (pass/fail/blocked/not-run), commit, kernel/candidate identity, build artifact, steps, expected, observed, evidence paths, notes/defects.

## NAL audit (offline helper)

The Annex-B splitter/NAL parsing already exists in `c2a/catplay_fb/src/annexb.rs` and is covered by committed offline tests. On-target validation should confirm:

- each encoded frame contains the expected SPS/PPS/IDR structure for the contract (GOP_SIZE=1 / forced IDR);
- no P slices;
- SPS/PPS match across frames where expected.

If a small on-target audit binary is needed, build it from the same commit as the validation artifact (no ad-hoc patches) and record its hash.

## Reporting

- Post evidence summary to Orch issue #1042 (or the designated evidence location) with exact kernel/candidate identity and artifact hashes.
- If any acceptance criterion fails, report as failure with evidence; do not close #1042.
- Do not claim production readiness or "fixed on hardware" without the full evidence bundle.
