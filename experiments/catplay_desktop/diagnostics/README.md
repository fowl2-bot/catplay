# Native decoder diagnostics

From an x64 Visual Studio developer command prompt:

```bat
cl /nologo /EHsc /std:c++17 d3d11_decode_probe.cpp /link d3d11.lib dxgi.lib dxguid.lib
d3d11_decode_probe.exe
```

This probes a hardware D3D11 device, supported H.264/HEVC profiles and simultaneous decoder allocations. It does not submit compressed samples or establish decoding throughput.

Run the opt-in synthetic dual 720p H.264 benchmark from the repository root:

```bat
cargo test --release --locked --manifest-path experiments/catplay_desktop/Cargo.toml --features desktop --lib dual_720p_d3d11_synthetic_decode -- --ignored --nocapture
```

The test pre-encodes independent synthetic streams, then times two concurrent D3D11-backed Media Foundation decoders, requiring DXGI surfaces. Delivered surface counts/rate do not establish GPU engine utilization or composition/presentation latency. No timing threshold is imposed. HEVC throughput remains unmeasured; desktop receiver currently accepts only H.264.
