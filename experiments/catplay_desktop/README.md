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

## Linux audio session integration (ISSUE-478)

Elevated receiver processes (needed for radio access) may not reach the desktop
user's PipeWire/ALSA session. `catplay-desktop` supports safe desktop-user
audio output separation and explicit backend selection:

- `CATPLAY_AUDIO_BACKEND=auto|cpal|pulse|session` (default `auto`).
  - `pulse`: native PulseAudio simple API backend (`libpulse-simple`, dlopen,
    no compile-time libpulse-dev dependency). Compatible with PipeWire-Pulse;
    this is a maintained Linux audio API, not ALSA routing and not a pw-play
    subprocess. When not elevated, it plays in-process via libpulse-simple.
    When elevated, it uses a desktop-user session helper for session access.
  - `session`: session helper with auto API selection (prefers pulse, falls
    back to CPAL in helper before readiness is signaled).
  - `cpal`: in-process CPAL.
  - `auto`: elevated + safe target -> session helper (pulse preferred, CPAL
    fallback before readiness); otherwise in-process CPAL.
- Session target discovery uses only non-secret metadata: `CATPLAY_DESKTOP_UID`,
  `SUDO_UID`, `PKEXEC_UID`, and `CATPLAY_XDG_RUNTIME_DIR` or `/run/user/<uid>`.
  The runtime dir must exist and be owned by the target uid, which must have
  an actual non-root passwd account. Session separation requires Linux 5.11+
  for atomic close-on-exec marking and an elevated parent. Supplementary
  groups are cleared; the helper uses the user's session socket, not direct
  device-group access. A startup error or missing readiness marker after two
  seconds aborts the helper; auto mode then falls back to in-process CPAL.
- The helper process receives only minimal env (`XDG_RUNTIME_DIR`, optional
  PipeWire/Pulse socket paths inside runtime dir, `PATH`, `LANG`) and raw i16
  PCM over stdin. No radio/socket/auth/session secrets are forwarded.
- PipeWire ALSA plugin can be a diagnostic, not a global workaround. Any
  `pw-play`/subprocess approach, if ever used, must be clearly labeled interim,
  not native API; the default implementation here uses native libpulse-simple.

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
  microphone. Callback buffers preallocated, stream ID and immutable ownership
  epoch checked by the adapter; epoch-tagged reads are validated under the same
  lock that consumes the ring, so a revoke/reacquire cannot leak replacement
  PCM. Teardown (kill/reap helper + join pump) runs on a background reaper
  with an explicit deadline, never on the render thread.
- Native UI keeps one pending decoded frame and one displayed frame; checks
  generation before submission. Submission and ownership change are not
  atomic; strict GPU fencing is still needed for production. OpenH264 internal
  allocation/security behavior is not sandboxed. No untrusted live input.

## Desktop projection controls (#470)

When the focused window displays a current projection and the F1 settings
overlay is closed, the desktop receiver advertises its existing single-touch
HID plus separate knob and media HID descriptors. Keyboard bindings emit
discrete press/neutral pulses, not held keys or text.

| Key | Projection action |
| --- | --- |
| Arrows | Knob X/Y direction |
| Enter | Knob select |
| Home / Backspace | Home / Back |
| PageUp / PageDown | Rotary +1 / -1 |
| Space or F8 | Play/pause |
| F7 / F9 | Previous / next track |

Set `CATPLAY_DESKTOP_KEYMAP` before launch to replace the whole keyboard
map, e.g. `A=rotate-left,D=rotate-right,Enter=select,F8=play-pause`. An empty
value disables keyboard bindings. Keys are case-sensitive; F1 and Escape
are reserved. Invalid or duplicate mappings fail startup rather than silently
falling back. Other action names: `left,right,up,down,home,back,play,pause,next,previous`.

Windows additionally accepts focused-window media virtual keys and
WM_APPCOMMAND for play/pause/next/previous (including separate play/pause
commands), and translates WM_MOUSEWHEEL deltas into rotary steps. System
volume, mute, stop, background media hooks and arbitrary HID/rotary devices
are not captured. The minifb 0.29 key enum has no media keys and its Windows
wheel API exposes only a scaled last delta, so these use the existing
window-procedure subclass rather than global hooks. Native input is discarded
on focus loss, overlay transitions and projection generation changes. Hardware
delivery and iPhone interpretation of the extra descriptors/pulses still need
a Windows/iPhone bench test; software dispatch is best-effort, not an ACK.

## Evidence (2026-11-28)
- jDev WSL: software-video tests 6/6.
- jDev native Windows x64 MSVC: desktop tests 6/6; headless decoded 30/30;
  --window-smoke submitted 81 frames in three seconds, exit 0.
