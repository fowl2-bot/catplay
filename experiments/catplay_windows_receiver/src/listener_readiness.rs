//! Non-invasive listener-port readiness for the setup dialog and the start
//! preflight. The OS TCP listener table is read only. Nothing is bound,
//! listened on, or reserved, and no radio, audio stream, or microphone is used.
use std::net::IpAddr;
#[cfg(windows)]
use std::{io, net::SocketAddr};

/// TCP port the wireless AirPlay listener binds on every scoped adapter address.
/// Mirrors `SERVER_BIND_PORT` in `catplay_carplay_rx_gadget`; keep both in step.
pub(crate) const AIRPLAY_LISTENER_PORT: u16 = 5000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ListenerCheck {
    /// No listener claims the port on the adapter's scoped addresses.
    Free,
    /// Another process already listens on the port for a required address.
    Occupied { pid: u32 },
    /// The check could not run. The string gives the reason.
    Unknown(String),
}

/// One TCP listener from the OS table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Listener {
    pub(crate) addr: IpAddr,
    pub(crate) port: u16,
    pub(crate) pid: u32,
}

impl ListenerCheck {
    /// Only a confirmed conflict blocks start. An unknown result is reported,
    /// and the receiver's own bind still fails closed if the port is in use.
    pub(crate) fn blocks_start(&self) -> bool {
        matches!(self, Self::Occupied { .. })
    }

    pub(crate) fn report_line(&self, port: u16) -> String {
        match self {
            Self::Free => format!(
                "Listener port {port}: OK (not in use on the selected adapter addresses; nothing was bound)."
            ),
            Self::Occupied { pid } => format!(
                "Listener port {port}: FAIL - in use by another process (PID {pid}). Close that program or stop any running receiver, then retry."
            ),
            Self::Unknown(reason) => format!("Listener port {port}: unknown ({reason}; not probed)."),
        }
    }
}

/// Decide whether `port` is claimed on any of `required` addresses.
///
/// A wildcard listener conflicts with every address of its own family. A
/// listener on an unrelated address does not conflict. Scope IDs are ignored.
pub(crate) fn evaluate(required: &[IpAddr], port: u16, listeners: &[Listener]) -> ListenerCheck {
    if required.is_empty() {
        return ListenerCheck::Unknown("no scoped adapter addresses".into());
    }
    listeners
        .iter()
        .find(|listener| {
            listener.port == port
                && required.iter().any(|addr| {
                    addr.is_ipv4() == listener.addr.is_ipv4()
                        && (listener.addr.is_unspecified() || *addr == listener.addr)
                })
        })
        .map_or(ListenerCheck::Free, |listener| ListenerCheck::Occupied { pid: listener.pid })
}

/// Read the adapter's scoped addresses and the OS TCP listener table, then
/// evaluate the AirPlay listener port. Errors become `Unknown`, never a pass.
#[cfg(windows)]
pub(crate) fn probe(iface: &str, port: u16) -> ListenerCheck {
    let required: Vec<IpAddr> = match catplay_netif::local_addresses(iface, port) {
        Ok(addresses) => addresses.iter().map(SocketAddr::ip).collect(),
        Err(err) => return ListenerCheck::Unknown(format!("adapter addresses unavailable: {err}")),
    };
    match tcp_listeners() {
        Ok(listeners) => evaluate(&required, port, &listeners),
        Err(err) => ListenerCheck::Unknown(format!("TCP listener table unavailable: {err}")),
    }
}

#[cfg(not(windows))]
pub(crate) fn probe(_iface: &str, _port: u16) -> ListenerCheck {
    ListenerCheck::Unknown("non-Windows build".into())
}

