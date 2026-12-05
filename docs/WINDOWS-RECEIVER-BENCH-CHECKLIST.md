# Windows Receiver Bench Checklist (#473)

Hardware-gated validation checklist for `catplay-windows-receiver`. This document defines offline evidence format and the manual bench procedure; it does **not** claim validation without real hardware evidence.

## Scope

- Build/bootstrap/shutdown (MSVC Windows receiver)
- Touch/input
- Audio output recovery/hotplug
- Microphone path (when available)
- Video acceleration / presentation path (where supported)

## Preconditions (record before run)

- Exact commit SHA and source (clean tree or recorded patch set).
- Build command and artifact path/hash.
- Windows version/build, GPU/driver, audio endpoint(s), touch device, microphone device (if tested).
- iPhone model/iOS version, CarPlay wireless enabled, known-good pairing state.
- Network mode: existing trusted LAN (SSID recorded, passphrase never recorded) or SoftAP/hotspot.
- Whether `CATPLAY_SIGNER=local|remote` and which state dir/profile was used (no secrets).

## Evidence capture format

For each case record:

- `case`: stable id
- `result`: `pass` / `fail` / `blocked` / `not-run`
- `commit`: exact SHA
- `build`: command + artifact identity
- `env`: hardware/software summary
- `steps`: short executed steps
- `expected`: expected outcome
- `observed`: observed outcome
- `evidence`: logs/screenshots/video references (paths or artifact ids), timestamps
- `notes`: defects/follow-up issue ids

Do not record Wi-Fi passphrases, pairing secrets, MFi material, or raw private keys.

## Build/bootstrap/shutdown

| Case | Steps | Pass criteria |
|---|---|---|
| WB-01 MSVC release build | Build `experiments/catplay_windows_receiver` with `--release --locked --features desktop-mic,catplay_carplay/vendored-native` on Windows/MSVC toolchain. | Build completes; artifact launches; version/SHA recorded. |
| WB-02 Setup/start | Launch receiver, select profile/network settings, start session. | UI shows actionable state; process starts without orphaned child process. |
| WB-03 Clean stop | Stop session from control UI. | Projection/worker stops, no hung process, no leaked audio capture, UI returns to idle/stopped state. |
| WB-04 Abnormal close | Close control window / terminate foreground path as allowed by test. | Child/worker cleaned up; no orphaned radio/network ownership; restart possible. |

## Touch/input

| Case | Steps | Pass criteria |
|---|---|---|
| WT-01 Tap | Tap primary UI targets. | Correct target activation, no duplicate click. |
| WT-02 Drag/scroll | Perform drag gesture in a scrollable CarPlay view. | Continuous motion, no stuck touch. |
| WT-03 Multitouch (if enabled) | Two-finger gesture where supported. | Accepted only when enabled/supported; no crash/hang. |
| WT-04 Mouse/keyboard fallback | Use mouse/keyboard/media keys. | Inputs map correctly; no stuck modifiers after focus loss. |

## Audio output

| Case | Steps | Pass criteria |
|---|---|---|
| WA-01 Baseline playback | Play audio through selected output. | Audible, stable, correct endpoint. |
| WA-02 Output unplug/replug | Disconnect/reconnect output device during playback. | Recovery or actionable error; no crash; no permanent silence after recovery. |
| WA-03 Default endpoint change | Change Windows default output while active. | Behavior matches selected policy; no dead audio thread. |
| WA-04 Silence after stop | Stop session. | No continuing audio output. |

## Microphone (only when hardware/permission available)

| Case | Steps | Pass criteria |
|---|---|---|
| WM-01 Mic capture opt-in | Enable mic path with explicit opt-in. | Capture starts only with opt-in; level/activity visible if instrumented. |
| WM-02 Mic denied/unavailable | Start with mic unavailable/denied. | Actionable error; session/video/audio output behavior documented. |
| WM-03 Mic stop | Stop session. | Capture stops; no leaked device handle. |

## Video / presentation

| Case | Steps | Pass criteria |
|---|---|---|
| WV-01 First frame | Connect phone and start projection. | First frame appears; no permanent black screen. |
| WV-02 Sustained playback | Run 10+ minute projection. | No progressive desync/crash; frame pacing acceptable (record). |
| WV-03 Resize/fullscreen/windowed | Change window mode/size. | Image scales correctly; input mapping remains aligned. |
| WV-04 DPI/monitor move (if multi-monitor) | Move across DPI/monitors. | No wrong-size surface; input remains aligned. |
| WV-05 GPU backend | Record active backend (D3D11/Software). | Backend matches expectation; fallback is explicit. |

## Network/recovery spot checks (coordinate with #580)

| Case | Steps | Pass criteria |
|---|---|---|
| WR-01 Phone departure/return | Move phone out/in of range. | State transitions visible; recovers or gives actionable retry. |
| WR-02 Sleep/resume | Sleep/wake Windows during session. | No orphaned worker; recovery/retry path clear. |
| WR-03 Trusted LAN IP churn | Renew same-network IP. | No silent wrong-network action; recovers within bounded policy. |

## Pass/fail rule

- A case is `pass` only with observed evidence on real hardware.
- `not-run` is not a pass.
- Hardware-gated cases remain open in #473 until executed.
- File defects as separate issues with commit SHA, logs, and reproduction.
