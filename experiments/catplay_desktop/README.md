# CatPlay desktop presentation experiment (ISSUE-373)

Offline desktop sink and common frontend. No radios, network listeners,
credentials, MFi, real phone or firmware changes. Separate workspaces preserve
the firmware dependency graph. The receiver-facing implementation lives in
../catplay_desktop_receiver.

## Build
Run in this directory:
```sh
cargo test --locked
cargo test --locked --features software-video
cargo test --locked --features desktop
cargo run --locked --features desktop -- --headless
cargo run --locked --features desktop -- --window-smoke
cargo run --locked --features desktop
```
Native x64 Windows MSVC is the primary target (Rust 1.100.1, VS 2026 Build
Tools 18.12.1). If a native MSVC toolchain (jDev) is unavailable, a GNU
fallback build may be used only when explicitly labeled as a GNU fallback; it
is not MSVC/runtime validation. Linux desktop requires C++ compiler, ALSA and
X11 development packages. Default features do not require multimedia or native
UI dependencies. On small hosts set CARGO_BUILD_JOBS=2. OpenH264 builds C++
sources via Cargo. The headless command decodes 30 generated frames without
opening devices. The window smoke submits synthetic frames to a native window
for three seconds; the normal window runs for 60 seconds or until Escape.
Optional --audio opens CPAL output for a quiet generated tone; headless mode
cannot open audio/window. No input is sent to a phone.

## Bootstrap and orderly shutdown

`catplay_desktop::bootstrap` installs best-effort process signal handlers
(SIGINT/SIGTERM on Unix, console control events on Windows) that set an atomic
shutdown flag. `presentation::run_source_with_shutdown` checks that flag in the
window loop and exits cleanly: the last touch is released, audio output is
dropped, and the process exits without leaking window/audio handles or
background presentation threads. Startup errors are reported with step context
and non-zero exit.

On Windows, CTRL_C/CTRL_BREAK request shutdown and return immediately. For
CTRL_CLOSE/LOGOFF/SHUTDOWN, Windows may terminate the process after the handler
returns; the handler performs a bounded completion handshake
(`wait_for_shutdown_complete`, 5s timeout) before returning. This is
best-effort and not a guarantee of full cleanup under forced OS termination.

No live radio, device, or audio validation is performed by this bootstrap.

## Architecture and tradeoffs

OpenH264/minifb is the small software-decode lab fallback instead of requiring
a system GStreamer SDK on both test hosts. CPAL 0.16 is an explicit tested API
pin. The GStreamer/D3D11 hardware-accelerated option in ISSUE-371 is not
implemented. Dependencies require license/distribution review before shipping.

- PresentationSource is shared by the synthetic executable and the CatPlay
  receiver adapter. run_source owns native window, PTS scheduling, decoding,
  PCM output and local mouse-as-touch. No transport dependency in the frontend.
- Encoded queue bounds frame count and bytes. Reset on overflow/PTS regression
  requires new IDR and decoder generation; stale generations never admitted.
- Touch maps actual letterboxed physical coordinates to advertised HID range,
  rejects outside-origin presses, releases on loss of focus and window exit.
  Uses CatPlay's existing TouchScreenSingleReport.
- PCM tests verify bounded synthetic FIFO; the real adapter uses CatPlay's
  existing RingConsumer timeline. CPAL requires matching mono/stereo sample
  rate, supports signed i16 or conversion to f32/u16; no resampling/mixing or
  microphone. Callback buffers preallocated, stream ID checked by adapter.
- Native UI keeps one pending decoded frame and one displayed frame; checks
  generation before submission. Submission and ownership change are not
  atomic; strict GPU fencing is still needed for production. OpenH264 internal
  allocation/security behavior is not sandboxed. No untrusted live input.

## Evidence (2026-11-28)
- jDev WSL: software-video tests 6/6.
- jDev native Windows x64 MSVC: desktop tests 6/6; headless decoded 30/30;
  --window-smoke submitted 81 frames in three seconds, exit 0.
- DawnHA Linux: receiver adapter tests cover actual CatPlay callbacks and ring.
- No audible playback verification, real phone, hardware decoder, sustained
  load or latency acceptance. No native Windows build of receiver protocol
  dependency graph yet. See ISSUE-338 and its portability follow-ups.