#[cfg(windows)]
fn tcp_listeners() -> io::Result<Vec<Listener>> {
    use windows::Win32::NetworkManagement::IpHelper::{MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID};
    use std::net::{Ipv4Addr, Ipv6Addr};

    const AF_INET: u32 = 2;
    const AF_INET6: u32 = 23;

    let mut out = Vec::new();

    let (words, capacity) = listener_table(AF_INET)?;
    for row in read_rows::<MIB_TCPROW_OWNER_PID>(&words, capacity)? {
        out.push(Listener {
            addr: IpAddr::V4(Ipv4Addr::from(row.dwLocalAddr.to_ne_bytes())),
            port: network_port(row.dwLocalPort),
            pid: row.dwOwningPid,
        });
    }

    let (words, capacity) = listener_table(AF_INET6)?;
    for row in read_rows::<MIB_TCP6ROW_OWNER_PID>(&words, capacity)? {
        out.push(Listener {
            addr: IpAddr::V6(Ipv6Addr::from(row.ucLocalAddr)),
            port: network_port(row.dwLocalPort),
            pid: row.dwOwningPid,
        });
    }
    Ok(out)
}

/// Fetch the listener-only owner-PID table for one address family. The table
/// is copied into 8-byte-aligned words. Returns the words and the byte capacity
/// that iphlpapi was allowed to write.
#[cfg(windows)]
fn listener_table(family: u32) -> io::Result<(Vec<u64>, usize)> {
    use windows::Win32::NetworkManagement::IpHelper::{GetExtendedTcpTable, TCP_TABLE_OWNER_PID_LISTENER};

    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    let mut size = 0u32;
    for _ in 0..4 {
        let mut words = vec![0u64; (size as usize).div_ceil(8)];
        let capacity = words.len() * 8;
        size = capacity as u32;
        let buffer = if words.is_empty() { None } else { Some(words.as_mut_ptr().cast()) };
        // SAFETY: `buffer` is null or points to `size` writable bytes that live
        // until this call returns. iphlpapi writes at most `size` bytes and
        // sets `size` to the needed length when the buffer is too small.
        let code = unsafe {
            GetExtendedTcpTable(buffer, &mut size, false, family, TCP_TABLE_OWNER_PID_LISTENER, 0)
        };
        match code {
            0 => return Ok((words, capacity)),
            ERROR_INSUFFICIENT_BUFFER => continue,
            code => return Err(io::Error::from_raw_os_error(code as i32)),
        }
    }
    Err(io::Error::other("TCP listener table kept growing during enumeration"))
}

/// Read a `dwNumEntries` header followed by `dwNumEntries` rows from the table.
/// Every read stays inside `capacity` bytes.
#[cfg(windows)]
fn read_rows<R: Copy>(words: &[u64], capacity: usize) -> io::Result<Vec<R>> {
    let malformed = || io::Error::other("malformed TCP listener table");
    if capacity < 4 || capacity > words.len() * 8 {
        return Err(malformed());
    }
    // SAFETY: `words` owns at least `capacity` initialised bytes (zeroed then
    // written by iphlpapi), and the slice is only read for the rest of this fn.
    let bytes = unsafe { std::slice::from_raw_parts(words.as_ptr().cast::<u8>(), capacity) };
    let count = u32::from_ne_bytes(bytes[..4].try_into().map_err(|_| malformed())?) as usize;
    let row_size = std::mem::size_of::<R>();
    let needed = count.checked_mul(row_size).and_then(|rows| rows.checked_add(4)).ok_or_else(malformed)?;
    if needed > capacity {
        return Err(malformed());
    }
    let mut rows = Vec::with_capacity(count);
    for index in 0..count {
        let offset = 4 + index * row_size;
        // SAFETY: `offset + row_size <= needed <= capacity`, so the read is in
        // bounds. The row type is plain old data, so every bit pattern is valid,
        // and `read_unaligned` handles the header offset.
        rows.push(unsafe { bytes.as_ptr().add(offset).cast::<R>().read_unaligned() });
    }
    Ok(rows)
}

