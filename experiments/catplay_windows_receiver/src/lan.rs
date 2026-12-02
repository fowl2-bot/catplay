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
