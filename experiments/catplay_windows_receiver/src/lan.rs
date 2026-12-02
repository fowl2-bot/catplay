//! Existing WLAN preflight. Queries only; never joins/configures a network,
//! retrieves saved WLAN keys, or creates an AP.

use std::{error::Error, net::SocketAddr};

#[derive(Debug, PartialEq, Eq)]
pub struct LanSnapshot {
    adapter_id: String,
    addresses: Vec<SocketAddr>,
}

pub fn validate_password(password: Option<String>) -> Result<String, Box<dyn Error>> {
    let password = password.ok_or("Existing LAN requires explicit CATPLAY_LAN_WIFI_PASSWORD")?;
    if !(8..=63).contains(&password.len()) {
        return Err("Existing LAN requires an 8-63 byte WPA personal passphrase".into());
    }
    Ok(password)
}

#[cfg(windows)]
pub fn snapshot(iface: &str, expected_ssid: &str) -> Result<LanSnapshot, Box<dyn Error>> {
    use windows::Networking::Connectivity::{NetworkInformation, NetworkConnectivityLevel};

    if expected_ssid.is_empty() || expected_ssid.len() > 32 {
        return Err("Expected an explicit 1-32 byte WLAN SSID".into());
    }
    let id = catplay_netif::adapter_id(iface)?;
    let addresses = catplay_netif::local_addresses(iface, 0)?;
    let normalized_id = id.trim_matches(['{', '}']).to_ascii_lowercase();
    let profiles = NetworkInformation::GetConnectionProfiles()
        .map_err(|_| "Cannot enumerate Windows connection profiles")?;
    let mut matches = 0;
    for profile in profiles {
        if !profile.IsWlanConnectionProfile().unwrap_or(false)
            || profile.GetNetworkConnectivityLevel()? == NetworkConnectivityLevel::None {
            continue;
        }
        let Ok(adapter) = profile.NetworkAdapter() else { continue };
        let profile_id = format!("{:?}", adapter.NetworkAdapterId()?);
        if !profile_id.trim_matches(['{', '}']).eq_ignore_ascii_case(&normalized_id) {
            continue;
        }
        let actual_ssid = profile.WlanConnectionProfileDetails()
            .and_then(|details| details.GetConnectedSsid())
            .map_err(|_| "Cannot read connected WLAN SSID; check Windows location permission")?;
        if actual_ssid.to_string() != expected_ssid {
            return Err("Selected WLAN is not connected to the requested SSID".into());
        }
        matches += 1;
    }
    if matches != 1 {
        return Err("Expected exactly one active WLAN profile on the selected interface".into());
    }
    Ok(LanSnapshot { adapter_id: normalized_id, addresses })
}

#[cfg(not(windows))]
pub fn snapshot(_: &str, _: &str) -> Result<LanSnapshot, Box<dyn Error>> {
    Err("Existing LAN mode is currently Windows-only".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn requires_explicit_password_and_rejects_bad_lengths() {
        assert!(validate_password(None).is_err());
        assert!(validate_password(Some("short".into())).is_err());
        assert!(validate_password(Some("x".repeat(64))).is_err());
        assert!(validate_password(Some("synthetic-fixture".into())).is_ok());
    }
}

#[cfg(windows)]
fn paired_peers() -> Result<Vec<(String, windows::core::HSTRING)>, Box<dyn Error>> {
    use windows::Devices::{Bluetooth::BluetoothDevice, Enumeration::DeviceInformation};

    let selector = BluetoothDevice::GetDeviceSelectorFromPairingState(true)?;
    let paired = await_query(DeviceInformation::FindAllAsyncAqsFilter(&selector)?)?;
    let mut devices = Vec::new();
    // Enumerate paired Classic devices, never BLE random addresses or discovery results.
    for entry in paired {
        let id = entry.Id()?;
        // The enumeration projection can report IsPaired=false even for a
        // paired Classic endpoint. Resolve it and check the device's own
        // DeviceInformation before offering it (and again after selection).
        let Ok(device) = BluetoothDevice::FromIdAsync(&id).and_then(await_query) else {
            continue;
        };
        if !device.DeviceInformation().and_then(|info| info.Pairing())
            .and_then(|pairing| pairing.IsPaired()).unwrap_or(false) {
            continue;
        }
        let name = entry.Name()?.to_string();
        devices.push((name, id));
    }
    if devices.is_empty() {
        return Err("No paired Bluetooth Classic devices. Pair your iPhone in Windows Settings first.".into());
    }
    devices.sort_by(|a,b| a.0.cmp(&b.0));
    Ok(devices)
}

#[cfg(windows)]
fn await_query<T: windows::core::RuntimeType + 'static>(
    op: windows::Foundation::IAsyncOperation<T>,
) -> windows::core::Result<T> {
    use windows::Foundation::AsyncStatus;
    let start = std::time::Instant::now();
    while op.Status()? == AsyncStatus::Started {
        if start.elapsed() >= std::time::Duration::from_secs(5) {
            let _ = op.Cancel();
            return Err(windows::core::Error::from_hresult(windows::core::HRESULT(0x800705B4u32 as i32)));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    op.GetResults()
}

#[cfg(windows)]
pub fn list_paired_peers() -> Result<(), Box<dyn Error>> {
    for (name, _) in paired_peers()? {
        println!("{}", name.chars().filter(|c| !c.is_control()).collect::<String>());
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn list_paired_peers() -> Result<(), Box<dyn Error>> {
    Err("Paired-device selection is currently Windows-only".into())
}

#[cfg(windows)]
pub fn pick_paired_peer() -> Result<macaddr::MacAddr6, Box<dyn Error>> {
    use std::io::{self, IsTerminal, Write};
    use windows::Devices::Bluetooth::BluetoothDevice;
    if !io::stdin().is_terminal() {
        return Err("Existing LAN requires an interactive console to select a paired Bluetooth device".into());
    }
    let devices = paired_peers()?;
    println!("Select your already-paired iPhone. Only the selected peer may receive WLAN configuration.");
    for (index, (name, _)) in devices.iter().enumerate() {
        // Do not allow device-supplied control characters in the console.
        let name: String = name.chars().filter(|c| !c.is_control()).collect();
        println!("  {}. {}", index + 1, name);
    }
    print!("Device number (Enter to cancel): ");
    io::stdout().flush()?;
    let mut choice = String::new();
    io::stdin().read_line(&mut choice)?;
    let index = choice.trim().parse::<usize>().ok().and_then(|v| v.checked_sub(1))
        .filter(|&v| v < devices.len()).ok_or("No valid device selected")?;
    let device = await_query(BluetoothDevice::FromIdAsync(&devices[index].1)?)?;
    if !device.DeviceInformation()?.Pairing()?.IsPaired()? {
        return Err("Selected Bluetooth device is no longer paired".into());
    }
    let raw = device.BluetoothAddress()?;
    let b = raw.to_be_bytes();
    if raw >> 48 != 0 || raw == 0 || b[2] & 1 != 0 {
        return Err("Selected Bluetooth device has an invalid Classic address".into());
    }
    Ok(macaddr::MacAddr6::new(b[2], b[3], b[4], b[5], b[6], b[7]))
}

#[cfg(not(windows))]
pub fn pick_paired_peer() -> Result<macaddr::MacAddr6, Box<dyn Error>> {
    Err("Paired-device selection is currently Windows-only".into())
}
