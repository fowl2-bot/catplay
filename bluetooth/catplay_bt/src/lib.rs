#![allow(unused)]

#[cfg(target_os = "linux")]
mod backend;
#[cfg(target_os = "linux")]
mod bluez_manager;
#[cfg(target_os = "linux")]
mod bluez_pin_agent;
#[cfg(target_os = "linux")]
mod hci_mgmt;
#[cfg(target_os = "linux")]
mod hci_socket;
#[cfg(target_os = "linux")]
mod iap2;
#[cfg(target_os = "linux")]
mod kernel;
#[cfg(target_os = "linux")]
mod metrics;
#[cfg(target_os = "linux")]
mod rfcomm_helper;

#[cfg(target_os = "linux")]
pub use backend::*;
#[cfg(target_os = "linux")]
pub use kernel::controller::{Controller as KernelController, ControllerHandle as KernelControllerHandle};
#[cfg(target_os = "linux")]
pub use kernel::pairing::PairingMode;
#[cfg(target_os = "linux")]
pub use bluez_manager::*;
#[cfg(target_os = "linux")]
pub use bluez_pin_agent::*;
#[cfg(target_os = "linux")]
pub use hci_mgmt::*;
#[cfg(target_os = "linux")]
pub use hci_socket::*;
#[cfg(target_os = "linux")]
pub use iap2::*;
#[cfg(target_os = "linux")]
pub use metrics::*;
#[cfg(target_os = "linux")]
pub use rfcomm_helper::*;

#[cfg(any(windows, test))]
mod windows_profile;
#[cfg(any(windows, test))]
pub mod windows_pairing;
#[cfg(windows)]
mod winrt;
#[cfg(windows)]
pub use winrt::*;

pub const IAP_SERVER_UUID: &str = "00000000-deca-fade-deca-deafdecacaff";
pub const IAP_CLIENT_UUID: &str = "00000000-deca-fade-deca-deafdecacafe";

