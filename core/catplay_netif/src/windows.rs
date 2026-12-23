use std::{
    ffi::CStr,
    io,
    mem::size_of,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    ptr,
};

use macaddr::MacAddr6;
use socket2::SockRef;
use windows_sys::Win32::{
    Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_NO_DATA, NO_ERROR},
    NetworkManagement::{
        IpHelper::{
            GAA_FLAG_INCLUDE_ALL_INTERFACES, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
            GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
            IP_ADAPTER_NO_MULTICAST,
        },
        Ndis::IfOperStatusUp,
    },
    Networking::WinSock::{
        AF_INET, AF_INET6, AF_UNSPEC, IpDadStatePreferred, SOCKADDR_IN, SOCKADDR_IN6,
        SOCKET_ADDRESS,
    },
};

use crate::adapter::{Adapter, select, wifi_direct_description};

/// Stable Windows adapter GUID, used to correlate an explicitly selected
/// interface with its active WLAN connection profile.
pub fn adapter_id(selector: &str) -> io::Result<String> {
    Ok(select(selector, &adapters(selector)?)?.id.clone())
}

pub fn find_mac_address(selector: &str) -> io::Result<MacAddr6> {
    select(selector, &adapters(selector)?)?.mac_address()
}

pub fn is_iface_running(selector: &str) -> io::Result<bool> {
    Ok(select(selector, &adapters(selector)?)?.up)
}

pub fn is_mdns_v6_stable(selector: &str) -> io::Result<()> {
    let adapters = adapters(selector)?;
    let (source, destination) = select(selector, &adapters)?.multicast_probe_addresses()?;
    // Bind the preferred scoped link-local source AND pin the egress index.
    // A successful send proves only local socket/route acceptance, not reception
    // by a peer or that a DNS-SD daemon is working.
    let socket = UdpSocket::bind(source)?;
    socket.set_nonblocking(true)?;
    SockRef::from(&socket).set_multicast_if_v6(source.scope_id())?;
    if socket.send_to(b"x", destination)? != 1 {
        return Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "incomplete multicast readiness probe",
        ));
    }
    Ok(())
}

/// Explicit local addresses for the dual-stack AirPlay receiver. Link-local
/// IPv6 addresses carry the selected adapter's IPv6 interface index.
pub fn local_addresses(selector: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    select(selector, &adapters(selector)?)?.local_addresses(port)
}

/// Read-only inventory of recognizable Wi-Fi Direct virtual interfaces, including
/// down interfaces. Addresses are present only when usable by CatPlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WifiDirectAdapter {
    pub id: String,
    pub name: String,
    pub up: bool,
    pub addresses: Option<Vec<SocketAddr>>,
}

pub fn wifi_direct_adapters() -> io::Result<Vec<WifiDirectAdapter>> {
    Ok(adapters("wifi-direct-inventory")?
        .into_iter()
        .filter(|a| wifi_direct_description(&a.description))
        .map(|a| WifiDirectAdapter {
            addresses: a.local_addresses(0).ok(),
            id: a.id,
            name: a.name,
            up: a.up,
        })
        .collect())
}

/// Return true only if the selected adapter uniquely owns the local IPv4
/// address in the current native inventory. No routing or address changes.
pub fn uniquely_owns_ipv4(id: &str, ip: Ipv4Addr) -> io::Result<bool> {
    let entries = adapters("wifi-direct-peer-correlation")?;
    let mut matching = entries
        .iter()
        .filter(|a| a.addresses.iter().any(|(addr, _)| *addr == IpAddr::V4(ip)));
    Ok(matching.next().is_some_and(|a| a.id == id) && matching.next().is_none())
}

