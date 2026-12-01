# Windows Radio Feasibility — ISSUE-337

## Scope

Offline feasibility assessment for a native Windows headless CarPlay wireless radio path:

- Wi-Fi Direct legacy AP / autonomous GO capability for iPhone connection.
- Bluetooth Classic RFCOMM/SDP capability for CarPlay wireless discovery/pairing support.

This report is based on **public Microsoft documentation** and an **offline-first native probe** added at
`experiments/windows-radio-probe/`. No actual radio changes, hardware access, pairing, private files, auth
material, or credentials were used.

## Artifacts

| Artifact | Path | Purpose |
|---|---|---|
| Native probe (Rust) | `experiments/windows-radio-probe/` | Offline capability model + markdown report; explicit opt-in Windows live read/create-only probes |
| Probe README | `experiments/windows-radio-probe/README.md` | Build/run/safety instructions |
| This report | `docs/headunit/WINDOWS-RADIO-FEASIBILITY.md` | Exact limitations, evidence, safe live test plan |

## Method

1. Reviewed public Microsoft API documentation for:
   - `Windows.Devices.WiFiDirect` (`WiFiDirectAdvertisementPublisher`, `WiFiDirectLegacySettings`, advertisement/listener).
   - `Windows.Devices.Bluetooth.Rfcomm` (`RfcommServiceProvider`, `RfcommServiceId`, `RfcommDeviceService`, SDP raw attributes).
2. Encoded findings as explicit probe checks with status (`DOCUMENTED`, `CONDITIONAL`, `UNSUPPORTED`, `UNKNOWN`, ...).
3. Implemented offline unit tests for the probe model/report.
4. Did **not** run live radio probes in this Linux environment. Live probe code is present but gated behind explicit `--live-probe` and Windows-only runtime paths.

## Public documentation reviewed

