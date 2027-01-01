use std::{error::Error, fs, time::Instant};

use crate::{AppConfig, CarPlayOutputManager, HomeKitManager, MfiManager};
// use catplay_iap2_usb_gadget::gadget::GadgetHelper;
use catplay_util::{EventReconciler, EventSleeper};
use tokio::signal;

fn parse_config(path: String) -> Result<AppConfig, String> {
    let config_str: String = fs::read_to_string(path).map_err(|err| format!("Failed to read config file: {}", err))?;
    let config: AppConfig = AppConfig::parse(&config_str).map_err(|err| format!("Failed to parse config file: {}", err))?;
    Ok(config)
}

pub struct Main {
    status: crate::status::RuntimeStatus,
    snapshot_exporter: Option<crate::status_export::RuntimeSnapshotPublisher>,
    // usb: Option<UsbInputManager>,
    // usb_out: Option<UsbOutputManager>,
    // bt: Option<BluetoothManager>,
    // wifi: Option<WifiManager>,
    mfi: Option<MfiManager>,
    // airplay: Option<AirPlayManager>,
    homekit: Option<HomeKitManager>,
    // input: Option<CarPlayInputManager>,
    output: Option<CarPlayOutputManager>,
}

async fn wait_forever() -> Result<(), Box<dyn Error>> {
    signal::ctrl_c().await.expect("failed to listen for event");
    unsafe {
        libc::close(0);
    }

    Ok(())
}

/// Disabled by default. Only an exact explicit opt-in may publish snapshots.
/// The IPC directory is always fixed by the integrator, never user-supplied.
fn snapshot_opt_in(value: Option<&str>) -> Result<bool, &'static str> {
    match value {
        None => Ok(false),
        Some("1") => Ok(true),
        _ => Err("CATPLAY_PRIVATE_SNAPSHOT_EXPORT must be unset or exactly 1"),
    }
}

impl Main {
    pub async fn start() -> Result<Main, Box<dyn Error>> {
        let local = parse_config("./c2a.toml".into()).map(|config| (config, "./c2a.toml"));
        let packaged = parse_config("/etc/catplay/catplay.conf".into()).map(|config| (config, "/etc/catplay/catplay.conf"));
        let (config, source) = local.or(packaged)?;
        crate::layout_config::set_source(std::path::Path::new(source));

        // Validate explicit opt-in before any hardware manager start.
        let requested = match std::env::var("CATPLAY_PRIVATE_SNAPSHOT_EXPORT") {
            Err(std::env::VarError::NotPresent) => None,
            Ok(value) => Some(value),
            Err(_) => return Err("CATPLAY_PRIVATE_SNAPSHOT_EXPORT contains invalid Unicode".into()),
        };
        let export_enabled = snapshot_opt_in(requested.as_deref())?;

        // if let Err(_err) = GadgetHelper::cleanup_once() {
        //     error!("Failed to clean up gadgets, continuing anyway");
        // }

        // GadgetHelper::cleanup_once()?;

        let mut mfi = MfiManager::new();
        mfi.start(&config)?;

        let mut homekit = HomeKitManager::default();
        homekit.start(&config, &mfi)?;

        let status = crate::status::RuntimeStatus::new();
        // Enabled only when explicitly configured. Supervisor must first
        // prepare /run/catplay, owned by the producer UID, mode 0700.
        // No user-supplied paths, dedicated tasks or web listeners.
        let snapshot_exporter = if export_enabled {
            Some(crate::status_export::RuntimeSnapshotPublisher::new(
                status.reader(),
                "/run/catplay",
                Instant::now(),
            )?)
        } else {
            None
        };

        let mut output = CarPlayOutputManager::new_with_status(status.publisher());
        output.start(&config, &mfi, &homekit)?;

        Ok(Main {
            status,
            snapshot_exporter,
            mfi: Some(mfi),
            homekit: Some(homekit),
            // input: Some(input),
            output: Some(output),
        })
    }

    /// Read-only capability for an embedding dashboard consumer. No listener is started.
    pub fn status_reader(&self) -> crate::status::StatusReader {
        self.status.reader()
    }

    pub async fn do_loop(&mut self) -> Result<(), Box<dyn Error>> {
        loop {
            let output = self.output.as_mut().unwrap();
            let _ = output.reconcile().await;
            self.status.heartbeat();
            if let Some(publisher) = self.snapshot_exporter.as_mut() {
                publisher.tick(Instant::now());
            }
            output.sleep().await;
        }

        #[allow(unreachable_code)]
        wait_forever().await?;
    }
}

#[cfg(test)]
mod tests {
    use super::snapshot_opt_in;
    #[test]
    fn private_export_defaults_off_and_requires_exact_opt_in() {
        assert!(!snapshot_opt_in(None).unwrap());
        assert!(snapshot_opt_in(Some("1")).unwrap());
        for invalid in ["", "0", "true", "yes", "2", "/tmp/ipc", "1 "] {
            assert!(snapshot_opt_in(Some(invalid)).is_err());
        }
    }
}
