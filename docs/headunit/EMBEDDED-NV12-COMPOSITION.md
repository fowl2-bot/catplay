# Embedded NV12 composition (#873)

The dependency-free `catplay_fb::nv12_composition` primitive copies one or two
chroma-aligned regions from linear NV12 sources into a caller-owned linear NV12
destination. It is an offline building block, not a wired-up receiver or proof
of hardware interoperability. The encoder integration remains #811; device
qualification remains firmware #852. The allocation estimator is firmware #856.

## Geometry and ownership

Use the negotiated linear format, mapped extent, actual Y and UV strides,
visible crop and UV offset. The latter may reflect a padded coded height, and
must not be inferred from the visible height. Tiled NV12, separate mappings,
NV21, scaling and conversion are out of scope. The sources and destination must
agree on color matrix, range, transfer and chroma interpretation. No write
occurs until the layout, extent, rectangles and non-overlap of both destination
regions have been validated. The caller must initialize uncovered pixels and
any coded padding that the encoder consumes. The copy leaves them untouched.

Hold decoder CAPTURE surfaces until their DPB references and every consumer
have released them. Never write into a decoder reference surface. Acquire an
encoder OUTPUT slot that is no longer in use by the device; retain all mappings
for the copy and submit only after successful composition. When accessing a
DMA-BUF from the CPU, surround source reads and destination writes with the
appropriate DMA_BUF_IOCTL_SYNC START/END operations and separately establish
device completion/ownership. Distinct slice mappings must not alias the same
underlying allocation. The safe Rust function does not acquire fences, map
buffers, manage DMA ownership or negotiate video formats.

## Expected traffic

For two negotiated 400x480 linear NV12 sources placed side by side in an
800x480 destination, all visible pixels are copied once, with no third frame
allocated by the primitive:

- 576,000 bytes read and 576,000 bytes written per composed frame.
- 34.56 MB/s (32.96 MiB/s) of logical copy traffic at 30 fps.
- 69.12 MB/s at 60 fps.

These are arithmetic payload counts, not DDR bandwidth or measured runtime.
Cache write allocation, device DMA, synchronization, padding initialization,
memory contention and scaling may increase actual cost. The source dimensions
must be negotiated with the phones; 400x480 acceptance is not established.
The two-codec contexts plus encoder still share one hardware scheduler.

## Qualification

```sh
rustc --edition 2024 --test c2a/catplay_fb/src/nv12_composition.rs -o /tmp/nv12-compose-tests
/tmp/nv12-compose-tests
```

Start with independently decoded colored fixtures and two mapped encoder
buffers. Compare the copied luma/chroma and final decoded H264 output against
the expected per-source markers. Measure copy-only time, DMA synchronization,
queue/dequeue latency, CPU, CMA and end-to-end cadence separately. Only use an
approved device lease and independently correct decoder and encoder paths.
If the phone stream geometry differs, qualify cropping/scaling separately;
do not silently reinterpret or convert the negotiated format.

### Host benchmark (#877)

Build the standalone benchmark with `rustc --edition 2024 -C opt-level=3 c2a/catplay_fb/benchmarks/nv12_compose.rs -o /tmp/nv12-compose-bench`, then run `/tmp/nv12-compose-bench 300`.
Two precomputed colored fixture pairs alternate after 32 warmup iterations. Independent pixel-coordinate references verify both phases before timing and the final phase afterwards, including padding and plane gaps. Timing uses nearest-rank percentiles in nanoseconds and emits JSON lines. Inputs, output, reference frames and timing vector are allocated before timing.

DawnHA native host, 300 iterations (Orch op-6892-yfdrct):

| Case | p50 | p95 | p99 | max |
|---|---:|---:|---:|---:|
| Packed | 30.522 us | 32.816 us | 35.327 us | 52.435 us |
| Padded | 31.480 us | 32.211 us | 34.120 us | 34.759 us |

These warm-cache heap-backed timings do not measure dongle performance, DMA synchronization, cold-cache behavior, CPU occupancy under codec load, or actual DRAM bandwidth. Qualify on a leased target separately. Benchmark fixture allocations are test-only.

