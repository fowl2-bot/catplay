use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6},
};

use crate::BonjourType;

/// An exact, enumerated adapter identity plus the address/index snapshot used
/// to scope one Bonjour backend. Interface index zero is never accepted: DNS-SD
/// interprets it as "all interfaces".
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InterfaceSnapshot {
    pub selector: String,
    pub name: String,
    pub adapter_id: Option<String>,
    pub v4_index: Option<u32>,
    pub v6_index: Option<u32>,
    pub v4_addrs: BTreeSet<Ipv4Addr>,
    pub v6_addrs: BTreeSet<Ipv6Addr>,
}

#[derive(Clone, Debug)]
pub(crate) struct AdapterRecord {
    pub name: String,
    pub adapter_id: Option<String>,
    pub index: Option<u32>,
    pub ip: IpAddr,
    pub up: bool,
}

impl InterfaceSnapshot {
    #[cfg(any(feature = "mdns-sd", target_os = "windows"))]
    pub fn resolve(selector: &str, btype: BonjourType) -> io::Result<Self> {
        let records = if_addrs::get_if_addrs()?
            .into_iter()
            .map(|iface| {
                let index = iface.index;
                let ip = iface.ip();
                let up = iface.is_oper_up();
                let adapter_id = {
                    #[cfg(windows)]
                    {
                        Some(iface.adapter_name)
                    }
                    #[cfg(not(windows))]
                    {
                        None
                    }
                };
                AdapterRecord {
                    name: iface.name,
                    adapter_id,
                    index,
                    ip,
                    up,
                }
            })
            .collect();
        Self::from_records(selector, btype, records)
    }

