# Windows Radio Probe

Offline-first native Windows feasibility probe for ISSUE-337, extended for
ISSUE-466 with a Wi-Fi Direct legacy AP lifecycle implementation.

## Scope

- Public Microsoft documentation review encoded as explicit capability/limitation checks.
- Offline report mode (default): **no radio changes, no device access, no credentials**.
- Live mode (`--live-probe`): explicit opt-in, read/create-only WinRT probes on Windows.
  - Does **not** call `WiFiDirectAdvertisementPublisher.Start()`.
  - Does **not** set legacy SSID/passphrase or enable legacy mode.
  - Does **not** advertise RFCOMM services or bind/listen sockets.
  - Does **not** pair devices.
- Lifecycle module (`windows_radio_probe::wifi_direct_lifecycle`):
  - Actual WinRT `WiFiDirectAdvertisementPublisher` legacy AP lifecycle behind `cfg(windows)`.
  - State/error callbacks, explicit adapter identification, cleanup/Drop stop.
  - Best-effort observed channel/frequency reporting where supported (no channel pinning).
  - Synthetic cross-platform state machine tests; no live radio activation in tests.

## Build / test

```powershell
cd experiments/windows-radio-probe
cargo test
cargo run -- --help
cargo run -- > offline-report.md
# Explicit opt-in live read-only probes on Windows only:
cargo run -- --live-probe --output live-report.md
```

Linux/CI compile check (no live radio):

```sh
CARGO_TARGET_DIR=/tmp/opencode/cargo-target-wrp \
  cargo test
CARGO_TARGET_DIR=/tmp/opencode/cargo-target-wrp \
  cargo check --target x86_64-pc-windows-msvc
```

## Safety

- Default mode is offline and makes no WinRT calls.
- `WindowsLegacyApLifecycle::start()` is a live radio action and is not called by tests.
- Passphrases must not be logged.
- Channel selection is not supported by public WinRT APIs; observed channel is reported only when supported.
