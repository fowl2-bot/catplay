use std::{
    collections::BTreeSet,
    io,
    net::{IpAddr, SocketAddr, SocketAddrV6},
};

use macaddr::MacAddr6;

#[derive(Debug)]
pub(crate) struct Adapter {
    pub name: String,
    pub description: String,
    pub id: String,
    pub up: bool,
    pub multicast: bool,
    pub mac: Option<MacAddr6>,
    pub ipv6_index: u32,
    // Only unicast addresses that have completed duplicate address detection.
    pub addresses: Vec<(IpAddr, u32)>,
}

pub(crate) fn select<'a>(selector: &str, adapters: &'a [Adapter]) -> io::Result<&'a Adapter> {
    let mut matches = adapters
        .iter()
        .filter(|a| a.name == selector || a.id == selector);
    let adapter = matches.next().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("adapter {selector:?} is unavailable"),
        )
    })?;
    if matches.next().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("adapter {selector:?} is ambiguous"),
        ));
    }
    Ok(adapter)
}

/// Conservative Windows virtual miniport description check. This is a
/// correlation hint, not a publisher-to-interface OS identity guarantee.
/// Unknown/localized descriptions must fail closed.
pub(crate) fn wifi_direct_description(description: &str) -> bool {
    let base = "Microsoft Wi-Fi Direct Virtual Adapter";
    if description.eq_ignore_ascii_case(base) {
        return true;
    }
    let Some((prefix, suffix)) = description.rsplit_once(" #") else {
        return false;
    };
    prefix.eq_ignore_ascii_case(base)
        && !suffix.is_empty()
        && suffix.bytes().all(|b| b.is_ascii_digit())
}

