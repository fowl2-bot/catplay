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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PeerOptions {
    pub choose: bool,
    pub forget: bool,
    pub all_paired: bool,
    pub graphical: bool,
}

#[cfg(windows)]
struct Peer {
    name: String,
    id: windows::core::HSTRING,
    address: u64,
    phone: bool,
}

#[cfg(windows)]
fn paired_peers() -> Result<Vec<Peer>, Box<dyn Error>> {
    use windows::Devices::{Bluetooth::{BluetoothDevice, BluetoothMajorClass}, Enumeration::DeviceInformation};
    let selector = BluetoothDevice::GetDeviceSelectorFromPairingState(true)?;
    let paired = await_query(DeviceInformation::FindAllAsyncAqsFilter(&selector)?)?;
    let mut devices: Vec<Peer> = Vec::new();
    for entry in paired {
        let id = entry.Id()?;
        let Ok(device) = BluetoothDevice::FromIdAsync(&id).and_then(await_query) else { continue };
        if !device.DeviceInformation().and_then(|info| info.Pairing())
            .and_then(|pairing| pairing.IsPaired()).unwrap_or(false) { continue; }
        let Ok(address) = device.BluetoothAddress() else { continue };
        if !valid_address(address) || devices.iter().any(|p| p.address == address) { continue; }
        let phone = device.ClassOfDevice().and_then(|c| c.MajorClass()).ok() == Some(BluetoothMajorClass::Phone);
        devices.push(Peer {name: entry.Name()?.to_string(), id, address, phone});
    }
    devices.sort_by(|a,b| a.name.cmp(&b.name).then(a.address.cmp(&b.address)));
    Ok(devices)
}

fn valid_address(raw: u64) -> bool {
    raw != 0 && raw >> 48 == 0 && raw.to_be_bytes()[2] & 1 == 0
}

#[cfg(windows)]
fn verify_peer(peer: &Peer) -> Result<macaddr::MacAddr6, Box<dyn Error>> {
    use windows::Devices::Bluetooth::BluetoothDevice;
    let device = await_query(BluetoothDevice::FromIdAsync(&peer.id)?)?;
    let raw = device.BluetoothAddress()?;
    if !device.DeviceInformation()?.Pairing()?.IsPaired()? || raw != peer.address || !valid_address(raw) {
        return Err("Selected peer is no longer paired with the same Classic identity".into());
    }
    let b = raw.to_be_bytes();
    Ok(macaddr::MacAddr6::new(b[2],b[3],b[4],b[5],b[6],b[7]))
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
pub fn has_paired_phone_candidate(all_paired: bool) -> Result<bool, Box<dyn Error>> {
    Ok(paired_peers()?.iter().any(|peer| all_paired || peer.phone))
}

#[cfg(windows)]
pub fn list_paired_peers(all: bool) -> Result<(), Box<dyn Error>> {
    for peer in paired_peers()?.iter().filter(|p| all || p.phone) {
        println!("{}", peer.name.chars().filter(|c| !c.is_control()).collect::<String>());
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn list_paired_peers(_: bool) -> Result<(), Box<dyn Error>> {
    Err("Paired-device selection is currently Windows-only".into())
}

#[cfg(windows)]
pub fn pick_paired_peer(
    state: Option<&catplay_carplay_rx_gadget::WirelessIdentityPaths>,
    options: PeerOptions,
) -> Result<macaddr::MacAddr6, Box<dyn Error>> {
    use std::io::{self, IsTerminal};
    if options.forget {
        state.ok_or("--forget-phone requires --state-dir")?.forget_selected_peer()?;
    }
    let devices = paired_peers()?;
    if !options.choose && !options.forget {
        if let Some(state) = state {
            match state.load_selected_peer() {
                Ok(Some(raw)) => {
                    if let Some(peer) = devices.iter().find(|p| p.address == raw) {
                        if let Ok(address) = verify_peer(peer) {
                            println!("Using remembered paired phone");
                            return Ok(address);
                        }
                    }
                    eprintln!("Remembered peer no longer available; explicit selection required");
                }
                Ok(None) => {}
                Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                    eprintln!("Invalid remembered peer; explicit selection required");
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
    if !options.graphical && !io::stdin().is_terminal() {
        return Err("Explicit peer selection requires an interactive console".into());
    }
    let candidates: Vec<&Peer> = devices.iter().filter(|p| options.all_paired || p.phone).collect();
    if candidates.is_empty() {
        return Err("No paired Classic phone-class devices. Pair your iPhone, or use --all-paired-peers if its class is reported incorrectly.".into());
    }
    let index = if options.graphical {
        let names: Vec<String> = candidates.iter().map(|p|
            p.name.chars().filter(|c| !c.is_control()).collect()).collect();
        crate::setup::choose_phone(&names)?.ok_or("Phone selection cancelled")?
    } else {
        println!("Select your already-paired iPhone. Only the selected peer may receive WLAN configuration.");
        for (index, peer) in candidates.iter().enumerate() {
            let name: String = peer.name.chars().filter(|c| !c.is_control()).collect();
            println!("  {}. {}", index+1, name);
        }
        if !options.all_paired {
            println!("Other paired devices hidden; --all-paired-peers shows them.");
        }
        println!("Device number (Enter to cancel):");
        let mut choice = String::new();
        io::stdin().read_line(&mut choice)?;
        choice.trim().parse::<usize>().ok().and_then(|v| v.checked_sub(1))
            .filter(|&v| v < candidates.len()).ok_or("No valid device selected")?
    };
    let peer = candidates[index];
    let address = verify_peer(peer)?;
    if let Some(state) = state {
        state.save_selected_peer(peer.address)?;
        println!("Selected phone remembered for future launches");
    }
    Ok(address)
}

#[cfg(not(windows))]
pub fn pick_paired_peer(_: Option<&catplay_carplay_rx_gadget::WirelessIdentityPaths>, _: PeerOptions) -> Result<macaddr::MacAddr6, Box<dyn Error>> {
    Err("Paired-device selection is currently Windows-only".into())
}
