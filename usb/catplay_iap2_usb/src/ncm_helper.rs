use std::{
    fs::{self},
    io::{self, ErrorKind},
    path::Path,
    process::Command,
    thread::sleep,
    time::Duration,
};

use log::debug;
use macaddr::MacAddr6;

use crate::{GadgetError, GadgetResult};

pub struct NcmHelper(());

/// One initial attempt plus `retries` subsequent attempts. Only wait
/// *between* failed attempts, never after success or the final failure.
fn retry_with_sleep<T, E, F: FnMut() -> Result<T, E>>(
    interval: Duration,
    retries: usize,
    mut callback: F,
    mut pause: impl FnMut(Duration),
) -> Result<T, E> {
    let mut result = callback();
    for _ in 0..retries {
        if result.is_ok() {
            break;
        }
        pause(interval);
        result = callback();
    }
    result
}

fn retry<T, E, F: Fn() -> Result<T, E>>(interval: Duration, retries: usize, callback: F) -> Result<T, E> {
    retry_with_sleep(interval, retries, callback, sleep)
}

impl NcmHelper {
    pub const CDC_NCM_RETRY_INTERVAL: Duration = Duration::from_millis(10);
    pub const CDC_NCM_RETRIES: usize = 100;

    pub const LINK_LOCAL_IP_PHONE: &str = "fe80::1234:5678:9abc:def0/64";
    pub const LINK_LOCAL_IP_CAR: &str = "fe80::1234:5678:9abc:def1/64";

    pub const LINK_LOCAL_IP_PHONE_RAW: &str = "fe80::1234:5678:9abc:def0";
    pub const LINK_LOCAL_IP_CAR_RAW: &str = "fe80::1234:5678:9abc:def1";

    pub fn release_from_network_manager(interface: &str) -> GadgetResult<()> {
        let status = match Command::new("nmcli")
            .args(["device", "set", interface, "managed", "no"])
            .status()
        {
            Ok(status) => status,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.into()),
        };

        if !status.success() {
            return Err(GadgetError::FailedIpLinkSetup(format!(
                "NetworkManager refused to release interface {interface}"
            )));
        }