impl Adapter {
    pub fn mac_address(&self) -> io::Result<MacAddr6> {
        self.mac
            .filter(|mac| *mac != MacAddr6::nil())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    "adapter has no usable MAC address",
                )
            })
    }

    fn ipv6_addresses(&self, port: u16) -> BTreeSet<SocketAddr> {
        self.addresses
            .iter()
            .filter_map(|&(address, scope)| match address {
                IpAddr::V6(ip)
                    if ip.is_unicast_link_local()
                        && self.ipv6_index != 0
                        && (scope == 0 || scope == self.ipv6_index) =>
                {
                    Some(SocketAddr::V6(SocketAddrV6::new(
                        ip,
                        port,
                        0,
                        self.ipv6_index,
                    )))
                }
                _ => None,
            })
            .collect()
    }

    pub fn require_ipv6_multicast(&self) -> io::Result<()> {
        if !self.up || !self.multicast || self.ipv6_addresses(0).is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "adapter needs an operational multicast link and a scoped, ready IPv6 link-local address",
            ));
        }
        Ok(())
    }

    /// Explicit source and destination for the IPv6 multicast readiness probe.
    /// Port 5354 matches Linux's probe without sending malformed DNS-SD on 5353.
    pub fn multicast_probe_addresses(&self) -> io::Result<(SocketAddrV6, SocketAddrV6)> {
        self.require_ipv6_multicast()?;
        let source = self
            .ipv6_addresses(0)
            .into_iter()
            .find_map(|addr| match addr {
                SocketAddr::V6(addr) => Some(addr),
                _ => None,
            })
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    "no scoped multicast source",
                )
            })?;
        let destination = SocketAddrV6::new(
            std::net::Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0xfb),
            5354,
            0,
            self.ipv6_index,
        );
        Ok((source, destination))
    }

    pub fn local_addresses(&self, port: u16) -> io::Result<Vec<SocketAddr>> {
        self.require_ipv6_multicast()?;
        let v4: BTreeSet<_> = self
            .addresses
            .iter()
            .filter_map(|&(address, _)| match address {
                IpAddr::V4(ip)
                    if !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast() =>
                {
                    Some(SocketAddr::new(address, port))
                }
                _ => None,
            })
            .collect();
        // The receiver's Bonjour backend requires both IPv4 and IPv6.
        if v4.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "adapter has no usable IPv4 address",
            ));
        }
        Ok(v4.into_iter().chain(self.ipv6_addresses(port)).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter(id: &str) -> Adapter {
        Adapter {
            name: "Wi-Fi".into(),
            description: "Physical Wi-Fi".into(),
            id: id.into(),
            up: true,
            multicast: true,
            mac: Some(MacAddr6::new(2, 0, 0, 0, 0, 1)),
            ipv6_index: 12,
            addresses: vec![
                ("192.0.2.2".parse().unwrap(), 0),
                ("fe80::1".parse().unwrap(), 12),
            ],
        }
    }

    #[test]
    fn virtual_adapter_description_is_conservative() {
        assert!(wifi_direct_description(
            "Microsoft Wi-Fi Direct Virtual Adapter"
        ));
        assert!(wifi_direct_description(
            "Microsoft Wi-Fi Direct Virtual Adapter #12"
        ));
        assert!(!wifi_direct_description(
            "Intel Wi-Fi Direct Virtual Adapter"
        ));
        assert!(!wifi_direct_description(
            "Microsoft Wi-Fi Direct Virtual Adapter #"
        ));
        assert!(!wifi_direct_description(
            "Microsoft Wi-Fi Direct Virtual Adapter extra"
        ));
        assert!(!wifi_direct_description(
            "Microsoft Hosted Network Virtual Adapter"
        ));
    }

    #[test]
    fn exact_selection_rejects_absence_and_ambiguity() {
        let mut adapters = [adapter("id-a"), adapter("id-b")];
        adapters[1].up = false;
        assert_eq!(
            select("missing", &adapters).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            select("Wi-Fi", &adapters).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(!select("id-b", &adapters).unwrap().up);
        let selected = select("id-a", &adapters).unwrap();
        assert_eq!(selected.description, "Physical Wi-Fi");
        assert!(selected.mac_address().is_ok());
    }

    #[test]
    fn selector_matching_one_name_and_another_id_is_ambiguous() {
        let mut first = adapter("id-a");
        first.name = "shared".into();
        let mut second = adapter("id-b");
        second.id = "shared".into();
        let adapters = [first, second];
        assert_eq!(
            select("shared", &adapters).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn unavailable_mac_and_down_or_non_multicast_adapter_fail_closed() {
        let mut adapter = adapter("id-a");
        adapter.mac = None;
        assert!(adapter.mac_address().is_err());
        adapter.mac = Some(MacAddr6::nil());
        assert_eq!(
            adapter.mac_address().unwrap_err().kind(),
            io::ErrorKind::AddrNotAvailable
        );
        adapter.up = false;
        assert!(adapter.local_addresses(5000).is_err());
        adapter.up = true;
        adapter.multicast = false;
        assert!(adapter.require_ipv6_multicast().is_err());
        adapter.multicast = true;
        adapter
            .addresses
            .retain(|(address, _)| matches!(address, IpAddr::V6(_)));
        assert_eq!(
            adapter.local_addresses(5000).unwrap_err().kind(),
            io::ErrorKind::AddrNotAvailable
        );
    }

    #[test]
    fn probe_is_scoped_to_ready_link_local_address_without_requiring_ipv4() {
        let mut adapter = adapter("id-a");
        adapter.addresses = vec![
            ("fe80::2".parse().unwrap(), 12),
            ("fe80::1".parse().unwrap(), 0),
        ];
        let (source, destination) = adapter.multicast_probe_addresses().unwrap();
        assert_eq!(source, "[fe80::1%12]:0".parse().unwrap());
        assert_eq!(destination, "[ff02::fb%12]:5354".parse().unwrap());
        adapter.addresses[0].1 = 13;
        adapter.addresses[1].1 = 13;
        assert!(adapter.multicast_probe_addresses().is_err());
        adapter.addresses[0].1 = 12;
        adapter.up = false;
        assert!(adapter.multicast_probe_addresses().is_err());
        adapter.up = true;
        adapter.multicast = false;
        assert!(adapter.multicast_probe_addresses().is_err());
        adapter.multicast = true;
        adapter.ipv6_index = 0;
        assert!(adapter.multicast_probe_addresses().is_err());
    }

    #[test]
    fn only_explicit_ipv4_and_scoped_ipv6_can_bind() {
        let mut adapter = adapter("id-a");
        adapter.addresses.extend([
            ("0.0.0.0".parse().unwrap(), 0),
            ("224.0.0.251".parse().unwrap(), 0),
            ("255.255.255.255".parse().unwrap(), 0),
            ("2001:db8::1".parse().unwrap(), 0),
        ]);
        assert_eq!(
            adapter.local_addresses(5000).unwrap(),
            [
                "192.0.2.2:5000".parse().unwrap(),
                "[fe80::1%12]:5000".parse::<SocketAddr>().unwrap()
            ]
        );
        adapter.addresses[1].1 = 13;
        assert!(adapter.require_ipv6_multicast().is_err());
        adapter.addresses[1].1 = 0;
        assert!(adapter.require_ipv6_multicast().is_ok());
        adapter.ipv6_index = 0;
        assert!(adapter.require_ipv6_multicast().is_err());
    }
}
