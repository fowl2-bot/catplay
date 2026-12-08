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
