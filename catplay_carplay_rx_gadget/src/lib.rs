#[cfg(feature = "usb-host")]
mod carkit_stream;
#[cfg(feature = "usb-host")]
pub use carkit_stream::CarkitStream;
mod iap2_session;
pub mod location;
#[cfg(feature = "usb")]
mod server;
mod server_wireless;
mod wireless_identity;

pub use iap2_session::*;
pub use location::{GprmcStatus, LocationError, SyntheticGnssFix};
#[cfg(feature = "usb")]
pub use server::*;
pub use server_wireless::*;
pub use wireless_identity::*;

#[cfg(any(windows, target_os = "linux", test))]
mod shared_activation;
#[cfg(any(windows, target_os = "linux"))]
mod shared_wireless;
#[cfg(any(windows, target_os = "linux"))]
pub use shared_wireless::*;
#[cfg(all(feature = "usb-host", target_os = "linux"))]
mod host_ncm_linux;
#[cfg(all(feature = "usb-host", target_os = "linux"))]
pub use host_ncm_linux::{HostNcmInterface, HostUsbAttachment, resolve_host_ncm, resolve_paired_host_ncm};

#[cfg(all(feature = "usb-host-system-mux", target_os = "linux"))]
mod host_system_mux;
#[cfg(all(feature = "usb-host-system-mux", target_os = "linux"))]
pub use host_system_mux::{BoundHostCarkit, BoundHostIap2, SystemMux, HostCarkitStream};

#[cfg(all(feature = "usb-host-system-mux", target_os = "linux"))]
mod host_projection;
