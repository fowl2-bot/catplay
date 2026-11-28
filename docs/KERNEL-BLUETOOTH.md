# Experimental direct-kernel Bluetooth backend (ISSUE-372)

The existing BlueZ path is unchanged by default. This candidate adds a Rust
userspace controller using Linux HCI MGMT, L2CAP SDP, and RFCOMM sockets.
It does not replace the kernel Bluetooth stack or its radio firmware.

## Configuration and rollback

For a separately authorised test deployment only:
- `CATPLAY_BT_BACKEND=kernel` (unset or `bluez` restores the default).
- `CATPLAY_BT_STATE_DIR` must be an absolute, pre-created, service-owned
  directory with mode 0700. Bond files are private, mode 0600.
- `CATPLAY_NATIVE_DASHBOARD=1` enables the local pairing action.
- Use the CarPlay accessory/receiver mode and the configured HCI adapter.
  The direct backend is not yet supported for the phone-emulation role.
- The deployment must stop and inhibit bluetoothd and any other radio
  manager before starting the direct owner. The in-process registry, store
  lock and SDP bind are cooperative safeguards, not exclusive kernel MGMT
  ownership against arbitrary privileged processes.
- Start pairing explicitly from the Connections dashboard. The window
  lasts 120 seconds; an exact numeric-comparison request expires after
  30 seconds. Just Works and legacy PIN/passkey entry are rejected.

Stop CatPlay, restore BlueZ service and unset the backend selection to
roll back. Stores are independent: this does not migrate or modify BlueZ
bond files. A phone may need to forget and re-pair with either backend.
Keep bond files out of logs, firmware images, and Git.

## Acceptance before enabling by default

| Gate | Required evidence |
| --- | --- |
| Host regression | Bluetooth/iAP2 and c2a tests, including default BlueZ configuration |
| ARMv7 | Cross-compile/link against the deployed kernel/userspace toolchain |
| Adapter ownership | No competing daemon, cold power-on, adapter disappearance and recovery |
| Pairing | iPhone numeric comparison, rejection, timeout, mismatched confirmation, restart persistence |
| Transport | SDP query/advertising, inbound and outbound RFCOMM, iAP2 authentication, Wi-Fi handoff |
| Reliability | Repeated pairing/reconnect, abrupt reboot, peer forget, teardown, multiple phones |
| Compatibility | CarPlay and Android Auto with default BlueZ; kernel mode Android Auto is not established |
| Footprint | Measure deployed binary/image sizes, idle/active RSS and startup time against BlueZ |
| Rollback | Restore BlueZ service and prior configuration, verify reconnect or clean re-pair |

The build still includes both backends and links BlueZ/D-Bus-related
dependencies. No package removal or memory savings are claimed. Kernel
mode is experimental until the actual controller and phone tests pass.
