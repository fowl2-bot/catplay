use catplay_carplay::device_settings::{RadioSettings, RadioSettingsError, validate_radio_settings};
use serde::Deserialize;

#[derive(Debug, Deserialize, Default, Clone)]
pub struct AppConfig {
    pub debug: bool,
    pub persist_dir: Option<String>,
    #[serde(default)]
    pub headunit_video_profiles: crate::headunit_video_profile::HeadUnitVideoProfiles,
    /// Raw `[split_screen]` table, read by [`crate::split_screen::config_from`].
    /// Untyped so that a bad value disables the split instead of failing startup.
    #[serde(default)]
    pub split_screen: Option<toml::Value>,

    pub mfi: MfiConfig,
    pub bluetooth: BluetoothConfig,

    pub wifi: WifiConfig,
    pub wifi_network: WifiNetwork,

    pub gadget: GadgetConfig,
}

// MFI start

#[derive(Debug, Deserialize, Default, Clone)]
pub struct MfiConfig {
    pub server: Option<MfiConfigServer>,
    pub client: Option<MfiConfigClient>,
    pub i2c: Option<MfiConfigI2C>,
    pub selftest: bool,
}

#[derive(Debug, Deserialize, Default, Clone)]
pub struct MfiConfigServer {
    pub enabled: bool,
    pub bind: String,
}

#[derive(Debug, Deserialize, Default, Clone)]
pub struct MfiConfigClient {
    pub remote: String,
}

#[derive(Debug, Deserialize, Default, Clone)]
pub struct MfiConfigI2C {
    pub bus_offset: u32,
    pub dev_addr: u8,
    pub timeout_ms: u64,
}

// Bluetooth start

#[derive(Debug, Deserialize, Default, Clone)]
pub struct BluetoothConfig {
    pub enabled: bool,
    pub device: String,
    pub name: String,
}

// Wifi start

#[derive(Debug, Deserialize, Default, Clone)]
pub struct WifiConfig {
    pub enabled: bool,
    pub device: String,
}

#[derive(Debug, Deserialize, Default, Clone)]
pub struct WifiNetwork {
    pub ssid: String,
    pub password: String,
    pub wpa: bool,
    pub channel: Option<u8>,
}

// Gadget start

#[derive(Debug, Deserialize, Default, Clone)]
pub struct GadgetConfig {
    pub enabled: bool,
    pub pinned: bool,
    pub udc_car: Option<String>,
    pub udc_extra: Option<String>,
}

impl AppConfig {
    /// Parse a `catplay.conf` / `c2a.toml` document.
    ///
    /// Upstream v0.40.0 replaced the serde derive with a hand parser on the
    /// `boml` crate. This fork keeps the serde/`toml` derive because it also
    /// decodes the nested `headunit_video_profiles` tables
    /// ([`crate::headunit_video_profile::HeadUnitVideoProfiles`]) and builds
    /// from the offline crate cache; this entry point keeps upstream's API.
    pub fn parse(input: &str) -> Result<Self, String> {
        toml::from_str(input).map_err(|err| format!("invalid TOML: {err}"))
    }
}