- [WiFiDirectAdvertisementPublisher Class](https://learn.microsoft.com/en-us/uwp/api/windows.devices.wifidirect.wifidirectadvertisementpublisher?view=winrt-26100)
- [WiFiDirectLegacySettings Class](https://learn.microsoft.com/en-us/uwp/api/windows.devices.wifidirect.wifidirectlegacysettings?view=winrt-26100)
- [WiFiDirectAdvertisement Class](https://learn.microsoft.com/en-us/uwp/api/windows.devices.wifidirect.wifidirectadvertisement?view=winrt-26100)
- [Wi-Fi Direct sample](https://learn.microsoft.com/en-us/samples/microsoft/windows-universal-samples/wifidirect/)
- [Wi-Fi Direct (Windows drivers / partner apps)](https://learn.microsoft.com/en-us/windows-hardware/drivers/partnerapps/wi-fi-direct)
- [Using the Wi-Fi Direct functions (Native Wifi)](https://learn.microsoft.com/en-us/windows/win32/nativewifi/using-the-wi-fi-direct-api)
- [Bluetooth RFCOMM (UWP/Windows apps)](https://learn.microsoft.com/en-us/windows/uwp/devices-sensors/send-or-receive-files-with-rfcomm)
- [RfcommServiceProvider Class](https://learn.microsoft.com/en-us/uwp/api/windows.devices.bluetooth.rfcomm.rfcommserviceprovider?view=winrt-26100)
- [RfcommServiceProvider.SdpRawAttributes Property](https://learn.microsoft.com/en-us/uwp/api/windows.devices.bluetooth.rfcomm.rfcommserviceprovider.sdprawattributes?view=winrt-26100)
- [RfcommDeviceService Class](https://learn.microsoft.com/en-us/uwp/api/windows.devices.bluetooth.rfcomm.rfcommdeviceservice?view=winrt-26100)
- [Windows.Devices.Bluetooth.Rfcomm Namespace](https://learn.microsoft.com/en-us/uwp/api/windows.devices.bluetooth.rfcomm?view=winrt-26100)
- [Microsoft Q&A: hide Wi-Fi Direct SSID / legacy mode behavior](https://learn.microsoft.com/en-us/answers/questions/1035363/is-there-a-way-to-hide-the-wifi-direct-ssid)

## Findings

### Wi-Fi Direct legacy AP / autonomous GO

| Check | Status | Exact limitation / note |
|---|---|---|
| `wifi-direct-advertisement-publisher` | DOCUMENTED | `WiFiDirectAdvertisementPublisher` can advertise a Wi-Fi Direct GO. This proves API existence, not CarPlay interoperability. |
| `wifi-direct-legacy-settings` | CONDITIONAL | `WiFiDirectLegacySettings` exposes `IsEnabled`, `Ssid`, `Passphrase` via `WiFiDirectAdvertisement.LegacySettings`. Legacy mode is for non-Wi-Fi Direct clients and is **not a general-purpose Wi-Fi access point**. SSID defaults to random `DIRECT-*`; passphrase defaults to random alphanumeric. |
| `wifi-direct-mobile-hotspot-conflict` | CONDITIONAL | Mobile Hotspot and Wi-Fi Direct cannot run at the same time; Mobile Hotspot takes precedence. If Mobile Hotspot starts after `WiFiDirectLegacySettings` is used to start GO role, functionality is not supported / likely to stop working. |
| `wifi-direct-no-channel-band-control` | UNSUPPORTED | No public WinRT Wi-Fi Direct advertisement/publisher API exposes channel or 2.4GHz/5GHz band selection. Channel/band are selected by Windows Wi-Fi stack/driver/firmware within regulatory constraints. This blocks deterministic CarPlay band/channel pinning. |
| `wifi-direct-no-hidden-ssid-control` | UNSUPPORTED | No public API to hide legacy SSID broadcast while legacy mode remains enabled (per Microsoft Q&A). Disabling legacy mode removes normal AP-style SSID behavior but also removes legacy client SSID/passphrase connection path. |
| `wifi-direct-winrt-desktop-access` | CONDITIONAL | WinRT Wi-Fi Direct APIs are available on Windows 10+; classic desktop apps can use some WinRT APIs. Actual support depends on adapter/driver, radio state, Windows version, and app/runtime model. Older Native Wifi `WFD*` APIs are a different surface. |

### Bluetooth Classic RFCOMM / SDP

| Check | Status | Exact limitation / note |
|---|---|---|
| `bt-rfcomm-service-provider` | DOCUMENTED | `RfcommServiceProvider.CreateAsync` + `StartAdvertising`/`StopAdvertising` can host RFCOMM service and advertise SDP attributes. |
| `bt-rfcomm-sdp-raw-attributes` | CONDITIONAL | `SdpRawAttributes` is a raw `UInt32 -> IBuffer` map; SDP attribute type/value encoding is manual. Microsoft docs note some devices have faulty SDP attribute implementations; many RFCOMM uses do not require extra attributes. Any CarPlay-required SDP record must be manually encoded and validated. |
| `bt-rfcomm-client-service-discovery` | DOCUMENTED | `RfcommDeviceService` supports client-side enumeration/connection and SDP attribute reads. Useful for diagnostics, not primary head-unit host path. |
| `bt-rfcomm-radio-discoverability` | CONDITIONAL | `StartAdvertising(StreamSocketListener, Boolean radioDiscoverable)` can request discoverability, but actual discoverability depends on adapter/radio/policy/user state. Probe must report errors/state, not assume success. |
| `bt-rfcomm-capability-and-desktop-caveats` | CONDITIONAL | UWP RFCOMM samples require `bluetooth` device capability. Desktop WinRT use has different packaging/runtime constraints; runtime support still requires Bluetooth Classic-capable adapter/driver and appropriate Windows state. |

## Exact API limitations

1. **No app-controlled Wi-Fi Direct channel/band.** WinRT advertisement APIs do not expose channel/frequency/band selection; OS/driver choose. This prevents deterministic 2.4GHz/5GHz/channel selection needed for controlled CarPlay interoperability experiments.
2. **Legacy AP is constrained, not a general-purpose AP.** `WiFiDirectLegacySettings` is intended for legacy clients and is not a general-purpose access point; behavior can stop when Mobile Hotspot starts and Mobile Hotspot takes precedence.
3. **No SSID-hiding control for legacy mode.** Public guidance indicates SSID cannot be hidden while legacy mode is enabled.
4. **SDP is low-level/raw.** `SdpRawAttributes` requires manual encoding; no high-level CarPlay/SDP profile builder in WinRT. Incorrect attribute encoding risks incompatibility.
5. **Runtime radio state/capability is external.** Adapter support, driver quality, Wi-Fi/Bluetooth being enabled, Mobile Hotspot state, and Windows policy can block or change behavior. Public API presence is insufficient evidence of CarPlay viability.
6. **Desktop WinRT feasibility is not turnkey.** Desktop apps can call WinRT APIs, but packaging/capability/runtime behavior differs from UWP samples; live validation on target Windows hardware is required.

## Safe live test plan (separate approved Windows machine)

> No actual radio changes, pairing, or CarPlay connection attempts in this ISSUE-337 implementation. The following is a future gated plan.

1. **Preflight (read-only):**
   - Confirm Windows version/build, Wi-Fi adapter, Bluetooth adapter, driver versions.
   - Confirm Mobile Hotspot off; Wi-Fi on; Bluetooth on.
   - Run `windows-radio-probe --live-probe --output live-report.md`.
2. **Wi-Fi Direct smoke (explicitly approved):**
   - In an isolated test environment, start publisher only after operator approval.
   - Record `StatusChanged` events and whether legacy SSID appears.
   - Do not connect production devices; stop advertisement immediately after observation.
3. **Bluetooth RFCOMM smoke (explicitly approved):**
   - Create `RfcommServiceProvider`, set minimal SDP attributes, start/stop advertising on a test UUID.
   - Confirm no unintended discoverability/pairing side effects; stop advertising.
4. **CarPlay-specific gate (separate issue):**
   - Only after radio smoke passes, evaluate iPhone wireless CarPlay discovery/connection with dedicated hardware, logging, and rollback plan.

## Build / test evidence

Environment: Linux checkout `/data/workspace/catplay-headunit-windows-radio`, branch `work/headunit-windows-radio`.
Rust toolchain (`cargo`/`rustc`) and .NET SDK (`dotnet`) were **not available** in this environment, so Windows build/tests could not be executed here.

Evidence produced:

- Probe source added: `experiments/windows-radio-probe/src/{lib.rs,main.rs,model.rs,report.rs,wifi_direct.rs,bluetooth_rfcomm.rs}`.
- Probe manifest added: `experiments/windows-radio-probe/Cargo.toml`.
- Offline unit tests included in source (`model/report/lib` modules) covering report rendering, area coverage, and key limitation IDs.
- Static sanity checks executed in this environment:
  - `python3 -m py_compile` not applicable (Rust source).
  - File/structure inspection and `git diff --check` after staging (recorded in checkpoint/final report).

Not executed (environment/toolchain limitation):

- `cargo test` for `experiments/windows-radio-probe` — no `cargo` in environment.
- `cargo build --target x86_64-pc-windows-msvc` — no Windows Rust target/toolchain.
- Live `--live-probe` on Windows — no Windows hardware/runtime in this Linux sandbox.

## ISSUE-466 lifecycle extension (offline implementation)

The feasibility probe crate was extended with `windows_radio_probe::wifi_direct_lifecycle`:

- **Actual WinRT lifecycle (cfg(windows)):** `WindowsLegacyApLifecycle` wraps `WiFiDirectAdvertisementPublisher` legacy autonomous GO configuration, `Start()`/`Stop()`, and `StatusChanged` handling.
- **State/error callbacks:** `LifecycleStateMachine` + `LifecycleCallback` receive state, publisher status, adapter identity, observed channel, and errors.
- **Explicit adapter identification:** config accepts optional `adapter_id`; Windows path validates/reports adapter identity and records that the publisher is not adapter-bound by public WinRT API.
- **Cleanup:** `cleanup()` and `Drop` attempt stop and remove the StatusChanged handler.
- **Observed channel reporting:** no channel pinning is requested. After `Started`, best-effort observation uses `WlanQueryInterface(wlan_intf_opcode_channel_number)` and reports channel/frequency/band when observed; otherwise reports a clear note.
- **No live radio activation in tests:** synthetic tests cover config validation and state transitions; `start()` is documented as live radio action and not invoked by tests.

Windows compile check (Linux cross-target, private cache):

```sh
CARGO_TARGET_DIR=/tmp/opencode/cargo-target-wrp   cargo check --target x86_64-pc-windows-msvc
```

## Recommendation

Windows native Wi-Fi Direct legacy AP and WinRT RFCOMM/SDP APIs are **publicly documented and partially suitable for a feasibility prototype**, but there are material limitations: no app-controlled Wi-Fi Direct channel/band, Mobile Hotspot conflict, legacy AP non-general-purpose constraints, and low-level manual SDP encoding. The ISSUE-466 lifecycle implementation provides the offline/compile-checked WinRT wrapper; a separate approved Windows hardware smoke test is still required before claiming live CarPlay wireless radio behavior.
