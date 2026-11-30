use crate::model::{Check, Status};

pub fn offline_checks() -> Vec<Check> {
    vec![
        Check::new(
            "bt-rfcomm-service-provider",
            "bluetooth-rfcomm",
            "RfcommServiceProvider supports hosting RFCOMM services with SDP attributes",
            Status::Documented,
            "Public WinRT API can create/publish an RFCOMM service provider and advertise SDP attributes.",
        )
        .detail("APIs: Windows.Devices.Bluetooth.Rfcomm.RfcommServiceProvider, RfcommServiceId, RfcommServiceProvider.SdpRawAttributes.")
        .detail("CreateAsync(RfcommServiceId) creates a provider; StartAdvertising(StreamSocketListener) / StartAdvertising(StreamSocketListener, Boolean) begins advertising; StopAdvertising() stops.")
        .detail("SdpRawAttributes is a raw attribute map (UInt32 -> IBuffer); callers must encode SDP attribute type/data manually.")
        .doc(
            "RfcommServiceProvider Class",
            "https://learn.microsoft.com/en-us/uwp/api/windows.devices.bluetooth.rfcomm.rfcommserviceprovider?view=winrt-26100",
        )
        .doc(
            "Bluetooth RFCOMM (Windows apps)",
            "https://learn.microsoft.com/en-us/windows/uwp/devices-sensors/send-or-receive-files-with-rfcomm",
        ),
        Check::new(
            "bt-rfcomm-sdp-raw-attributes",
            "bluetooth-rfcomm",
            "SDP attributes are exposed as raw buffers, not a high-level SDP record builder",
            Status::Conditional,
            "RfcommServiceProvider.SdpRawAttributes allows advertising custom SDP attributes, but encoding is manual.",
        )
        .detail("The app must write SDP attribute type and value bytes into an IBuffer (DataWriter pattern in Microsoft examples).")
        .detail("Microsoft docs note some common devices have faulty SDP attribute implementations and many RFCOMM usages need no extra SDP attributes.")
        .detail("For CarPlay feasibility, this means any required SDP record shape must be encoded carefully and validated against iPhone expectations; API gives low-level control but no CarPlay-specific profile helper.")
        .doc(
            "RfcommServiceProvider.SdpRawAttributes",
            "https://learn.microsoft.com/en-us/uwp/api/windows.devices.bluetooth.rfcomm.rfcommserviceprovider.sdprawattributes?view=winrt-26100",
        )
        .doc(
            "Bluetooth RFCOMM overview (SDP raw data note)",
            "https://learn.microsoft.com/en-us/windows/uwp/devices-sensors/send-or-receive-files-with-rfcomm",
        ),
        Check::new(
            "bt-rfcomm-client-service-discovery",
            "bluetooth-rfcomm",
            "RfcommDeviceService supports client-side RFCOMM service discovery/connection",
            Status::Documented,
            "Public WinRT API can enumerate/connect to remote RFCOMM services and read cached/uncached SDP attributes.",
        )
        .detail("APIs: RfcommDeviceService.FromIdAsync/GetDeviceSelector*, GetSdpRawAttributesAsync, ConnectionHostName/ConnectionServiceName, RequestAccessAsync.")
        .detail("Useful for diagnostics or future role reversal, but CarPlay head-unit feasibility primarily needs hosting/advertising behavior.")
        .doc(
            "RfcommDeviceService Class",
            "https://learn.microsoft.com/en-us/uwp/api/windows.devices.bluetooth.rfcomm.rfcommdeviceservice?view=winrt-26100",
        ),
        Check::new(
            "bt-rfcomm-radio-discoverability",
            "bluetooth-rfcomm",
            "RFCOMM advertising can request radio discoverability, but OS/user state still applies",
            Status::Conditional,
            "StartAdvertising overload accepts radioDiscoverable boolean; actual discoverability depends on adapter/radio/policy/user settings.",
        )
        .detail("API: RfcommServiceProvider.StartAdvertising(StreamSocketListener, Boolean radioDiscoverable).")
        .detail("A probe must not assume discoverability becomes enabled; it should report adapter/radio state and errors.")
        .doc(
            "RfcommServiceProvider.StartAdvertising(StreamSocketListener, Boolean)",
            "https://learn.microsoft.com/en-us/uwp/api/windows.devices.bluetooth.rfcomm.rfcommserviceprovider.startadvertising?view=winrt-26100#windows-devices-bluetooth-rfcomm-rfcommserviceprovider-startadvertising(windows-networking-sockets-streamsocketlistener-system-boolean)",
        ),
        Check::new(
            "bt-rfcomm-capability-and-desktop-caveats",
            "bluetooth-rfcomm",
            "Bluetooth WinRT RFCOMM APIs require capability/radio support; desktop packaging differs from UWP",
            Status::Conditional,
            "UWP apps declare bluetooth device capability; desktop apps can use WinRT APIs but still depend on Windows support, adapter state, and packaging/runtime constraints.",
        )
        .detail("Microsoft UWP RFCOMM docs state: declare the \"bluetooth\" capability in Package.appxmanifest.")
        .detail("This repo/probe is native desktop-oriented; live validation should be run on a Windows machine with supported Bluetooth Classic radio/driver.")
        .detail("No actual radio changes should be performed by default; live opt-in probe only queries/creates objects and reports status.")
        .doc(
            "Bluetooth RFCOMM (capability note)",
            "https://learn.microsoft.com/en-us/windows/uwp/devices-sensors/send-or-receive-files-with-rfcomm",
        )
        .doc(
            "Windows.Devices.Bluetooth.Rfcomm Namespace",
            "https://learn.microsoft.com/en-us/uwp/api/windows.devices.bluetooth.rfcomm?view=winrt-26100",
        ),
    ]
}