    pub fn from_records(selector: &str, btype: BonjourType, records: Vec<AdapterRecord>) -> io::Result<Self> {
        if selector.is_empty() || selector == "0" {
            return Err(invalid("adapter selector must be an exact non-wildcard name or id"));
        }

        let mut groups: BTreeMap<(String, Option<String>), Vec<AdapterRecord>> = BTreeMap::new();
        for record in records
            .into_iter()
            .filter(|record| record.name == selector || record.adapter_id.as_deref() == Some(selector))
        {
            groups
                .entry((record.name.clone(), record.adapter_id.clone()))
                .or_default()
                .push(record);
        }

        if groups.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("adapter {selector:?} is not present"),
            ));
        }
        if groups.len() != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("adapter selector {selector:?} is ambiguous"),
            ));
        }

        let ((name, adapter_id), records) = groups.into_iter().next().unwrap();
        let records: Vec<_> = records.into_iter().filter(|record| record.up).collect();
        if records.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                format!("adapter {selector:?} is not operational"),
            ));
        }

        let mut v4_indices = BTreeSet::new();
        let mut v6_indices = BTreeSet::new();
        let mut v4_addrs = BTreeSet::new();
        let mut v6_addrs = BTreeSet::new();
        for record in records {
            if record.index == Some(0) {
                return Err(invalid("wildcard interface index zero is forbidden"));
            }
            match record.ip {
                IpAddr::V4(ip) if !ip.is_unspecified() => {
                    v4_indices.insert(required_index(record.index, &name, "IPv4")?);
                    v4_addrs.insert(ip);
                }
                IpAddr::V6(ip) if ip.is_unicast_link_local() => {
                    v6_indices.insert(required_index(record.index, &name, "IPv6")?);
                    v6_addrs.insert(ip);
                }
                _ => {}
            }
        }

        if v4_indices.len() > 1 || v6_indices.len() > 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("adapter {selector:?} has ambiguous per-family interface indices"),
            ));
        }

        let snapshot = Self {
            selector: selector.to_string(),
            name,
            adapter_id,
            v4_index: v4_indices.into_iter().next(),
            v6_index: v6_indices.into_iter().next(),
            v4_addrs,
            v6_addrs,
        };
        snapshot.require_families(btype)?;
        Ok(snapshot)
    }

    pub fn require_families(&self, btype: BonjourType) -> io::Result<()> {
        let missing = match btype {
            BonjourType::Ipv4 if self.v4_index.is_none() || self.v4_addrs.is_empty() => Some("IPv4"),
            BonjourType::Ipv6 if self.v6_index.is_none() || self.v6_addrs.is_empty() => Some("IPv6 link-local"),
            BonjourType::Ipv6AndIpv4
                if self.v4_index.is_none() || self.v6_index.is_none() || self.v4_addrs.is_empty() || self.v6_addrs.is_empty() =>
            {
                Some("IPv4 and IPv6 link-local")
            }
            _ => None,
        };
        if let Some(missing) = missing {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                format!("adapter {:?} has no usable {missing} address/index", self.selector),
            ));
        }
        Ok(())
    }

    #[cfg(any(target_os = "windows", test))]
    pub fn index_for(&self, family: MulticastFamily) -> io::Result<u32> {
        match family {
            MulticastFamily::Ipv4 => self.v4_index,
            MulticastFamily::Ipv6 => self.v6_index,
        }
        .filter(|index| *index != 0)
        .ok_or_else(|| io::Error::new(io::ErrorKind::AddrNotAvailable, "requested address family has no interface index"))
    }

    #[cfg(any(feature = "mdns-sd", target_os = "windows"))]
    pub fn same_adapter(&self, other: &Self) -> bool {
        self.name == other.name && self.adapter_id == other.adapter_id && self.v4_index == other.v4_index && self.v6_index == other.v6_index
    }

    /// Resolve auto or explicit advertisement addresses without broadening the
    /// request to another adapter or address family.
    pub fn registration_addrs(&self, explicit: &[IpAddr], btype: BonjourType) -> io::Result<Vec<IpAddr>> {
        if explicit.is_empty() {
            let mut addrs = Vec::new();
            if btype != BonjourType::Ipv6 {
                addrs.extend(self.v4_addrs.iter().copied().map(IpAddr::V4));
            }
            if btype != BonjourType::Ipv4 {
                addrs.extend(self.v6_addrs.iter().copied().map(IpAddr::V6));
            }
            if addrs.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    "adapter has no advertisable addresses",
                ));
            }
            return Ok(addrs);
        }

        let mut seen = BTreeSet::new();
        let mut addrs = Vec::new();
        for &ip in explicit {
            let allowed = match ip {
                IpAddr::V4(ip) => btype != BonjourType::Ipv6 && self.v4_addrs.contains(&ip),
                IpAddr::V6(ip) => btype != BonjourType::Ipv4 && self.v6_addrs.contains(&ip),
            };
            if !allowed {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("address {ip} is not an allowed {btype:?} address on adapter {:?}", self.selector),
                ));
            }
            if seen.insert(ip) {
                addrs.push(ip);
            }
        }
        Ok(addrs)
    }

    /// Scope a resolved address to this snapshot's adapter. A link-local IPv6
    /// address without a validated, non-zero IPv6 index is an error: index
    /// zero would widen the socket to the wildcard interface.
    pub fn scoped_addr(&self, ip: IpAddr, port: u16) -> io::Result<SocketAddr> {
        Ok(match ip {
            IpAddr::V4(ip) => SocketAddr::new(IpAddr::V4(ip), port),
            IpAddr::V6(ip) if ip.is_unicast_link_local() => {
                let index = self
                    .v6_index
                    .filter(|index| *index != 0)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::AddrNotAvailable, "link-local IPv6 has no pinned interface index"))?;
                SocketAddr::V6(SocketAddrV6::new(ip, port, 0, index))
            }
            IpAddr::V6(ip) => SocketAddr::new(IpAddr::V6(ip), port),
        })
    }
}

#[cfg(any(target_os = "windows", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum MulticastFamily {
    Ipv4,
    Ipv6,
}

#[cfg(any(target_os = "windows", test))]
impl MulticastFamily {
    pub fn allows(self, btype: BonjourType) -> bool {
        match self {
            Self::Ipv4 => btype != BonjourType::Ipv6,
            Self::Ipv6 => btype != BonjourType::Ipv4,
        }
    }
}

