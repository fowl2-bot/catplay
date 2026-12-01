# Experimental direct-kernel Bluetooth backend

The existing BlueZ path is unchanged by default. This candidate adds a Rust
userspace controller using Linux HCI MGMT, L2CAP SDP, and RFCOMM sockets.
It does not replace the kernel Bluetooth stack or its radio firmware.

## Configuration and rollback

For a separately authorised test deployment only:
- `CATPLAY_BT_BACKEND=kernel` (unset or `bluez` restores the default).
- `CATPLAY_BT_STATE_DIR` must be an absolute, pre-created, service-owned
  directory with mode 0700. Bond files are private, mode 0600.
- `CATPLAY_NATIVE_DASHBOARD=1` enables the local pairing action.
- `CATPLAY_BT_PAIRING_MODE` selects the kernel pairing mode:
  - `numeric` (default): SSP Numeric Comparison, authenticated link keys only
    (`0x05`/`0x08`), `DisplayYesNo` IO capability, `BT_SECURITY_HIGH` on RFCOMM.
  - `just-works-lab`: explicit opt-in lab mode for SSP Just Works. Never
    default. Uses `DisplayYesNo` IO capability with the MGMT
    `UserConfirmRequest` `confirm_hint=1` consent-preserving path: the kernel
    requests userspace confirmation instead of auto-accepting, and link-key
    admission remains fail-closed (explicit local accept recorded before any
    MGMT confirm reply and before admitting/persisting a key). Uses
    `BT_SECURITY_MEDIUM` (encrypted, no unencrypted fallback), distinct
    mode-scoped link-key storage (`*.just-works.keys`) and allowlist, and
    accepts only unauthenticated Just Works link-key types (`0x04`/`0x07`).
    Numeric Comparison authenticated keys (`0x05`/`0x08`) are rejected in this
    mode and stored separately. Trade-off: `NoInputNoOutput` would let the
    kernel auto-accept with no userspace consent, so this mode keeps
    `DisplayYesNo`; a remote `DisplayYesNo` peer (typical iPhone) may negotiate
    SSP Numeric Comparison (`confirm_hint=0`), which JW mode correctly rejects.
    Operators should use the default numeric mode for `DisplayYesNo` remotes;
    JW completion requires a remote-negotiated Just Works confirmation
    (`confirm_hint=1` observed).
- Use the CarPlay accessory/receiver mode and the configured HCI adapter.
  The direct backend is not yet supported for the phone-emulation role.
- The deployment must stop and inhibit bluetoothd and any other radio
  manager before starting the direct owner. The in-process registry, store
  lock and SDP bind are cooperative safeguards, not exclusive kernel MGMT
  ownership against arbitrary privileged processes.

### Pairing windows

Start pairing explicitly from a deliberate local operator action. The window
lasts 120 seconds; a pending confirmation expires after 30 seconds. Legacy
PIN/passkey entry and LE pairing are rejected.

**Numeric Comparison (default):** the operator must confirm the exact six-digit
code shown on both devices. Confirmed keys are persisted only as authenticated
types `0x05`/`0x08`.

**Just Works lab mode (explicit opt-in):** requires an operator-opened pairing
window and explicit per-request local authorization/consent without numeric
code confirmation. The controller does not auto-accept arbitrary peers and does
not repurpose the numeric comparison code UI. Linux MGMT `confirm_hint=1`
requests are accepted only in this mode and still require explicit local
accept/reject. Because the mode uses `DisplayYesNo` for consent preservation
(not `NoInputNoOutput`, which would allow kernel auto-accept without userspace
consent), a remote `DisplayYesNo` peer (typical iPhone) may negotiate SSP
Numeric Comparison (`confirm_hint=0`) and be correctly rejected; operators
should use the default numeric mode for such remotes, and JW completion
requires remote-negotiated Just Works (`confirm_hint=1`). A mismatched or wrong
key type is rejected and not persisted.

### Headless pairing helper coordination (#447)

The headless wireless receiver example supports a local operator channel via
`CATPLAY_LAB_PAIRING_DIR` (private root-owned directory, mode 0700). The #447
helper contract writes a request file and expects an explicit response file.
Numeric Comparison uses the existing `accept <seq> <passkey>` response. Just
Works uses a distinct `accept-just-works <seq> <peer>` response; the helper
must never fabricate a numeric passkey. Any change to this contract must be
coordinated with issue #447 before merge.

### Security and MITM limitation

SSP Just Works provides **no MITM protection**. It is an explicit lab/bring-up
mode only, never a default. Use it only when the operator can control the
local radio environment and explicitly authorise the specific peer. The
unauthenticated Just Works link key is stored in a separate mode-scoped file
and allowlist and cannot satisfy Numeric Comparison mode.

MFi / iAP2 authentication is unchanged and still required by the CarPlay
stack; Just Works does not bypass MFi, does not disclose credentials, and
must not log keys, PINs, or secrets.

RFCOMM is always encrypted. Numeric Comparison mode retains `BT_SECURITY_HIGH`.
Just Works mode uses `BT_SECURITY_MEDIUM` to allow unauthenticated encrypted
keys and has no unencrypted fallback.

### Rollback

Stop CatPlay, restore BlueZ service, and unset `CATPLAY_BT_BACKEND` and
`CATPLAY_BT_PAIRING_MODE` to roll back. Stores are independent: this does not
migrate or modify BlueZ bond files. A phone may need to forget and re-pair
with either backend. Just Works and Numeric Comparison stores are separate;
removing only the `*.just-works.keys` file removes Just Works bonds without
touching authenticated Numeric Comparison bonds. Keep bond files out of logs,
firmware images, and Git.

## Acceptance before enabling by default

| Gate | Required evidence |
| --- | --- |
| Host regression | Bluetooth/iAP2 and c2a tests, including default BlueZ configuration |
| ARMv7 | Cross-compile/link against the deployed kernel/userspace toolchain |
| Adapter ownership | No competing daemon, cold power-on, adapter disappearance and recovery |
| Pairing | iPhone numeric comparison, rejection, timeout, mismatched confirmation, restart persistence |
| Just Works lab mode | Explicit opt-in window, per-request consent, confirm_hint handling, distinct unauthenticated key storage/allowlist, no auto-accept, no unencrypted fallback |
| Transport | SDP query/advertising, inbound and outbound RFCOMM, iAP2 authentication, Wi-Fi handoff |
| Reliability | Repeated pairing/reconnect, abrupt reboot, peer forget, teardown, multiple phones |
| Compatibility | CarPlay and Android Auto with default BlueZ; kernel mode Android Auto is not established |
| Footprint | Measure deployed binary/image sizes, idle/active RSS and startup time against BlueZ |
| Rollback | Restore BlueZ service and prior configuration, verify reconnect or clean re-pair |

The build still includes both backends and links BlueZ/D-Bus-related
dependencies. No package removal or memory savings are claimed. Kernel
mode is experimental until the actual controller and phone tests pass.
