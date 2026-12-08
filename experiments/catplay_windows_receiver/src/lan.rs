//! Existing WLAN preflight. Queries only; never joins/configures a network,
//! retrieves saved WLAN keys, or creates an AP.

use std::{error::Error, net::SocketAddr};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LanSnapshot {
    adapter_id: String,
    addresses: Vec<SocketAddr>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RecoveryAction {
    Keep,
    Wait,
    Resume,
    AdapterChanged,
}

/// Only the original adapter is eligible. Callers validate the configured
/// WLAN on every sample and stop transport while waiting for a stable sample.
pub struct Recovery {
    bound: LanSnapshot,
    waiting: bool,
    candidate: Option<LanSnapshot>,
}

impl Recovery {
    pub fn new(bound: LanSnapshot) -> Self {
        Self { bound, waiting: false, candidate: None }
    }

    pub fn observe(&mut self, sample: Option<LanSnapshot>, interrupted: bool) -> RecoveryAction {
        match sample {
            Some(sample) if sample.adapter_id != self.bound.adapter_id => RecoveryAction::AdapterChanged,
            Some(sample) if !interrupted && !self.waiting && sample == self.bound => RecoveryAction::Keep,
            Some(sample) if !interrupted && self.candidate.as_ref() == Some(&sample) => {
                self.bound = sample;
                self.waiting = false;
                self.candidate = None;
                RecoveryAction::Resume
            }
            sample => {
                self.waiting = true;
                self.candidate = sample;
                RecoveryAction::Wait
            }
        }
    }
}

impl LanSnapshot {
    pub fn adapter_id(&self) -> &str {
        &self.adapter_id
    }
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
    let addresses = catplay_netif::local_addresses(&id, 0)?;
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
    Ok(LanSnapshot { adapter_id: id, addresses })
}

#[cfg(not(windows))]
pub fn snapshot(_: &str, _: &str) -> Result<LanSnapshot, Box<dyn Error>> {
    Err("Existing LAN mode is currently Windows-only".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample(adapter: &str, address: &str) -> LanSnapshot {
        LanSnapshot { adapter_id: adapter.into(), addresses: vec![address.parse().unwrap()] }
    }

    #[test]
    fn renumber_requires_two_matching_samples_and_never_accepts_replacement_adapter() {
        use RecoveryAction::*;
        let original = sample("trusted", "192.0.2.1:0");
        let temporary = sample("trusted", "192.0.2.2:0");
        let stable = sample("trusted", "192.0.2.3:0");
        let mut state = Recovery::new(original.clone());
        assert_eq!(state.observe(Some(original), false), Keep);
        assert_eq!(state.observe(Some(temporary), false), Wait);
        assert_eq!(state.observe(Some(stable.clone()), false), Wait);
        assert_eq!(state.observe(Some(stable.clone()), false), Resume);
        assert_eq!(state.observe(Some(stable), false), Keep);
        assert_eq!(state.observe(Some(sample("other", "192.0.2.3:0")), false), AdapterChanged);
    }

    #[test]
    fn interruption_and_failed_revalidation_reset_stability() {
        use RecoveryAction::*;
        let original = sample("trusted", "192.0.2.1:0");
        let mut state = Recovery::new(original.clone());
        assert_eq!(state.observe(Some(original.clone()), true), Wait);
        assert_eq!(state.observe(None, false), Wait);
        assert_eq!(state.observe(Some(original.clone()), false), Wait);
        assert_eq!(state.observe(Some(original), false), Resume);
    }

    #[test]
    fn requires_explicit_password_and_rejects_bad_lengths() {
        assert!(validate_password(None).is_err());
        assert!(validate_password(Some("short".into())).is_err());
        assert!(validate_password(Some("x".repeat(64))).is_err());
        assert!(validate_password(Some("synthetic-fixture".into())).is_ok());
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PeerOptions {
    pub choose: bool,
    pub forget: bool,
    pub all_paired: bool,
    pub graphical: bool,
    pub select_profile: Option<String>,
    pub profile_name: Option<String>,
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
pub fn pick_paired_profile(
    state: Option<&catplay_carplay_rx_gadget::WirelessIdentityPaths>,
    options: &PeerOptions,
) -> Result<crate::phone_profiles::ResolvedProfile, Box<dyn Error>> {
    use std::io::{self, IsTerminal};
    if options.forget && state.is_none() {
        return Err("--forget-phone requires --state-dir".into());
    }
    if (options.select_profile.is_some() || options.profile_name.is_some()) && state.is_none() {
        return Err("Named phone profiles require --state-dir".into());
    }
    let devices = paired_peers()?;
    let summary: Vec<crate::phone_profiles::PairedPeer> = devices
        .iter()
        .map(|p| crate::phone_profiles::PairedPeer {
            name: p.name.clone(),
            address: p.address,
            phone_class: p.phone,
        })
        .collect();
    crate::phone_profiles::resolve_phone_profile(
        state,
        options,
        &summary,
        |candidate| {
            let peer = devices
                .iter()
                .find(|p| p.address == candidate.address)
                .ok_or("Selected peer is no longer paired with the same Classic identity")?;
            verify_peer(peer)
        },
        |candidates| {
            if !options.graphical && !io::stdin().is_terminal() {
                return Err("Explicit peer selection requires an interactive console".into());
            }
            if options.graphical {
                let names: Vec<String> = candidates
                    .iter()
                    .map(|p| crate::phone_profiles::sanitize_bluetooth_name(&p.name))
                    .collect();
                crate::setup::choose_phone(&names)?
                    .ok_or_else(|| -> Box<dyn Error> { "Phone selection cancelled".into() })
            } else {
                println!("Select your already-paired iPhone. Only the selected peer may receive WLAN configuration.");
                for (index, peer) in candidates.iter().enumerate() {
                    let name = crate::phone_profiles::sanitize_bluetooth_name(&peer.name);
                    println!("  {}. {}", index + 1, name);
                }
                if !options.all_paired {
                    println!("Other paired devices hidden; --all-paired-peers shows them.");
                }
                println!("Device number (Enter to cancel):");
                let mut choice = String::new();
                io::stdin().read_line(&mut choice)?;
                choice
                    .trim()
                    .parse::<usize>()
                    .ok()
                    .and_then(|v| v.checked_sub(1))
                    .filter(|&v| v < candidates.len())
                    .ok_or_else(|| -> Box<dyn Error> { "No valid device selected".into() })
            }
        },
    )
}

/// Query the pinned Classic identity, not the discovery ordering or name.
#[cfg(windows)]
pub fn verify_pinned_address(raw: u64) -> Result<macaddr::MacAddr6, crate::phone_profiles::PinnedPeerError> {
    use crate::phone_profiles::PinnedPeerError::{Denied, Unavailable};
    use windows::Devices::Bluetooth::BluetoothDevice;
    let query_error = |e: windows::core::Error| Unavailable(format!("Cannot verify selected Bluetooth pairing: {e}"));
    if !valid_address(raw) {
        return Err(Denied("Invalid pinned Classic address".into()));
    }
    let device = await_query(BluetoothDevice::FromBluetoothAddressAsync(raw).map_err(query_error)?)
        .map_err(query_error)?;
    let address = device.BluetoothAddress().map_err(query_error)?;
    let paired = device.DeviceInformation().and_then(|info| info.Pairing())
        .and_then(|pairing| pairing.IsPaired()).map_err(query_error)?;
    if address != raw || !paired {
        return Err(Denied("Selected phone is no longer paired with the same Classic identity".into()));
    }
    let b = raw.to_be_bytes();
    Ok(macaddr::MacAddr6::new(b[2],b[3],b[4],b[5],b[6],b[7]))
}

#[cfg(not(windows))]
pub fn verify_pinned_address(_: u64) -> Result<macaddr::MacAddr6, crate::phone_profiles::PinnedPeerError> {
    Err(crate::phone_profiles::PinnedPeerError::Denied("Paired-device selection is currently Windows-only".into()))
}

#[cfg(windows)]
pub fn paired_profile_addresses() -> Result<Vec<u64>, Box<dyn Error>> {
    Ok(paired_peers()?.into_iter().map(|peer| peer.address).collect())
}

#[cfg(windows)]
pub fn check_profile_ready(
    state: &catplay_carplay_rx_gadget::WirelessIdentityPaths,
    profile_name: &str,
) -> Result<(), Box<dyn Error>> {
    let address = crate::phone_profiles::lookup_profile_peer_address_readonly(state, profile_name)?;
    let devices = paired_peers()?;
    let peer = devices
        .iter()
        .find(|p| p.address == address)
        .ok_or_else(|| {
            format!("Saved phone profile '{profile_name}' is not currently paired in Windows.")
        })?;
    verify_peer(peer).map_err(|_| -> Box<dyn Error> {
        format!("Saved phone profile '{profile_name}' could not be verified as paired.").into()
    })?;
    Ok(())
}

#[cfg(not(windows))]
pub fn pick_paired_profile(
    _: Option<&catplay_carplay_rx_gadget::WirelessIdentityPaths>,
    _: &PeerOptions,
) -> Result<crate::phone_profiles::ResolvedProfile, Box<dyn Error>> {
    Err("Paired-device selection is currently Windows-only".into())
}
