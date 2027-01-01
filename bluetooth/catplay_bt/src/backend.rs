//! Process-wide explicit Bluetooth backend selection. Never fall back to
//! BlueZ after opting into direct kernel management.
use crate::{
    BluezManager,
    kernel::{
        controller::ControllerHandle,
        mgmt::{self, Management},
    },
};
use macaddr::MacAddr6;
use serde::Serialize;
use std::{
    collections::HashMap,
    io,
    sync::{Mutex, OnceLock},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BluetoothBackend {
    Bluez,
    Kernel,
}

fn parse_backend(value: Option<&str>) -> io::Result<BluetoothBackend> {
    match value {
        None | Some("bluez") => Ok(BluetoothBackend::Bluez),
        Some("kernel") => Ok(BluetoothBackend::Kernel),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "CATPLAY_BT_BACKEND must be bluez or kernel",
        )),
    }
}

pub fn configured_backend() -> io::Result<BluetoothBackend> {
    match std::env::var("CATPLAY_BT_BACKEND") {
        Ok(value) => parse_backend(Some(&value)),
        Err(std::env::VarError::NotPresent) => parse_backend(None),
        Err(_) => Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid CATPLAY_BT_BACKEND")),
    }
}

fn owners() -> &'static Mutex<HashMap<String, ControllerHandle>> {
    static OWNERS: OnceLock<Mutex<HashMap<String, ControllerHandle>>> = OnceLock::new();
    OWNERS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn register_kernel_owner(adapter: &str, handle: ControllerHandle) -> io::Result<()> {
    let mut owners = owners().lock().unwrap();
    owners.retain(|_, owner| owner.active());
    if owners.contains_key(adapter) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "kernel Bluetooth owner already registered",
        ));
    }
    owners.insert(adapter.to_owned(), handle);
    Ok(())
}

pub fn kernel_owner(adapter: &str) -> Option<ControllerHandle> {
    let mut owners = owners().lock().unwrap();
    owners.retain(|_, owner| owner.active());
    owners.get(adapter).cloned()
}

pub fn require_kernel_owner(adapter: &str) -> io::Result<ControllerHandle> {
    kernel_owner(adapter).ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "kernel Bluetooth owner not ready"))
}

/// A read-only query is allowed before the controller service starts.
pub async fn kernel_address(adapter: &str) -> io::Result<MacAddr6> {
    if let Some(owner) = kernel_owner(adapter) {
        return Ok(owner.address());
    }
    Ok(Management::new(mgmt::parse_adapter(adapter)?)?
        .info()
        .await?
        .address)
}

pub async fn disconnect_peer(adapter: &str, peer: MacAddr6) -> io::Result<()> {
    match configured_backend()? {
        BluetoothBackend::Bluez => BluezManager::new()
            .disconnect_peer(adapter, peer)
            .await
            .map_err(io::Error::other),
        BluetoothBackend::Kernel => require_kernel_owner(adapter)?.disconnect(peer).await,
    }
}

/// Paired devices with names and link state. `None` on the kernel backend,
/// which has no device database to ask.
pub async fn paired_devices(adapter: &str) -> io::Result<Option<Vec<crate::PairedDevice>>> {
    match configured_backend()? {
        BluetoothBackend::Bluez => BluezManager::new()
            .paired_devices(adapter)
            .await
            .map(Some)
            .map_err(io::Error::other),
        BluetoothBackend::Kernel => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn defaults_to_bluez_and_unknown_selection_fails_closed() {
        assert_eq!(parse_backend(None).unwrap(), BluetoothBackend::Bluez);
        assert_eq!(parse_backend(Some("bluez")).unwrap(), BluetoothBackend::Bluez);
        assert_eq!(parse_backend(Some("kernel")).unwrap(), BluetoothBackend::Kernel);
        for value in ["", "auto", "Kernel", "kernel "] {
            assert!(parse_backend(Some(value)).is_err());
        }
    }
}
