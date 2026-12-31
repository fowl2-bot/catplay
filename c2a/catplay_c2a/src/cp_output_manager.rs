use std::{error::Error, path::PathBuf};

use log::info;

use crate::{AppConfig, HomeKitManager, MfiManager, ProdGadget, ProdGadgetConfig};
use catplay_carplay::device_settings::{DEVICE_NAME_FILE_NAME, load_device_name};
use catplay_util::{EventReconciler, EventSleeper, Reconciler};

#[derive(EventSleeper, EventReconciler)]
#[reconcile_error[()]]
pub struct CarPlayOutputManager {
    enabled: bool,
    status: Option<crate::status::StatusPublisher>,
    #[sleep]
    #[reconcile]
    gadget_manager: Option<Reconciler<ProdGadget>>,
}

impl CarPlayOutputManager {
    pub fn new() -> Self {
        Self {
            enabled: false,
            status: None,
            gadget_manager: None,
        }
    }

    pub(crate) fn new_with_status(status: crate::status::StatusPublisher) -> Self {
        Self {
            status: Some(status),
            ..Self::new()
        }
    }

    pub fn start(&mut self, config: &AppConfig, _mfi: &MfiManager, homekit: &HomeKitManager) -> Result<(), Box<dyn Error>> {
        let gadget = &config.gadget;
        if !gadget.enabled {
            if let Some(status) = self.status.as_ref() {
                status.disabled();
            }
            info!("Gadget manager is disabled");
            return Ok(());
        }

        info!("Creating GadgetManager output!!!");

        let config = config.clone();
        let persist_dir = config.persist_dir.map(PathBuf::from);
        let bt_cache_file = persist_dir
            .as_ref()
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "persist_dir is required for bluetooth last-connect cache",
                )
            })?
            .join("catplay_last_connect.txt");
        // A user-chosen name takes effect here, at the next start.
        let bt_name = match persist_dir.as_ref() {
            Some(dir) => load_device_name(&dir.join(DEVICE_NAME_FILE_NAME), &config.bluetooth.name),
            None => config.bluetooth.name,
        };
        let cfg = ProdGadgetConfig {
            homekit_rx: homekit.homekit_rx.clone().unwrap(),
            homekit_tx: homekit.homekit_tx.clone().unwrap(),
            mfi: Some(_mfi.get_device()),
            udc_tx: config.gadget.udc_car,
            udc_rx: config.gadget.udc_extra,
            bt_name,
            hci: config.bluetooth.device,
            iface: config.wifi.device,
            wpa: config.wifi_network.wpa,
            ssid: config.wifi_network.ssid,
            channel: config.wifi_network.channel,
            passphrase: config.wifi_network.password,
            bt_cache_file: bt_cache_file.to_str().expect("corrupted file path").into(),
            persist_dir,
            headunit_video_profiles: config.headunit_video_profiles.clone(),
        };
        let g = ProdGadget::new_with_status(cfg, self.status.clone());
        info!("GadgetManager output configured");

        self.gadget_manager = Some(g);
        self.enabled = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::{Path, PathBuf},
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    use catplay_hap::HomekitStorageFile;

    use super::*;
    use crate::{
        GadgetConfig, MfiConfig, MfiConfigClient,
        status::{LinkState, RuntimeStatus},
    };

    /// The remote signer address is only validated as loopback at
    /// construction; nothing connects to it while the output manager starts.
    const CLIENT: &str = "127.0.0.1:1";

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "catplay-cp-output-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn config(gadget_enabled: bool, persist_dir: Option<&Path>) -> AppConfig {
        AppConfig {
            persist_dir: persist_dir.map(|dir| dir.to_string_lossy().into_owned()),
            mfi: MfiConfig {
                client: Some(MfiConfigClient { remote: CLIENT.into() }),
                ..Default::default()
            },
            gadget: GadgetConfig {
                enabled: gadget_enabled,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// In-memory HomeKit storage: no files, pairing state or hardware.
    fn started_homekit() -> HomeKitManager {
        HomeKitManager {
            homekit_tx: Some(HomekitStorageFile::memory()),
            homekit_rx: Some(HomekitStorageFile::memory()),
        }
    }

    #[test]
    fn disabled_gadget_returns_ok_without_a_gadget_manager() {
        // The disabled check precedes the persist_dir requirement: the default
        // config has no persist_dir and must still succeed.
        let mut manager = CarPlayOutputManager::new();

        manager
            .start(&config(false, None), &MfiManager::new(), &HomeKitManager::default())
            .unwrap();

        assert!(!manager.enabled);
        assert!(manager.gadget_manager.is_none());
    }

    #[test]
    fn disabled_gadget_publishes_unavailable_transport_status() {
        let runtime = RuntimeStatus::new();
        let reader = runtime.reader();
        let mut manager = CarPlayOutputManager::new_with_status(runtime.publisher());

        manager
            .start(&config(false, None), &MfiManager::new(), &HomeKitManager::default())
            .unwrap();

        let read = reader.read(Duration::from_secs(5));
        assert_eq!(read.snapshot.links.car_usb, LinkState::Unavailable);
        assert_eq!(read.snapshot.links.phone_session, LinkState::Unavailable);
        assert!(!manager.enabled);
        assert!(manager.gadget_manager.is_none());
    }

    #[test]
    fn enabled_gadget_without_persist_dir_is_invalid_input() {
        let mut manager = CarPlayOutputManager::new();

        let err = manager
            .start(&config(true, None), &MfiManager::new(), &HomeKitManager::default())
            .unwrap_err();

        assert_eq!(err.to_string(), "persist_dir is required for bluetooth last-connect cache");
        assert!(!manager.enabled);
        assert!(manager.gadget_manager.is_none());
    }

    #[test]
    fn enabled_gadget_with_started_dependencies_creates_gadget_manager() {
        let dir = TempDir::new("enabled");
        let config = config(true, Some(dir.path()));
        let mut mfi = MfiManager::new();
        mfi.start(&config).unwrap();
        let homekit = started_homekit();
        let runtime = RuntimeStatus::new();
        let reader = runtime.reader();
        let mut manager = CarPlayOutputManager::new_with_status(runtime.publisher());

        manager.start(&config, &mfi, &homekit).unwrap();

        assert!(manager.enabled);
        assert!(manager.gadget_manager.is_some());
        // A successful start must not report the transport as disabled.
        let read = reader.read(Duration::from_secs(5));
        assert_eq!(read.snapshot.links.car_usb, LinkState::Unknown);
    }
}