### V851SE cross-build (#879)

Built the exact benchmark from CatPlay main e2d4450fe8ad22fc5a5245ab5aff91c7bdbfaa99 with Rust 1.100.0 (0ef1bc386059596dada8fb65b50425aab2ea637a), Zig 0.14.1 and a private ARM target sysroot. The official 2026-11-12 rust-std-1.100.0-armv7-unknown-linux-musleabihf.tar.xz matched SHA256 43b67e7d2d43f5097eb853b97718d1eae8836b66b1403ba95346093bc857f40b. No shared toolchain was modified.

The private sysroot contains the extracted target rustlib directory and a symlink to the native x86_64 rustlib directory. The linker wrapper invokes Zig cc with -target arm-linux-musleabihf -mcpu=cortex_a7 and forwards all arguments. On DawnHA, from the checkout root:

```sh
b=/data/workspace/nv12-bench-879
native=/data/workspace/v851se-runtime-tooling/rustup/toolchains/stable-x86_64-unknown-linux-gnu
"$native/bin/rustc" --sysroot "$b/sysroot" \
  --target armv7-unknown-linux-musleabihf --edition 2024 \
  -C opt-level=3 -C target-cpu=cortex-a7 -C target-feature=+crt-static \
  -C link-self-contained=no -C panic=abort -C strip=symbols \
  -C linker="$b/arm-cc" c2a/catplay_fb/benchmarks/nv12_compose.rs \
  -o "$b/nv12-compose-armv7-stripped"
```

The retained stripped binary is 367512 bytes, SHA256 dc29eb8b16ab34e093d56b67784ef2ba01741dcc1d39268f021728164dfaee3f. The unstripped binary is 5796528 bytes, SHA256 267fa06896a1693627f63142d3c7ded26b6ee73f8e096b893c27c073740cc019. Build evidence: Orch op-6919-1hg5ap and op-6925-a9cjzm.

Readelf confirms ELF32 little-endian ARM EABI5 hard-float, Cortex-A7 ARMv7, Thumb2, VFPv4 and NEON, with no PT_INTERP or dynamic section. The stripped image requests a 16 MiB GNU_STACK extent; that is not measured resident memory. The alternate musl build is not proof of equivalence to the production Yocto toolchain. No target execution, device transfer, boot or persistent device change was performed.

For a future approved, leased RAM-only target run, verify the retained binary hash, target ABI and available memory, then run the executable with 300 iterations and capture both JSON records and peak RSS. Coordinate with firmware #835 before acquiring the physical device. This qualifies CPU heap-buffer copy only, not DMA/codec concurrency.

### ARM execution smoke test (#887)

The exact stripped Cortex-A7 executable from #879 passed QEMU user-mode
execution with both 1 and 300 iterations. The expected fixture and padding
checks passed in both packed and padded cases (four verified=true records,
exit status 0). Evidence: Orch op-6992-k5eevq.

QEMU 10.0.13 (Debian 1:10.0.13+ds-0+deb13u1) came from the signed Debian
trixie package repository using private APT lists/cache. The downloaded
qemu-user amd64 package matched the signed package metadata SHA256
ca6ede739327a20ae5a3498230c8a3a9a072c586e131bc6bcc1201eb1725e336.
Only usr/bin/qemu-arm was extracted into scratch, not installed.
The existing APT cleanup hook emitted a permission-denied warning; no
system archive cleanup succeeded.

```sh
b=/data/workspace/nv12-bench-879
q="$b/qemu-smoke/extract/usr/bin/qemu-arm"
"$q" -cpu cortex-a7 "$b/nv12-compose-armv7-stripped" 1
"$q" -cpu cortex-a7 "$b/nv12-compose-armv7-stripped" 300
```

Emulated timing is deliberately not reported as hardware performance.
This establishes a functional 32-bit ARM execution smoke test only:
no device access, physical DMA mapping, actual Cortex-A7 timing, kernel
compatibility or codec concurrency is established by QEMU.
