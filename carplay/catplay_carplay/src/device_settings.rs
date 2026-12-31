//! User-editable device name and Wi-Fi/Bluetooth settings validation.
//!
//! These are pure checks plus the persisted device name. Nothing here touches a
//! radio or a service.

use std::{io, path::Path};

use crate::persist_file;

pub const DEVICE_NAME_FILE_NAME: &str = "device_name.txt";
/// Fits an SSID, so one name can serve Bluetooth and Wi-Fi.
pub const MAX_DEVICE_NAME_BYTES: usize = 32;

fn forbidden(c: char) -> bool {
    // Controls, line separators, zero-width and bidirectional overrides.
    c.is_control() || matches!(c, '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
}

/// Strips unprintable characters, trims and bounds a name. `None` if nothing is left.
pub fn sanitize_device_name(raw: &str) -> Option<String> {
    let mut name = String::new();
    for c in raw.chars().filter(|c| !forbidden(*c)).collect::<String>().trim().chars() {
        if name.len() + c.len_utf8() > MAX_DEVICE_NAME_BYTES {
            break;
        }
        name.push(c);
    }
    let name = name.trim_end();
    (!name.is_empty()).then(|| name.to_owned())
}

/// Custom name from `path`, or `default` when absent, unreadable or unusable.
pub fn load_device_name(path: &Path, default: &str) -> String {
    persist_file::read(path)
        .ok()
        .flatten()
        .and_then(|text| sanitize_device_name(text.lines().next().unwrap_or("")))
        .unwrap_or_else(|| default.to_owned())
}

/// Persists a custom name (effective on next start). Input that sanitizing would
/// alter is rejected rather than silently changed.
pub fn store_device_name(path: &Path, name: &str) -> io::Result<()> {
    if sanitize_device_name(name).as_deref() != Some(name) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid device name"));
    }
    let _lock = persist_file::lock(path)?;
    persist_file::write_atomic(path, &format!("{name}\n"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RadioSettings {
    pub wifi_enabled: bool,
    pub ssid: String,
    pub passphrase: String,
    pub wpa2: bool,
    pub channel: Option<u8>,
    pub bluetooth_enabled: bool,
    pub bluetooth_name: String,
    pub ssh_enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RadioSettingsError {
    #[error("SSID must be 1..=32 bytes of printable text")]
    Ssid,
    #[error("WPA2 passphrase must be 8..=63 printable ASCII characters")]
    Passphrase,
    #[error("a network without WPA2 must not have a passphrase")]
    UnexpectedPassphrase,
    #[error("unsupported Wi-Fi channel")]
    Channel,
    #[error("Bluetooth name must be 1..=32 bytes of printable text")]
    BluetoothName,
    #[error("disabling both Wi-Fi and SSH would lock you out without the recovery override")]
    Lockout,
}

/// Validates a complete proposed configuration. SSID, passphrase and name are
/// checked even while their radio is off, so re-enabling cannot break access.
/// `recovery_override` only lifts the lockout rule.
pub fn validate_radio_settings(settings: &RadioSettings, recovery_override: bool) -> Result<(), RadioSettingsError> {
    let ssid = &settings.ssid;
    if ssid.trim().is_empty() || ssid.len() > 32 || ssid.chars().any(forbidden) {
        return Err(RadioSettingsError::Ssid);
    }
    let pass = &settings.passphrase;
    if settings.wpa2 && (!(8..=63).contains(&pass.len()) || !pass.bytes().all(|b| (0x20..=0x7E).contains(&b))) {
        return Err(RadioSettingsError::Passphrase);
    }
    if !settings.wpa2 && !pass.is_empty() {
        return Err(RadioSettingsError::UnexpectedPassphrase);
    }
    if let Some(channel) = settings.channel {
        let supported = matches!(channel, 1..=14)
            || (matches!(channel, 36..=64 | 100..=144) && channel % 4 == 0)
            || (matches!(channel, 149..=165) && channel % 4 == 1);
        if !supported {
            return Err(RadioSettingsError::Channel);
        }
    }
    if sanitize_device_name(&settings.bluetooth_name).as_ref() != Some(&settings.bluetooth_name) {
        return Err(RadioSettingsError::BluetoothName);
    }
    if !settings.wifi_enabled && !settings.ssh_enabled && !recovery_override {
        return Err(RadioSettingsError::Lockout);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_names_are_stripped_bounded_and_fall_back() {
        assert_eq!(sanitize_device_name("  My\r\n Car\u{202E}\0 ").as_deref(), Some("My Car"));
        assert_eq!(sanitize_device_name(&"é".repeat(40)).unwrap(), "é".repeat(16));
        assert_eq!(sanitize_device_name(" \n\t"), None);

        let dir = persist_file::test_dir("name");
        let path = dir.join(DEVICE_NAME_FILE_NAME);
        assert_eq!(load_device_name(&path, "CatPlay"), "CatPlay");
        store_device_name(&path, "Kitten").unwrap();
        assert_eq!(load_device_name(&path, "CatPlay"), "Kitten");
        assert!(store_device_name(&path, "a\nb").is_err());
        assert!(store_device_name(&path, "").is_err());
        std::fs::write(&path, "\n").unwrap();
        assert_eq!(load_device_name(&path, "CatPlay"), "CatPlay");
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn settings() -> RadioSettings {
        RadioSettings {
            wifi_enabled: true,
            ssid: "CatPlay".into(),
            passphrase: "12345678".into(),
            wpa2: true,
            channel: Some(48),
            bluetooth_enabled: true,
            bluetooth_name: "CatPlay".into(),
            ssh_enabled: false,
        }
    }

    #[test]
    fn open_network_rejects_a_passphrase() {
        let mut s = settings();
        s.wpa2 = false;
        assert_eq!(validate_radio_settings(&s, false), Err(RadioSettingsError::UnexpectedPassphrase));
        s.passphrase.clear();
        assert_eq!(validate_radio_settings(&s, false), Ok(()));
    }

    #[test]
    fn radio_settings_are_validated_with_anti_lockout() {
        let check = |edit: fn(&mut RadioSettings), recovery| {
            let mut s = settings();
            edit(&mut s);
            validate_radio_settings(&s, recovery)
        };
        assert_eq!(check(|_| {}, false), Ok(()));
        assert_eq!(check(|s| s.ssid.clear(), true), Err(RadioSettingsError::Ssid));
        assert_eq!(check(|s| s.ssid = "x".repeat(33), false), Err(RadioSettingsError::Ssid));
        assert_eq!(check(|s| s.ssid = "a\nwpa=0".into(), false), Err(RadioSettingsError::Ssid));
        assert_eq!(check(|s| s.passphrase = "1234567".into(), false), Err(RadioSettingsError::Passphrase));
        assert_eq!(check(|s| s.passphrase = "x".repeat(64), false), Err(RadioSettingsError::Passphrase));
        assert_eq!(check(|s| s.passphrase = "x".repeat(63), false), Ok(()));
        assert_eq!(check(|s| s.passphrase = "1234\n5678".into(), false), Err(RadioSettingsError::Passphrase));
        assert_eq!(check(|s| s.channel = Some(50), false), Err(RadioSettingsError::Channel));
        assert_eq!(check(|s| s.channel = Some(149), false), Ok(()));
        assert_eq!(check(|s| s.bluetooth_name.clear(), false), Err(RadioSettingsError::BluetoothName));
        assert_eq!(check(|s| s.wifi_enabled = false, false), Err(RadioSettingsError::Lockout));
        assert_eq!(check(|s| s.wifi_enabled = false, true), Ok(()));
        assert_eq!(
            check(|s| { s.wifi_enabled = false; s.ssh_enabled = true; }, false),
            Ok(())
        );
    }
}
