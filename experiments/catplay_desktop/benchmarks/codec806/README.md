# Synthetic video codec experiments (#806)

These host-only experiments reproduce the observations in Orch issue #806. They generate their inputs locally; no sample video, vendor data, phone, dongle, or hardware codec is used.

## Run

Requirements: Python 3.10+, Pillow, FFmpeg and ffprobe built with `libx264`, `libx265`, `ssim`, and the `testsrc2` source. Use a fresh output directory for each run:

```sh
python3 -m pip install Pillow
python3 experiments/catplay_desktop/benchmarks/codec806/quality.py --out /tmp/codec806-quality
python3 experiments/catplay_desktop/benchmarks/codec806/recovery.py --out /tmp/codec806-recovery
```

`quality.py` draws 90 800x480 dashboard frames (map, route, text panels, moving marker, progress indicator) using Pillow and DejaVu Sans, converts that RGB sequence once to a shared `yuv420p` source, then runs AVC/HEVC at QP 22/26/30 with `veryfast` and `medium`, closed GOP 30 and all-IDR variants. Output basenames include codec, preset, QP and GOP. `ffmpeg -n` plus preflight path checks prevent accidental replacement. It verifies output existence, codec, 90 decoded frames, and the expected count of IDR NAL units; it records key-frame count and file size and requires a finite SSIM result against the common source. Process elapsed time includes FFmpeg process work; it is neither CPU time nor end-to-end latency.

`recovery.py` uses FFmpeg `testsrc2` at 320x240/30 fps for 90 frames. It encodes AVC IDR and intra-refresh, and HEVC CRA/IDR variants; asserts the codec, IDR count, 90 access units, and CRA/RASL presence for configurations that should contain them; checks ffprobe packet offsets cover every stream byte; removes AU 15/45; joins at AU 15/30/45/60 with cached parameter sets; and compares decoded frame MD5s against the uninterrupted stream. It also records whole-stream and CRA-associated RASL suppression variants for HEVC. A result counts as recovered only when decoded frames contain an exact contiguous suffix ending at original display frame 89. FFmpeg may return success on damaged input even when that criterion fails, so exit status alone is not considered recovery. Both scripts include captured FFmpeg stderr when a command fails; `recovery-results.json` records the FFmpeg version.

The RASL filtering code is a bitstream experiment, not a receiver implementation. Selective filtering is associated with the preceding CRA access unit in decode order; it does not establish real phone timestamp behavior or Media Foundation Transform behavior. Use generated reports as measurements for the exact FFmpeg build and input reported there.

## Recorded observations

The table below records results supplied in issue comments and the follow-up measurements reported with the request for this repository artifact. **These are historical measurements, not results from the current checkout's execution.** Re-run the scripts above for local results. Counts/bytes depend on FFmpeg, encoder build and muxing; scripts use elementary streams for codec byte counts.

### Dashboard quality sweep, FFmpeg 7.1.5

800x480, 90 frames, 30 fps, common `yuv420p`, closed GOP 30, zerolatency, one encoding frame thread. Bytes / SSIM:

| Preset | Codec | QP 22 | QP 26 | QP 30 |
| --- | --- | ---: | ---: | ---: |
| veryfast | AVC | 135,448 / .997394 | 101,307 / .995085 | 79,516 / .991587 |
| veryfast | HEVC | 130,938 / .997023 | 99,661 / .994968 | 76,289 / .991751 |
| medium | AVC | 130,832 / .997587 | 101,156 / .995756 | 77,468 / .992161 |
| medium | HEVC | 129,204 / .997046 | 98,864 / .994980 | 75,248 / .991789 |

Reported process elapsed ranges: veryfast AVC .153–.171 s, HEVC .800–.924 s; medium AVC .279–.318 s, HEVC .892–1.024 s. These are host process timings, not CPU-time or real-time latency measurements. At the supplied matched-quality points, the faster-than-default presets are approximately parity or slightly smaller for HEVC. This differs from the earlier ultrafast result and should not be generalized beyond this synthetic fixture and encoder build.

Issue comment #1916 recorded an earlier ultrafast sweep at QP22/26/30/34. At approximately matched SSIM, HEVC used 58.5% more bytes than AVC for periodic IDR (230,417 B at .994220 vs 145,418 B at .994061) and 45.8% more at the next point (166,627 B at .989865 vs 114,287 B at .990011). All-IDR streams cost about 14x periodic GOP bytes for the fixture. That result was explicitly limited to ultrafast software encoders and this synthetic workload. SSIM does not establish text legibility or visual acceptance.

### Loss, reconnect and CRA notes

Issue comment #1876 records 320x240 `testsrc2`/QP26 ultrafast streams: AVC periodic IDR 227,829 B; AVC intra-refresh 241,769 B (+6.1%); HEVC default 273,524 B; HEVC zerolatency 320,190 B (+17.1% vs default). AVC intra-refresh recovered after drops at display frames 48/78 (1.1 s media time), versus 30/60 (0.5 s) for periodic IDR. HEVC low-delay CRA recovered immediately at joins on AU30/60; arbitrary joins at AU15/45 waited for later recovery. An added low-delay open-GOP x265 run produced IDRs at AU0/30/60 and recovered identically to CRA in those tested joins, with a five-byte size difference.

Issue comment #1885 found reordered open-GOP HEVC CRA at AU29/display30 and AU59/display60, followed by RASL pictures. Dropping only the CRA-associated RASL at a join preserved the exact suffix. Unconditionally dropping all RASL lost two valid pictures in continuous playback (88/90); on a join it also lost a later valid picture (59/60). Reordered HEVC also had decreasing display-order transitions, so a receiver must keep decode-order processing distinct from presentation timestamps. These tests did not validate phone timestamps or Media Foundation handling.

Across these reports, synthetic software tests do not justify a phone codec switch. Keep the independent-frame dashboard contract until a separate receiver/cache contract is tested; periodic closed-GOP IDR is the safer controlled-encoder recovery choice. Hardware encoding, phone streams, actual network loss distributions, user-visible image quality, and end-to-end latency remain unmeasured.