fn required_index(index: Option<u32>, name: &str, family: &str) -> io::Result<u32> {
    index
        .filter(|index| *index != 0)
        .ok_or_else(|| invalid(format!("adapter {name:?} has no nonzero {family} interface index")))
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(name: &str, id: &str, index: u32, ip: IpAddr) -> AdapterRecord {
        AdapterRecord {
            name: name.into(),
            adapter_id: Some(id.into()),
            index: Some(index),
            ip,
            up: true,
        }
    }

    fn snapshot() -> InterfaceSnapshot {
        InterfaceSnapshot::from_records(
            "Ethernet",
            BonjourType::Ipv6AndIpv4,
            vec![
                record("Ethernet", "adapter-a", 7, "192.0.2.10".parse().unwrap()),
                record("Ethernet", "adapter-a", 9, "fe80::10".parse().unwrap()),
            ],
        )
        .unwrap()
    }

    #[test]
    fn resolves_exact_adapter_and_distinct_family_indices() {
        let snap = snapshot();
        assert_eq!(snap.name, "Ethernet");
        assert_eq!(snap.adapter_id.as_deref(), Some("adapter-a"));
        assert_eq!(snap.v4_index, Some(7));
        assert_eq!(snap.v6_index, Some(9));
        assert_eq!(
            snap.scoped_addr("fe80::10".parse().unwrap(), 7000)
                .unwrap()
                .to_string(),
            "[fe80::10%9]:7000"
        );
    }

    #[test]
    fn adapter_id_selects_one_exact_adapter() {
        let snap = InterfaceSnapshot::from_records(
            "adapter-b",
            BonjourType::Ipv4,
            vec![
                record("Ethernet", "adapter-a", 7, "192.0.2.10".parse().unwrap()),
                record("Ethernet", "adapter-b", 8, "192.0.2.11".parse().unwrap()),
            ],
        )
        .unwrap();
        assert_eq!(snap.name, "Ethernet");
        assert_eq!(snap.adapter_id.as_deref(), Some("adapter-b"));
        assert_eq!(snap.v4_addrs, BTreeSet::from(["192.0.2.11".parse().unwrap()]));
    }

    #[test]
    fn rejects_missing_ambiguous_wildcard_and_down_adapters() {
        assert_eq!(
            InterfaceSnapshot::from_records("missing", BonjourType::Ipv4, vec![])
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            InterfaceSnapshot::from_records(
                "Ethernet",
                BonjourType::Ipv4,
                vec![
                    record("Ethernet", "adapter-a", 7, "192.0.2.10".parse().unwrap()),
                    record("Ethernet", "adapter-b", 8, "192.0.2.11".parse().unwrap()),
                ],
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::InvalidInput
        );
        for selector in ["", "0"] {
            assert_eq!(
                InterfaceSnapshot::from_records(selector, BonjourType::Ipv4, vec![])
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput
            );
        }
        let mut down = record("Ethernet", "adapter-a", 7, "192.0.2.10".parse().unwrap());
        down.up = false;
        assert_eq!(
            InterfaceSnapshot::from_records("Ethernet", BonjourType::Ipv4, vec![down])
                .unwrap_err()
                .kind(),
            io::ErrorKind::AddrNotAvailable
        );
    }

    #[test]
    fn rejects_zero_or_ambiguous_per_family_indices() {
        let mut zero = record("Ethernet", "adapter-a", 0, "192.0.2.10".parse().unwrap());
        assert_eq!(
            InterfaceSnapshot::from_records("Ethernet", BonjourType::Ipv4, vec![zero.clone()])
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        zero.index = None;
        assert_eq!(
            InterfaceSnapshot::from_records("Ethernet", BonjourType::Ipv4, vec![zero])
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            InterfaceSnapshot::from_records(
                "Ethernet",
                BonjourType::Ipv4,
                vec![
                    record("Ethernet", "adapter-a", 7, "192.0.2.10".parse().unwrap()),
                    record("Ethernet", "adapter-a", 8, "192.0.2.11".parse().unwrap()),
                ],
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn rejects_missing_family_and_foreign_explicit_addresses() {
        assert_eq!(
            InterfaceSnapshot::from_records(
                "IPv4-only",
                BonjourType::Ipv6AndIpv4,
                vec![record("IPv4-only", "adapter-a", 7, "192.0.2.10".parse().unwrap())],
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::AddrNotAvailable
        );
        let snap = snapshot();
        assert!(
            snap.registration_addrs(&["198.51.100.20".parse().unwrap()], BonjourType::Ipv4)
                .is_err()
        );
        assert!(
            snap.registration_addrs(&["fe80::10".parse().unwrap()], BonjourType::Ipv4)
                .is_err()
        );
        assert_eq!(
            snap.registration_addrs(&["192.0.2.10".parse().unwrap()], BonjourType::Ipv4)
                .unwrap(),
            vec!["192.0.2.10".parse::<IpAddr>().unwrap()]
        );
    }
}