/// Checks the radio settings of a candidate configuration before it is saved.
/// Deliberately not part of [`AppConfig::parse`]: an existing or packaged
/// configuration must keep loading. SSH state is not in `AppConfig`, so the
/// caller supplies it for the lockout rule.
pub fn validate_radio_config(config: &AppConfig, ssh_enabled: bool, recovery_override: bool) -> Result<(), RadioSettingsError> {
    let network = &config.wifi_network;
    validate_radio_settings(
        &RadioSettings {
            wifi_enabled: config.wifi.enabled,
            ssid: network.ssid.clone(),
            passphrase: network.password.clone(),
            wpa2: network.wpa,
            channel: network.channel,
            bluetooth_enabled: config.bluetooth.enabled,
            bluetooth_name: config.bluetooth.name.clone(),
            ssh_enabled,
        },
        recovery_override,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // Packaged output of the firmware formatter that writes /etc/catplay/catplay.conf
    // (catplay-firmware meta-carlinkit/recipes-bsp/carlinkit-otalib/src/boot/catplay/
    // catplay_formatter.rs, `format_catplay`). The values are that formatter test's
    // documented sample inputs; the per-board runtime values are supplied at boot.
    const PACKAGED_CATPLAY_CONF: &str = r#"debug = true
persist_dir = "/persist/"

[mfi]
selftest = false

[mfi.i2c]
bus_offset = 0
dev_addr = 0x10
timeout_ms = 1000

[mfi.server]
enabled = true
bind = "0.0.0.0:9000"

[bluetooth]
enabled = false
device = "hci0"
name = "name"

[wifi]
enabled = false
device = "wlan0"

[wifi_network]
ssid = "ssid"
password = "pass"
wpa = true
channel = 48

[gadget]
enabled = true
pinned = false
udc_car = "udc"
"#;

    fn parse_packaged(conf: &str) -> AppConfig {
        toml::from_str(conf).expect("packaged catplay.conf must parse into AppConfig")
    }

    #[test]
    fn candidate_radio_config_is_validated_only_on_request() {
        let mut config = parse_packaged(PACKAGED_CATPLAY_CONF);
        assert_eq!(validate_radio_config(&config, true, false), Err(RadioSettingsError::Passphrase));

        config.wifi_network.password = "long enough".into();
        assert_eq!(validate_radio_config(&config, true, false), Ok(()));
        // The packaged sample has Wi-Fi off, so SSH must stay reachable.
        assert_eq!(validate_radio_config(&config, false, false), Err(RadioSettingsError::Lockout));
        assert_eq!(validate_radio_config(&config, false, true), Ok(()));
    }

    #[test]
    fn packaged_catplay_conf_parses_into_app_config() {
        let config = parse_packaged(PACKAGED_CATPLAY_CONF);

        assert!(config.debug);
        assert_eq!(config.persist_dir.as_deref(), Some("/persist/"));

        assert!(!config.mfi.selftest);
        let i2c = config
            .mfi
            .i2c
            .as_ref()
            .expect("packaged config has [mfi.i2c]");
        assert_eq!(i2c.bus_offset, 0);
        assert_eq!(i2c.dev_addr, 0x10);
        assert_eq!(i2c.timeout_ms, 1000);
        let server = config
            .mfi
            .server
            .as_ref()
            .expect("packaged config has [mfi.server]");
        assert!(server.enabled);
        assert_eq!(server.bind, "0.0.0.0:9000");
        assert!(config.mfi.client.is_none());

        assert!(!config.bluetooth.enabled);
        assert_eq!(config.bluetooth.device, "hci0");
        assert_eq!(config.bluetooth.name, "name");

        assert!(!config.wifi.enabled);
        assert_eq!(config.wifi.device, "wlan0");
        assert_eq!(config.wifi_network.ssid, "ssid");
        assert_eq!(config.wifi_network.password, "pass");
        assert!(config.wifi_network.wpa);
        assert_eq!(config.wifi_network.channel, Some(48));

        assert!(config.gadget.enabled);
        assert!(!config.gadget.pinned, "packaged formatter writes pinned = false");
        assert_eq!(config.gadget.udc_car.as_deref(), Some("udc"));
        assert!(config.gadget.udc_extra.is_none());
    }

    #[test]
    fn packaged_yunlian_catplay_conf_keeps_loopback_mfi_server() {
        // Yunlian selects the loopback signer bind and may omit the wifi channel
        // (catplay_formatter.rs `yunlian_local_signing_endpoint_preserves_other_config`).
        let conf = PACKAGED_CATPLAY_CONF
            .replace("bind = \"0.0.0.0:9000\"", "bind = \"127.0.0.1:9000\"")
            .replace("channel = 48\n", "");
        let config = parse_packaged(&conf);

        let server = config
            .mfi
            .server
            .as_ref()
            .expect("packaged config has [mfi.server]");
        assert_eq!(server.bind, "127.0.0.1:9000");
        assert_eq!(config.wifi_network.channel, None);
    }

    #[test]
    fn decodes_carlinkit_otalib_config() {
        // Keep this sample in sync with carlinkit_otalib's catplay_formatter::format_catplay.
        let input = r#"debug = true
persist_dir = "/persist/"

[mfi]
selftest = false

[mfi.i2c]
bus_offset = 0
dev_addr = 0x10
timeout_ms = 1000

[mfi.server]
enabled = true
bind = "0.0.0.0:9000"

[bluetooth]
enabled = false
device = "hci0"
name = "name"

[wifi]
enabled = false
device = "wlan0"

[wifi_network]
ssid = "ssid"
password = "pass"
wpa = true
channel = 48

[gadget]
enabled = true
pinned = false
udc_car = "udc"
"#;
        let config = AppConfig::parse(input).unwrap();
        assert!(config.debug);
        assert_eq!(config.persist_dir.as_deref(), Some("/persist/"));

        assert!(!config.mfi.selftest);
        assert!(config.mfi.client.is_none());
        let i2c = config.mfi.i2c.unwrap();
        assert_eq!(i2c.bus_offset, 0);
        assert_eq!(i2c.dev_addr, 0x10);
        assert_eq!(i2c.timeout_ms, 1000);
        let server = config.mfi.server.unwrap();
        assert!(server.enabled);
        assert_eq!(server.bind, "0.0.0.0:9000");

        assert!(!config.bluetooth.enabled);
        assert_eq!(config.bluetooth.device, "hci0");
        assert_eq!(config.bluetooth.name, "name");
        assert!(!config.wifi.enabled);
        assert_eq!(config.wifi.device, "wlan0");
        assert_eq!(config.wifi_network.ssid, "ssid");
        assert_eq!(config.wifi_network.password, "pass");
        assert!(config.wifi_network.wpa);
        assert_eq!(config.wifi_network.channel, Some(48));

        assert!(config.gadget.enabled);
        assert!(!config.gadget.pinned);
        assert_eq!(config.gadget.udc_car.as_deref(), Some("udc"));
        assert!(config.gadget.udc_extra.is_none());
    }
}
