# Single-phone split screen: offline qualification (#1150)

The live proxy stays unwired. It forwards the iPhone's H.264 unmodified, so
`SplitScreenRuntime::carplay_video_size()` must not reach CarPlay SETUP yet: a
smaller viewport would just shrink the picture with nothing filling the rest.

## What the harness covers

`c2a/catplay_c2a/tests/split_screen_offline.rs` runs `[split_screen]` parsing,
`SplitScreenRuntime`, the widget text rasterizer, `compose_split_nv12` and the
CPU H.264 encoder, then decodes each picture with OpenH264 (test-only).

- 800x480 and 1920x720, each side, bottom and off. 1920x720 stands in for a wide
  head unit such as the Geely EX5; its real mode has not been measured.
- Touch replay: drag across the split, release, widget contacts, resize and
  reconfiguration mid-contact, fault fallback and recovery, passthrough.
- A source that is still full size while a split is expected is rejected and the
  destination stays unchanged.
- One CarPlay viewport plus one strip cover the display. There is no second phone.

The CarPlay picture is synthetic and the time and connection text are injected.
Only clock and connection draw anything; no widget has an action. The strip
drawing lives in the test and is not a production widget renderer.

```sh
CATPLAY_SPLIT_PREVIEW_DIR=/tmp/split cargo test -p catplay_c2a --test split_screen_offline
cargo test --release -p catplay_c2a --test split_screen_offline -- --ignored --nocapture
```

`[split_screen]` also accepts `split_mode = "left"` and an optional
`split_strip` thickness in pixels. The on-screen designer (#1164, see
`NATIVE-DASHBOARD.md`) previews these layouts; it does not drive this harness or
the live video.

## Frame cost

Host only: Intel i3-8100 at 3.60 GHz, 4 cores, release profile, 120 frames,
load average 3 to 6 from other work. Median / p95 in milliseconds.

| Display  | Mode   | Strip draw    | RGBA to NV12  | Compose       | Intra encode  |
|----------|--------|---------------|---------------|---------------|---------------|
| 800x480  | side   | 0.186 / 0.215 | 0.064 / 0.082 | 0.050 / 0.142 | 2.188 / 2.303 |
| 800x480  | bottom | 0.181 / 0.185 | 0.049 / 0.053 | 0.027 / 0.039 | 2.037 / 2.053 |
| 800x480  | off    | none          | none          | 0.030 / 0.124 | 1.944 / 2.102 |
| 1920x720 | side   | 0.700 / 0.851 | 0.240 / 0.364 | 0.482 / 0.639 | 6.385 / 6.695 |
| 1920x720 | bottom | 0.628 / 0.715 | 0.222 / 0.304 | 0.407 / 0.572 | 5.757 / 6.027 |
| 1920x720 | off    | none          | none          | 0.418 / 0.555 | 6.041 / 6.355 |

"Off" composes and encodes for comparison only; live passthrough does neither.
H.264 decode of the phone's video is not included. These numbers say nothing
about the dongle's CPU.

## Gaps before this can be wired

- **Decode:** the runtime has no H.264 decoder. `catplay_decoder` has only an
  optional OpenH264 backend with I420 output, and no crate uses it. There is no
  Cedrus decode and so no decoded NV12 surface or DMA-BUF.
- **Encode:** `catplay_intra` emits IDR frames only, which is unsuitable for a
  live video bitrate. The Cedrus V4L2 encoder is a contract with fakes.
- **Negotiation:** CarPlay SETUP does not request the viewport size.
- **Input:** head-unit touch is not routed through `SplitScreenRuntime`.
- **Widgets:** no production strip renderer, clock source, connection state feed
  or refresh schedule.
- **Acceptance:** nothing has run on a dongle or head unit. Timing, memory,
  color matrix and range, and text legibility are unverified there.