- DawnHA Linux: receiver adapter tests cover actual CatPlay callbacks and ring.
- No audible playback verification, real phone, hardware decoder, sustained
  load or latency acceptance. No native Windows build of receiver protocol
  dependency graph yet. See ISSUE-338 and its portability follow-ups.

## Settings and display negotiation

Desktop settings are persisted separately from secrets as JSON (default:
`$XDG_CONFIG_HOME/catplay/desktop-settings.json` or `~/.config/catplay/desktop-settings.json`).
The synthetic desktop binary accepts `--config <path>` and `--print-settings`.

The in-window settings panel (F1, arrows/Enter) exposes all settings, scrolls
to keep the selected field visible on small screens, and separates requested
values from the active session and actual audio state.

- Resolution/FPS/aspect: the explicit 16:9, 16:10 and 4:3 ratios derive a
  bounded, exact-ratio raster from the requested width. Auto and Native
  preserve the selected raster; the advertised maximum FPS is not measured
  playback FPS. Reconnect to apply changes; disconnection alone is not an
  acknowledgement.
- Window mode/size: Windows uses Win32 monitor/client sizing; Linux X11 uses
  EWMH fullscreen requests and waits for acknowledgement before restoring the
  window size. Window managers without EWMH fullscreen support report an
  error. Settings use the existing native handle, keeping touch hooks and
  display inhibition intact. Resize manually or select a preset; custom
  dimensions can be supplied in JSON.
- Audio: Auto preserves the existing backend policy/environment override;
  CPAL (JSON `system-default`) uses the default or selected named output,
  without silently falling back to a different named device. Disabled stops
  playback. Linux additionally offers Pulse/PipeWire-Pulse and the desktop
  session helper; those backends follow the desktop's default output. The
  device list is refreshed off the UI thread when opening the panel. Volume
  updates live without reopening the output.
- Auto reconnect: both live launchers gate proactive Bluetooth paging and
  Bonjour invitations using the existing invite-blocked path. Turning it off
  does not revoke an established session or stop passive listening. Explicit
  Request reconnect restarts the receiver and allows invitations for up to 60
  seconds or until receiving; it never overrides pairing consent.
- Microphone: Enter on the microphone row explicitly grants or revokes capture
  for this process; permission is never saved. A build without capture support
  reports unavailable. Disable immediately revokes the lease; reconnect to
  update advertised input formats. The row distinguishes enabled/idle,
  negotiated, capturing and failed/revoked gate state.
- Trace: toggle periodic categorical presentation counters, not sensitive
  payloads or essential errors. Save persists settings separately from secrets.

minifb has no native screen-reader integration. The panel logic and renderer
are tested without native window or audio dependencies. Native window
behaviour, named-device routing and reconnection must still be exercised on
real Windows and Linux desktops; compilation alone does not establish those
behaviours.

Resolution negotiation updates the actual advertised CarPlay display info and
HID touch mapping in `catplay_desktop_receiver`. Window resizing alone is not
sufficient. When a display negotiation change happens during an active session,
the receiver marks explicit reconnect required and keeps the active display
stable until reconnect/close.

### Windows Media Foundation decoder (experimental)

On Windows, the live presenter tries the inbox Media Foundation H.264 MFT
first; OpenH264 is the fallback if initialization fails. Set
`CATPLAY_VIDEO_DECODER=media-foundation` to require the MFT or
`CATPLAY_VIDEO_DECODER=openh264` to compare the software backend. The selected
backend is logged. Runtime decode failures use the existing keyframe recovery,
not a silent switch between decoders. Non-Windows and synthetic paths retain
OpenH264. MF input is Annex B, and output timestamps are matched to bounded
input metadata, including generation/ownership; format changes renegotiate
NV12. The first cut copies NV12 into the existing RGB presenter (BT.601
limited-range conversion); D3D11 zero-copy, colour metadata, display aperture
handling and GPU-engine verification are not part of this experimental path.
No hardware-acceleration claim is made until a native GPU bench test.

Windows tests: `cargo test --locked --features desktop --lib media_foundation::tests`.

An experimental `CATPLAY_VIDEO_DECODER=media-foundation-d3d11` mode now
requires a D3D11-aware H.264 transform and DXGI output surfaces. It creates a
hardware D3D11 device with multithread protection, then reuses an NV12 staging
texture for CPU readback. The mode fails rather than silently switching to
software output. The renderer still needs CPU RGB; this is not zero-copy.
The periodic `video_mft` line reports observed GPU surfaces, MFT buffering,
input-to-output time and readback/conversion time. Positive GPU surface counts
confirm the negotiated surface path, not independent measurement of video
engine utilization. The system-memory mode remains the default until the
D3D11 path has been validated on hardware.

