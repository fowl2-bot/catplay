//! Read-only network interface queries for CarPlay transports.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{find_mac_address, is_iface_running, is_mdns_v6_stable};

#[cfg(any(windows, test))]
mod adapter;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{adapter_id, find_mac_address, is_iface_running, is_mdns_v6_stable, local_addresses, wifi_direct_adapters, uniquely_owns_ipv4, WifiDirectAdapter};

#[cfg(not(any(target_os = "linux", windows)))]
mod unsupported {
    use std::io;

    pub fn find_mac_address(_: &str) -> io::Result<macaddr::MacAddr6> {
        Err(unavailable())
    }

    pub fn is_iface_running(_: &str) -> io::Result<bool> {
        Err(unavailable())
    }

    pub fn is_mdns_v6_stable(_: &str) -> io::Result<()> {
        Err(unavailable())
    }

    fn unavailable() -> io::Error {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "network interface queries are unavailable on this platform",
        )
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
pub use unsupported::{find_mac_address, is_iface_running, is_mdns_v6_stable};