        Ok(())
    }

    pub fn set_interface_ip(interface: &str, ip: &str) -> GadgetResult<()> {
        debug!("IP for {} is being set to {}", interface, ip);

        let status = Command::new("/sbin/ip")
            .args(["addr", "flush", "dev", interface])
            .status()?;
        if !status.success() {
            return Err(GadgetError::FailedIpLinkSetup("ip addr flush failed".into()));
        }

        let status = Command::new("/sbin/ip")
            .args(["addr", "replace", ip, "dev", interface])
            .status()?;
        if !status.success() {
            return Err(GadgetError::FailedIpLinkSetup("ip addr replace failed".into()));
        }

        let status = Command::new("/sbin/ip")
            .args(["link", "set", interface, "up"])
            .status()?;
        if !status.success() {
            return Err(GadgetError::FailedIpLinkSetup("ip link set up failed".into()));
        }

        Ok(())
    }

    pub fn disable_interface(interface: &str) -> GadgetResult<()> {
        debug!("NCM interface {} is being disabled", interface);

        let status = Command::new("/sbin/ip")
            .args(["link", "set", interface, "down"])
            .status()?;

        if !status.success() {
            return Err(GadgetError::FailedIpLinkSetup("ip link set down failed".into()));
        }

        Ok(())
    }

    pub fn set_ipv6_param(interface: &str, param_type: &str, param: &str, val: &str) -> GadgetResult<()> {
        if fs::metadata(Path::new("/proc/sys/net/ipv6").join(param_type))?.is_dir() {
            let target = Path::new("/proc/sys/net/ipv6")
                .join(param_type)
                .join(interface)
                .join(param);
            if target.exists() {
                fs::write(target, val.as_bytes())?;
            } else {
                debug!("Unsupported IPv6 {param_type} param {param}");
            }
        } else {
            debug!("IPv6 is not available on this system, cannot set param {param} to {val}");
        }

        Ok(())
    }

    pub fn configure_for_carplay(interface: &str, ip: &str) -> GadgetResult<()> {
        Self::disable_ipv6_ra(interface)?;
        Self::disable_ipv6_dad(interface)?;
        Self::fix_ipv6_neigh_timeouts(interface)?;
        Self::set_interface_ip(interface, ip)
    }

    pub fn disable_ipv6_ra(interface: &str) -> GadgetResult<()> {
        Self::set_ipv6_param(interface, "conf", "accept_ra", "0")?;
        Self::set_ipv6_param(interface, "conf", "autoconf", "0")?;
        Self::set_ipv6_param(interface, "conf", "router_solicitations", "0")
    }

    pub fn disable_ipv6_dad(interface: &str) -> GadgetResult<()> {
        Self::set_ipv6_param(interface, "conf", "addr_gen_mode", "1")?;
        Self::set_ipv6_param(interface, "conf", "accept_dad", "0")?;
        Self::set_ipv6_param(interface, "conf", "dad_transmits", "0")?;
        Self::set_ipv6_param(interface, "conf", "enhanced_dad", "0")?;
        Self::set_ipv6_param(interface, "conf", "optimistic_dad", "1")
    }

    pub fn fix_ipv6_neigh_timeouts(interface: &str) -> GadgetResult<()> {
        // Some weird glitch causes these to be randomly lost over cdc-ncm and without these aggressive retries, connecting to carplay-ctrl over IPv6 link-local
        // can either work instantly or continue glitching with "Timeout" for up to ~20 seconds
        Self::set_ipv6_param(interface, "neigh", "delay_first_probe_time", "0")?;
        Self::set_ipv6_param(interface, "neigh", "retrans_time_ms", "100")?;
        Self::set_ipv6_param(interface, "neigh", "mcast_solicit", "100")
    }

    /// The retry method retries callback several times in short intervals for these reasons:
    /// - the NCM kernel gadget will create a network interface asynchronously after gadget bind - soon after, but not synchronously
    /// - for operations using the interface name, it may become invalid shortly after creation, if udev decides to rename it
    ///
    /// In the second case, the name retrieval can be put inside of the callback to be retried.
    pub fn retry<T, E, F: Fn() -> Result<T, E>>(callback: F) -> Result<T, E> {
        retry(Self::CDC_NCM_RETRY_INTERVAL, Self::CDC_NCM_RETRIES, callback)
    }

    pub fn find_mac_address(ifname: &str) -> GadgetResult<MacAddr6> {
        Ok(catplay_netif::find_mac_address(ifname)?)
    }

    pub fn is_iface_running(name: &str) -> io::Result<bool> {
        catplay_netif::is_iface_running(name)
    }

    pub fn is_mdns_v6_stable(iface: &str) -> io::Result<()> {
        catplay_netif::is_mdns_v6_stable(iface)
    }
}

#[cfg(test)]
mod runtime_ncm_readiness_tests {
    use super::*;
    #[test]
    fn usb_retry_never_delays_after_success_or_exhaustion() {
        use std::cell::Cell;
        let calls = Cell::new(0);
        let pauses = Cell::new(0);
        let attempt = || {
            calls.set(calls.get() + 1);
            if calls.get() == 3 { Ok(42) } else { Err("no device") }
        };
        assert_eq!(retry_with_sleep(Duration::from_secs(1), 10, attempt, |_| {
            pauses.set(pauses.get() + 1);
        }), Ok(42));
        assert_eq!((calls.get(), pauses.get()), (3, 2));

        calls.set(0);
        pauses.set(0);
        assert_eq!(retry_with_sleep(Duration::from_secs(1), 2, || {
            calls.set(calls.get() + 1);
            Err::<(), _>("still missing")
        }, |_| pauses.set(pauses.get() + 1)), Err("still missing"));
        assert_eq!((calls.get(), pauses.get()), (3, 2));

        calls.set(0);
        pauses.set(0);
        assert_eq!(retry_with_sleep(Duration::from_secs(1), 0, || {
            calls.set(calls.get() + 1);
            Ok::<_, &str>(())
        }, |_| pauses.set(pauses.get() + 1)), Ok(()));
        assert_eq!((calls.get(), pauses.get()), (1, 0));
    }

}
