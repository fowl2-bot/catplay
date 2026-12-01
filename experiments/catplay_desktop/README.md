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
Tools 18.12.1); Linux desktop requires C++ compiler, ALSA and X11 development
packages. Default features do not require multimedia or native UI dependencies.
On small hosts set CARGO_BUILD_JOBS=2. OpenH264 builds C++ sources via Cargo.
The headless command decodes 30 generated frames without opening devices.
The window smoke submits synthetic frames to a native window for three seconds;
the normal window runs for 60 seconds or until Escape. Optional --audio opens
CPAL output for a quiet generated tone; headless mode cannot open audio/window.
No input is sent to a phone.

## Display idle inhibition (ISSUE-483)

The desktop presentation loop can hold an app-owned idle/screen blanking
inhibitor while active projection is being presented. Inhibition is released on
disconnect, window close, errors, and shutdown; no persistent system settings
are changed. Linux uses a desktop-session D-Bus ScreenSaver inhibit via the
maintained `zbus` client (the inhibit cookie is tied to the session connection,
which is held by the backend until release; dropping the connection ends the
inhibition even if the daemon never replies), with bounded acquire/release
timeouts and best-effort X11 `xdg-screensaver` suspend/resume (helper processes
are killed and reaped after a bounded deadline) when a window id is available.
Windows dispatches `SetThreadExecutionState` calls to a dedicated owner thread
(the API is thread-affine) and restores the previous state on drop. Tests inject
a mock backend and, for the Linux D-Bus path, an in-process fake ScreenSaver
service over a private peer-to-peer D-Bus connection (including error replies
and unresponsive-service timeouts); no live desktop session is required.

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