/// MIB port fields hold the port in network byte order in the low 16 bits.
fn network_port(field: u32) -> u16 {
    u16::from_be((field & 0xffff) as u16)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn v4(a: u8, b: u8, c: u8, d: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(a, b, c, d))
    }

    fn listener(addr: IpAddr, port: u16, pid: u32) -> Listener {
        Listener { addr, port, pid }
    }

    #[test]
    fn free_when_no_listener_uses_the_port() {
        let required = [v4(192, 168, 1, 20)];
        let listeners = [listener(v4(192, 168, 1, 20), 5001, 7), listener(v4(192, 168, 1, 20), 8080, 8)];
        assert_eq!(evaluate(&required, AIRPLAY_LISTENER_PORT, &listeners), ListenerCheck::Free);
        assert_eq!(evaluate(&required, AIRPLAY_LISTENER_PORT, &[]), ListenerCheck::Free);
    }

    #[test]
    fn occupied_by_exact_required_address() {
        let required = [v4(192, 168, 1, 20), v4(10, 0, 0, 5)];
        let listeners = [listener(v4(10, 0, 0, 5), AIRPLAY_LISTENER_PORT, 4242)];
        assert_eq!(
            evaluate(&required, AIRPLAY_LISTENER_PORT, &listeners),
            ListenerCheck::Occupied { pid: 4242 }
        );
    }

    #[test]
    fn occupied_by_ipv4_wildcard_listener() {
        let required = [v4(192, 168, 1, 20)];
        let listeners = [listener(v4(0, 0, 0, 0), AIRPLAY_LISTENER_PORT, 99)];
        assert_eq!(
            evaluate(&required, AIRPLAY_LISTENER_PORT, &listeners),
            ListenerCheck::Occupied { pid: 99 }
        );
    }

    #[test]
    fn loopback_or_unrelated_address_does_not_conflict() {
        let required = [v4(192, 168, 1, 20)];
        let listeners = [listener(v4(127, 0, 0, 1), AIRPLAY_LISTENER_PORT, 1), listener(v4(172, 16, 0, 9), AIRPLAY_LISTENER_PORT, 2)];
        assert_eq!(evaluate(&required, AIRPLAY_LISTENER_PORT, &listeners), ListenerCheck::Free);
    }

    #[test]
    fn ipv6_wildcard_conflicts_only_with_ipv6_requirements() {
        let v6_required = [IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0x10, 0, 0, 1))];
        let v4_required = [v4(192, 168, 1, 20)];
        let wildcard = [listener(IpAddr::V6(Ipv6Addr::UNSPECIFIED), AIRPLAY_LISTENER_PORT, 55)];
        assert_eq!(
            evaluate(&v6_required, AIRPLAY_LISTENER_PORT, &wildcard),
            ListenerCheck::Occupied { pid: 55 }
        );
        assert_eq!(evaluate(&v4_required, AIRPLAY_LISTENER_PORT, &wildcard), ListenerCheck::Free);
    }

    #[test]
    fn empty_required_set_is_unknown_not_a_pass() {
        let check = evaluate(&[], AIRPLAY_LISTENER_PORT, &[]);
        assert!(matches!(check, ListenerCheck::Unknown(_)));
        assert!(!check.blocks_start());
    }

    #[test]
    fn only_occupied_blocks_start() {
        assert!(ListenerCheck::Occupied { pid: 1 }.blocks_start());
        assert!(!ListenerCheck::Free.blocks_start());
        assert!(!ListenerCheck::Unknown("probe failed".into()).blocks_start());
    }

    #[test]
    fn report_lines_give_remediation_and_say_nothing_was_bound() {
        let free = ListenerCheck::Free.report_line(5000);
        assert!(free.starts_with("Listener port 5000: OK"));
        assert!(free.contains("nothing was bound"));

        let occupied = ListenerCheck::Occupied { pid: 4242 }.report_line(5000);
        assert!(occupied.contains("FAIL"));
        assert!(occupied.contains("PID 4242"));
        assert!(occupied.contains("then retry"));

        let unknown = ListenerCheck::Unknown("TCP listener table unavailable: denied".into()).report_line(5000);
        assert!(unknown.contains("unknown"));
        assert!(unknown.contains("not probed"));
    }

    #[test]
    fn network_port_reads_big_endian_low_word() {
        assert_eq!(network_port(u32::from(5000u16.to_be())), 5000);
        assert_eq!(network_port(u32::from(5000u16.to_be()) | 0xffff_0000), 5000);
    }
}
