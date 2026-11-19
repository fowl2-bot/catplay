use std::{
    ffi::CString,
    fs::{self},
    io::{self, ErrorKind},
    mem::{self, zeroed},
    net::Ipv6Addr,
    os::fd::{FromRawFd, OwnedFd},
    path::Path,
    process::Command,
    thread::sleep,
    time::Duration,
};

use log::debug;
use macaddr::MacAddr6;

use crate::{GadgetError, GadgetResult};

pub struct NcmHelper(());

// All SIOCGIF* ioctls take an IFNAMSIZ-sized NUL-terminated name. Avoid
// out-of-bounds writes, accidental prefix truncation and CString panics.
fn validate_interface_name(name: &str) -> io::Result<()> {
    if name.is_empty() || name.len() >= libc::IFNAMSIZ || name.as_bytes().contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid network interface name"));
    }
    Ok(())
}

fn link_is_operational(flags: libc::c_int) -> bool {
    flags & (libc::IFF_UP | libc::IFF_RUNNING) == (libc::IFF_UP | libc::IFF_RUNNING)
}

/// Linux /proc/net/if_inet6 format: address, index, prefix, scope, flags,
/// name. A merely UP interface (or a tentative/DAD-failed IPv6 address) does
/// not yet provide a usable link-local source for CarPlay multicast.
fn has_ready_ipv6_link_local(proc_if_inet6: &str, iface: &str) -> bool {
    proc_if_inet6.lines().any(|line| {
        let fields: Vec<_> = line.split_ascii_whitespace().collect();
        if fields.len() != 6 || fields[5] != iface || fields[0].len() != 32 {
            return false;
        }
        // /proc uses packed hex IPv6 and hexadecimal scope/flags values.
        let link_local = fields[0].get(..4) == Some("fe80")
            && fields[0].bytes().all(|c| c.is_ascii_hexdigit());
        let scope = u32::from_str_radix(fields[3], 16).ok();
        let flags = u32::from_str_radix(fields[4], 16).ok();
        // 0x40 IFA_F_TENTATIVE; 0x08 IFA_F_DADFAILED.
        link_local && scope == Some(0x20)
            && flags.is_some_and(|flags| flags & (0x40 | 0x08) == 0)
    })
}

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
        use libc::{AF_INET, SIOCGIFHWADDR, SOCK_DGRAM, close, ifreq, ioctl, socket};

        validate_interface_name(ifname)?;
        // Use ioctl SIOCGIFHWADDR
        let fd = unsafe { socket(AF_INET, SOCK_DGRAM, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error())?;
        }
        let mut ifr: ifreq = unsafe { zeroed() };
        for (i, b) in ifname.as_bytes().iter().enumerate() {
            ifr.ifr_name[i] = *b as _;
        }
        let r = unsafe { ioctl(fd, SIOCGIFHWADDR as _, &mut ifr as *mut _) };
        let _ = unsafe { close(fd) };
        if r < 0 {
            return Err(io::Error::last_os_error())?;
        }

        let sa = unsafe { &ifr.ifr_ifru.ifru_hwaddr };
        let mac = MacAddr6::new(
            sa.sa_data[0] as u8,
            sa.sa_data[1] as u8,
            sa.sa_data[2] as u8,
            sa.sa_data[3] as u8,
            sa.sa_data[4] as u8,
            sa.sa_data[5] as u8,
        );
        Ok(mac)
    }

    /// Checks for `RUNNING` flag on the interface - allows filtering out interface on which `hostapd`/`wpa_supplicant` hasn't fully started yet.
    pub fn is_iface_running(name: &str) -> io::Result<bool> {
        validate_interface_name(name)?;
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let _guard = unsafe { OwnedFd::from_raw_fd(fd) };

        let mut ifr: libc::ifreq = unsafe { mem::zeroed() };
        for (dst, src) in ifr.ifr_name.iter_mut().zip(name.as_bytes()) {
            *dst = *src as _;
        }

        let ret = unsafe { libc::ioctl(fd, libc::SIOCGIFFLAGS as _, &mut ifr as *mut _) };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }

        let flags = unsafe { ifr.ifr_ifru.ifru_flags } as libc::c_int;
        Ok(link_is_operational(flags))
    }

    /// Check if link-local IPv6 address was marked as stable and Linux started allowing multicast traffic.
    pub fn is_mdns_v6_stable(iface: &str) -> io::Result<()> {
        validate_interface_name(iface)?;
        let ipv6_addresses = fs::read_to_string("/proc/net/if_inet6")?;
        if !has_ready_ipv6_link_local(&ipv6_addresses, iface) {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "no usable non-tentative IPv6 link-local address for multicast",
            ));
        }

        fn if_nametoindex(name: &str) -> io::Result<u32> {
            validate_interface_name(name)?;
            let c = CString::new(name).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid interface name")
            })?;
            let idx = unsafe { libc::if_nametoindex(c.as_ptr()) };
            if idx == 0 { Err(io::Error::last_os_error()) } else { Ok(idx) }
        }

        unsafe fn make_mdns_addr(ifindex: u32) -> libc::sockaddr_in6 {
            let mut addr: libc::sockaddr_in6 = unsafe { mem::zeroed() };

            addr.sin6_family = libc::AF_INET6 as _;
            addr.sin6_port = u16::to_be(5354);
            addr.sin6_scope_id = ifindex;

            // ff02::fb
            let ip = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0x00fb);
            addr.sin6_addr = libc::in6_addr { s6_addr: ip.octets() };

            addr
        }

        unsafe {
            let ifindex = if_nametoindex(iface)?;

            let fd = libc::socket(libc::AF_INET6, libc::SOCK_DGRAM, 0);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let _guard = OwnedFd::from_raw_fd(fd);

            let ret = libc::setsockopt(
                fd,
                libc::IPPROTO_IPV6,
                libc::IPV6_MULTICAST_IF,
                &ifindex as *const _ as *const libc::c_void,
                mem::size_of::<u32>() as _,
            );
            if ret < 0 {
                let e = io::Error::last_os_error();
                return Err(e);
            }

            let addr = make_mdns_addr(ifindex);
            let buf = [b'x'];

            let ret = libc::sendto(
                fd,
                buf.as_ptr() as *const _,
                buf.len(),
                0,
                &addr as *const _ as *const libc::sockaddr,
                mem::size_of::<libc::sockaddr_in6>() as _,
            );

            if ret < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
        }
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

    #[test]
    fn invalid_interface_names_fail_before_ioctl_or_socket_creation() {
        for name in ["", "x0123456789abcdef", "wlan0\0bad"] {
            assert_eq!(validate_interface_name(name).unwrap_err().kind(), ErrorKind::InvalidInput);
            assert!(NcmHelper::find_mac_address(name).is_err());
            assert_eq!(NcmHelper::is_iface_running(name).unwrap_err().kind(), ErrorKind::InvalidInput);
            assert_eq!(NcmHelper::is_mdns_v6_stable(name).unwrap_err().kind(), ErrorKind::InvalidInput);
        }
        assert!(validate_interface_name("wlan0").is_ok());
        assert!(validate_interface_name("wlan-1").is_ok());
    }

    #[test]
    fn ipv6_readiness_requires_link_local_on_correct_interface_without_dad_pending() {
        let rows = [
            "fe800000000000000000000000000001 03 40 20 80 wlan0",
            "fe800000000000000000000000000002 04 40 20 c0 wlan1",
            "fe800000000000000000000000000003 04 40 20 88 wlan2",
            "20010db8000000000000000000000004 05 40 00 80 wlan3",
        ].join("\n");
        assert!(has_ready_ipv6_link_local(&rows, "wlan0"));
        assert!(!has_ready_ipv6_link_local(&rows, "wlan1")); // Tentative
        assert!(!has_ready_ipv6_link_local(&rows, "wlan2")); // DAD failed
        assert!(!has_ready_ipv6_link_local(&rows, "wlan3")); // Global only
        assert!(!has_ready_ipv6_link_local(&rows, "wlan4")); // Missing
        assert!(!has_ready_ipv6_link_local("bogus 03 40 20 80 wlan0", "wlan0"));
        assert!(!has_ready_ipv6_link_local("", "wlan0"));
    }

    #[test]
    fn ap_requires_both_administrative_up_and_carrier_running() {
        assert!(!link_is_operational(0));
        assert!(!link_is_operational(libc::IFF_UP));
        assert!(!link_is_operational(libc::IFF_RUNNING));
        assert!(link_is_operational(libc::IFF_UP | libc::IFF_RUNNING));
    }
}