#[cfg(windows)]
pub fn live_checks() -> Vec<Check> {
    use windows::Devices::Bluetooth::BluetoothAdapter;
    use windows::Devices::Bluetooth::Rfcomm::RfcommServiceId;

    let mut checks = Vec::new();

    match BluetoothAdapter::GetDefaultAsync() {
        Ok(async_op) => match async_op.get() {
            Ok(adapter) => {
                let mut details = Vec::new();
                match adapter.BluetoothAddress() {
                    Ok(addr) => details.push(format!("BluetoothAddress=0x{addr:X}")),
                    Err(e) => details.push(format!("BluetoothAddress error: {e}")),
                }
                match adapter.IsClassicSupported() {
                    Ok(v) => details.push(format!("IsClassicSupported={v}")),
                    Err(e) => details.push(format!("IsClassicSupported error: {e}")),
                }
                match adapter.IsLowEnergySupported() {
                    Ok(v) => details.push(format!("IsLowEnergySupported={v}")),
                    Err(e) => details.push(format!("IsLowEnergySupported error: {e}")),
                }
                match adapter.IsPeripheralRoleSupported() {
                    Ok(v) => details.push(format!("IsPeripheralRoleSupported={v}")),
                    Err(e) => details.push(format!("IsPeripheralRoleSupported error: {e}")),
                }
                let mut check = Check::new(
                    "bt-live-default-adapter",
                    "bluetooth-rfcomm-live",
                    "Query default Bluetooth adapter",
                    Status::Observed,
                    "Default Bluetooth adapter was queried; no radio changes made.",
                );
                for d in details {
                    check = check.detail(d);
                }
                checks.push(check);
            }
            Err(e) => checks.push(
                Check::new(
                    "bt-live-default-adapter",
                    "bluetooth-rfcomm-live",
                    "Query default Bluetooth adapter",
                    Status::NotObserved,
                    "No default Bluetooth adapter was available or query failed.",
                )
                .detail(format!("Error: {e}")),
            ),
        },
        Err(e) => checks.push(
            Check::new(
                "bt-live-default-adapter",
                "bluetooth-rfcomm-live",
                "Query default Bluetooth adapter",
                Status::NotObserved,
                "BluetoothAdapter.GetDefaultAsync failed to start.",
            )
            .detail(format!("Error: {e}")),
        ),
    }

    // Safe, local-only object creation: no radio advertisement, no socket.
    match RfcommServiceId::ObexObjectPush() {
        Ok(id) => {
            let uuid = id.Uuid().map(|u| format!("{u:?}")).unwrap_or_else(|e| format!("error:{e}"));
            let as_string = id.AsString().map(|s| s.to_string()).unwrap_or_else(|e| format!("error:{e}"));
            checks.push(
                Check::new(
                    "bt-live-rfcomm-service-id-create",
                    "bluetooth-rfcomm-live",
                    "Create RfcommServiceId object",
                    Status::Observed,
                    "RfcommServiceId object creation succeeded locally; no service advertised.",
                )
                .detail(format!("AsString={as_string}"))
                .detail(format!("Uuid={uuid}")),
            );
        }
        Err(e) => checks.push(
            Check::new(
                "bt-live-rfcomm-service-id-create",
                "bluetooth-rfcomm-live",
                "Create RfcommServiceId object",
                Status::NotObserved,
                "RfcommServiceId creation failed.",
            )
            .detail(format!("Error: {e}")),
        ),
    }

    checks
}

#[cfg(not(windows))]
pub fn live_checks() -> Vec<Check> {
    vec![Check::new(
        "bt-live-not-windows",
        "bluetooth-rfcomm-live",
        "Live Bluetooth RFCOMM/SDP probe",
        Status::NotProbed,
        "Live probe is only available on Windows targets.",
    )
    .detail(format!("Current platform: {}", std::env::consts::OS))
    .detail("Build and run this probe on Windows with --live-probe to collect runtime evidence.")]
}