fn adapters(selector: &str) -> io::Result<Vec<Adapter>> {
    if selector.is_empty() || selector == "0" || selector.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected an exact adapter name or ID",
        ));
    }

    // The API writes native structs and pointers into the buffer. Use storage
    // aligned for the adapter struct and keep it alive through enumeration.
    let mut bytes = 15_000u32;
    let flags = GAA_FLAG_INCLUDE_ALL_INTERFACES
        | GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER;
    for _ in 0..3 {
        let mut buffer = vec![
            IP_ADAPTER_ADDRESSES_LH::default();
            (bytes as usize).div_ceil(size_of::<IP_ADAPTER_ADDRESSES_LH>())
        ];
        let root = buffer.as_mut_ptr();
        match unsafe {
            GetAdaptersAddresses(u32::from(AF_UNSPEC), flags, ptr::null(), root, &mut bytes)
        } {
            NO_ERROR => return Ok(unsafe { read_adapters(root) }),
            ERROR_NO_DATA => return Ok(Vec::new()),
            ERROR_BUFFER_OVERFLOW => {}
            code => return Err(io::Error::from_raw_os_error(code as i32)),
        }
    }
    Err(io::Error::other("adapter list changed during enumeration"))
}

// The linked lists and strings come from a successful GetAdaptersAddresses
// call. Read and copy their contents before releasing its backing buffer.
unsafe fn read_adapters(mut current: *const IP_ADAPTER_ADDRESSES_LH) -> Vec<Adapter> {
    let mut adapters = Vec::new();
    while let Some(adapter) = unsafe { current.as_ref() } {
        current = adapter.Next;
        if adapter.AdapterName.is_null() {
            continue;
        }
        let id = unsafe { CStr::from_ptr(adapter.AdapterName.cast()) }
            .to_string_lossy()
            .into_owned();
        let name = if adapter.FriendlyName.is_null() {
            id.clone()
        } else {
            let mut len = 0;
            while unsafe { *adapter.FriendlyName.add(len) } != 0 {
                len += 1;
            }
            String::from_utf16_lossy(unsafe {
                std::slice::from_raw_parts(adapter.FriendlyName, len)
            })
        };

        let description = if adapter.Description.is_null() {
            String::new()
        } else {
            let mut len = 0;
            while unsafe { *adapter.Description.add(len) } != 0 {
                len += 1;
            }
            String::from_utf16_lossy(unsafe {
                std::slice::from_raw_parts(adapter.Description, len)
            })
        };
        let mac = (adapter.PhysicalAddressLength == 6).then(|| {
            let [a, b, c, d, e, f, ..] = adapter.PhysicalAddress;
            MacAddr6::new(a, b, c, d, e, f)
        });
        let mut addresses = Vec::new();
        let mut unicast = adapter.FirstUnicastAddress;
        while let Some(entry) = unsafe { unicast.as_ref() } {
            if entry.DadState == IpDadStatePreferred {
                addresses.extend(unsafe { read_address(&entry.Address) });
            }
            unicast = entry.Next;
        }
        adapters.push(Adapter {
            name,
            description,
            id,
            up: adapter.OperStatus == IfOperStatusUp,
            multicast: unsafe { adapter.Anonymous2.Flags } & IP_ADAPTER_NO_MULTICAST == 0,
            mac,
            ipv6_index: adapter.Ipv6IfIndex,
            addresses,
        });
    }
    adapters
}

unsafe fn read_address(address: &SOCKET_ADDRESS) -> Option<(IpAddr, u32)> {
    let socket = address.lpSockaddr;
    let len = usize::try_from(address.iSockaddrLength).ok()?;
    if socket.is_null() || len < size_of::<u16>() {
        return None;
    }
    match unsafe { (*socket).sa_family } {
        AF_INET if len >= size_of::<SOCKADDR_IN>() => {
            let socket = unsafe { &*socket.cast::<SOCKADDR_IN>() };
            Some((
                Ipv4Addr::from(unsafe { socket.sin_addr.S_un.S_addr }.to_ne_bytes()).into(),
                0,
            ))
        }
        AF_INET6 if len >= size_of::<SOCKADDR_IN6>() => {
            let socket = unsafe { &*socket.cast::<SOCKADDR_IN6>() };
            Some((
                Ipv6Addr::from(unsafe { socket.sin6_addr.u.Byte }).into(),
                unsafe { socket.Anonymous.sin6_scope_id },
            ))
        }
        _ => None,
    }
}