The opt-in `CATPLAY_VIDEO_DECODER=media-foundation-d3d11-present` mode
keeps the Media Foundation sample leased until its NV12 texture is consumed
by the D3D11 video processor. GPU color conversion and aspect-ratio-preserving
scaling target a two-buffer DXGI flip-discard swap chain on the existing HWND.
A frame-latency waitable object gates submissions (maximum latency one);
unchanged video is not resubmitted. Timestamp deadlines and ownership
validation are retained. Minifb only pumps input/window events in this mode.
The settings panel is uploaded as a premultiplied BGRA UI-only bitmap and
blended over GPU video via Direct2D on the same DXGI backbuffer. No video
readback is required; the background is dimmed to match the software overlay.
The `video_gpu_present` trace reports actual present calls, unavailable
presentation slots, blit submission and present-call times (not scanout).
This mode is experimental and fails explicitly if required capabilities are
missing. Use the existing `media-foundation-d3d11` or system-memory
`media-foundation` mode for comparison or rollback.

For keyboard/media/rotary troubleshooting, set `CATPLAY_DESKTOP_CONTROL_TRACE=1` before starting the receiver. It logs mapped actions, focus/geometry/overlay/generation gates, receiver rejection reasons and HID pulse bytes. `locally_accepted` means the receiver accepted the dispatch, not that the phone acknowledged or acted on it. Raw/unmapped keystrokes are not logged.


## Receiver Laboratory (F2)

F2 opens or closes the laboratory in the existing native receiver window.
Left/Right switches between Overview, Video, Audio, Capabilities, Events
and Controls. Up/Down scrolls, F1 returns to Settings, and Escape closes
the laboratory. F8 explicitly exports bounded, sanitized JSON in the
settings file's directory (no automatic export). F6 on Controls requests
a keyframe only while an owned, current screen is available; it is rate
limited and is not proof of controller acknowledgement.

Diagnostics are sampled about once per second, retaining 120 samples and
64 categorical change events. The history is not a complete protocol
trace; changes between samples may be missed. A busy/unavailable source
snapshot is unknown, not proof of disconnection. Capability counts are
from the actual outgoing /info response, not inferred controller support.
Advertised, requested and confirmed active geometry remain separate.
The microphone row reports permission and recorder lease, not audible
capture. The lab replaces video presentation while open: decode FPS
remains useful but projected FPS is not a live playback benchmark in
this mode. Closing the panel restores the existing GPU or CPU path.

This is the first diagnostic slice of #556, not a complete protocol
capability inventory. Additional HID simulation, commands, profiles and
protocol-level event capture require separate validation. No device
addresses, credentials, raw packets, PCM or video samples are exported.


The capability explorer includes allowlisted feature/status flags, per-display
geometry and input type, audio format names/masks and latency rows observed at
the receiver /info hook (not a packet capture; later core modifications are
not asserted). The receiver also retains 64 actual lifecycle events with its
own monotonic clock, separately from UI sampled changes. The Controls page
accepts F3 day mode, F4 night mode, F5 limited UI on, F7 limited UI off, then
Enter to explicitly dispatch a best-effort command. Commands are generation
fenced and rate limited; no acknowledgement or active controller state is
inferred. Use only on a parked bench. Synthetic touch injection remains deferred
until its target preview and input ownership behavior can be validated.


Receiver Lab mouse controls: clickable previous/next, scrolling and close
buttons, command buttons and a separate confirmation button. The Controls
page includes a schematic normalized touch-target grid (not a phone
preview); F9 or Test tap, then Enter/Send requests a 120 ms single-touch
press/release on the current generation. Release is attempted on focus loss,
lab exit or normal shutdown, with existing receiver ownership revocation
responsible for releasing stale sessions. Use only on a parked bench;
inspect the actual phone UI before sending touch. Mode commands now report
the actual RTSP acceptance/rejection/timeout/failure, not proof the phone
changed UI state. HID test reports are still best effort, without an
application-level acknowledgment. Mouse input is polled; very short clicks
may be missed by the native backend.


The Inputs page provides explicit two-step discrete knob/directional and
media HID tests. These reuse the shared catplay_hid report encoders and
target only uniquely matching, already-advertised descriptors belonging
to the primary display. The lab never registers additional HID devices.
Without the corresponding keyboard/rotary and media support (#470),
those controls are unavailable. The single-touch test likewise refuses
to send a single-contact report to a different or multitouch descriptor.
These checks distinguish advertisement from confirmed phone behavior.
Text keyboard input and multi-contact synthesis remain separate work.

The lab has direct page tabs, mouse-wheel scrolling and wrapped diagnostic
values. Session state, protocol details and receiver events are sampled
together under one nonblocking receiver lock. If the lock is unavailable,
retained details are explicitly marked historical until the next complete
snapshot; disconnection clears the current advertisement. A known
generation change or disconnection invalidates a pending command status.
