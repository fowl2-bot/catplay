# Offline D3D11 composition experiment (#807)

Run in a native x64 MSVC developer command prompt:
```
cl /nologo /EHsc /O2 /std:c++17 nv12_composition.cpp d3d11.lib dxgi.lib
nv12_composition.exe
```

Two independent 1280x720 synthetic NV12 textures on one hardware device are
scaled and mixed into a 1920x1080 destination using VideoProcessorBlt. Each
timed operation waits for GPU completion with a bounded event query. No CPU
readback or allocation occurs in the measured loop; one readback afterwards
checks both halves. Source upload and warm-up are outside the timing. The
test stretches the input halves rather than implementing a final UI layout.

jDev (Intel HD 620), 2026-12-08, 120 iterations per format:

| Output | Completed fps | Mean ms | Max ms | Verified left/right luma or grayscale |
| --- | ---: | ---: | ---: | --- |
| BGRA | 323.2 | 3.094 | 4.601 | 28 / 214 |
| NV12 | 802.4 | 1.246 | 2.808 | 40 / 200 |

Driver reported eight input streams and stream states. These timings are
serialized submit-to-completion wall time, not isolated GPU engine timestamps.
The sources are static synthetic textures, not actual decoder pool surfaces;
no concurrent decoder load, encoding, cross-device sharing, or real phone
sessions are measured. A CPU comparison and simultaneous decode/compose
test remain separate work. Direct NV12 output avoids an RGB round-trip and is
a promising input for a future GPU encoder.

This executable is standalone and has no production integration or runtime
dependency.

## Shared-device decode, compose and hardware encode (#812)

Native Windows tests (in an MSVC developer prompt):

```
cargo test --release --locked --manifest-path experiments/catplay_desktop/Cargo.toml --features desktop --lib shared_device_dual_decode_compose -- --ignored --nocapture
cargo test --release --locked --manifest-path experiments/catplay_desktop/Cargo.toml --features desktop --lib shared_device_decode_compose_encode -- --ignored --nocapture
```

jDev Intel HD 620, Windows 10, 2026-12-08: shared-device dual H264 decoding
and NV12 composition completed 120/120 pairs at 513.1 fps (mean dual decode
0.772 ms, mean compose 1.165 ms, max pair 36.998 ms). Native hardware encoder
run at 4eb5f4a completed 60/60 pairs at 96.3 fps, mean submit-to-output
pipeline latency 10.359 ms, p95 12.103 ms, max 38.573 ms, 56,117 encoded
bytes. Encoder initially announced a format change; negotiate the new output
media type and wait for another HaveOutput event before reading output.
See Microsoft asynchronous MFT documentation.

The timed path uses retained GPU decoder samples and distinct NV12 output
textures; no CPU pixel readback until final compositor validation. The
encoder produces compressed output with matching timestamps. A subsequent
run at efaea200 completed 60/60 pairs at 101.4 fps (mean 9.845 ms, p95
9.725 ms, max 44.227 ms), then independently re-decoded all 60 output
frames with OpenH264 and verified distinct left/right image halves at
1080p. Visual verification occurs outside timing. The test retains up to
60 textures (~187 MB), not a production surface pool. Input is simple
synthetic content, and timestamps are reassigned to a 60 fps output timeline.
Reported latency includes event polling and allocation but excludes source
encoding and waiting for the next encoder input credit. No real-time pacing,
physical phone traffic, or simultaneous audio workload is included. Do not
interpret the measured throughput as guaranteed sustained real-world 60 fps.
