use std::io;

use crate::{
    BonjourType,
    interface::{InterfaceSnapshot, MulticastFamily},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NativeFamilyPlan {
    pub family: MulticastFamily,
    pub index: u32,
    pub addresses: Vec<std::net::IpAddr>,
}

/// DNS_SERVICE_INSTANCE has one IPv4 and one IPv6 slot. Refuse to discard
/// additional same-family addresses; use one scoped registration per family
/// when Windows exposes different IPv4/IPv6 interface indices.
pub(crate) fn plan_registration(
    snapshot: &InterfaceSnapshot,
    explicit: &[std::net::IpAddr],
    btype: BonjourType,
) -> io::Result<Vec<NativeFamilyPlan>> {
    let mut plans = Vec::new();
    for family in [MulticastFamily::Ipv4, MulticastFamily::Ipv6] {
        if !family.allows(btype) {
            continue;
        }
        let mut addresses = if explicit.is_empty() {
            match family {
                MulticastFamily::Ipv4 => snapshot
                    .v4_addrs
                    .iter()
                    .copied()
                    .map(std::net::IpAddr::V4)
                    .collect::<Vec<_>>(),
                MulticastFamily::Ipv6 => snapshot
                    .v6_addrs
                    .iter()
                    .copied()
                    .map(std::net::IpAddr::V6)
                    .collect::<Vec<_>>(),
            }
        } else {
            explicit
                .iter()
                .copied()
                .filter(|ip| {
                    matches!(
                        (family, ip),
                        (MulticastFamily::Ipv4, std::net::IpAddr::V4(_)) | (MulticastFamily::Ipv6, std::net::IpAddr::V6(_))
                    )
                })
                .collect()
        };
        addresses.sort_unstable();
        addresses.dedup();
        // Validate membership as well as family, including explicit requests.
        snapshot.registration_addrs(&addresses, family_btype(family))?;
        if addresses.len() > 1 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("native DNS-SD cannot represent multiple {family:?} addresses without discarding one"),
            ));
        }
        let Some(address) = addresses.first().copied() else {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                format!("no {family:?} registration address"),
            ));
        };
        plans.push(NativeFamilyPlan {
            family,
            index: snapshot.index_for(family)?,
            addresses: vec![address],
        });
    }
    Ok(plans)
}

fn family_btype(family: MulticastFamily) -> BonjourType {
    match family {
        MulticastFamily::Ipv4 => BonjourType::Ipv4,
        MulticastFamily::Ipv6 => BonjourType::Ipv6,
    }
}

/// This is the inbound IFLIST gate. It is applied after the scoped Browse or
/// Resolve callback and before any BonjourMeta becomes visible to consumers.
pub(crate) fn admit_resolved_instance(
    expected_family: MulticastFamily,
    expected_index: u32,
    instance_index: u32,
    addresses: &[std::net::IpAddr],
    btype: BonjourType,
) -> bool {
    expected_index != 0
        && instance_index == expected_index
        && expected_family.allows(btype)
        && addresses.iter().any(|ip| match (expected_family, ip) {
            (MulticastFamily::Ipv4, std::net::IpAddr::V4(ip)) => !ip.is_unspecified() && !ip.is_multicast(),
            (MulticastFamily::Ipv6, std::net::IpAddr::V6(ip)) => !ip.is_unspecified() && !ip.is_multicast(),
            _ => false,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interface::AdapterRecord;

    fn snapshot() -> InterfaceSnapshot {
        InterfaceSnapshot::from_records(
            "Ethernet",
            BonjourType::Ipv6AndIpv4,
            vec![
                AdapterRecord {
                    name: "Ethernet".into(),
                    adapter_id: Some("adapter-a".into()),
                    index: Some(7),
                    ip: "192.0.2.10".parse().unwrap(),
                    up: true,
                },
                AdapterRecord {
                    name: "Ethernet".into(),
                    adapter_id: Some("adapter-a".into()),
                    index: Some(9),
                    ip: "fe80::10".parse().unwrap(),
                    up: true,
                },
            ],
        )
        .unwrap()
    }

    #[test]
    fn plans_each_family_with_its_own_exact_index() {
        let plans = plan_registration(&snapshot(), &[], BonjourType::Ipv6AndIpv4).unwrap();
        assert_eq!(plans.len(), 2);
        assert_eq!(plans[0].index, 7);
        assert_eq!(plans[1].index, 9);
        assert_eq!(plans[0].addresses, vec!["192.0.2.10".parse::<std::net::IpAddr>().unwrap()]);
        assert_eq!(plans[1].addresses, vec!["fe80::10".parse::<std::net::IpAddr>().unwrap()]);
    }

    #[test]
    fn fails_closed_instead_of_dropping_extra_native_addresses() {
        let mut snap = snapshot();
        snap.v4_addrs.insert("192.0.2.11".parse().unwrap());
        assert_eq!(
            plan_registration(&snap, &[], BonjourType::Ipv4)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported
        );
        assert!(plan_registration(&snap, &["198.51.100.1".parse().unwrap()], BonjourType::Ipv4).is_err());
    }

    #[test]
    fn inbound_gate_rejects_wildcard_wrong_family_and_foreign_iflist() {
        let v4 = "192.0.2.20".parse().unwrap();
        let v6 = "fe80::20".parse().unwrap();
        assert!(admit_resolved_instance(
            MulticastFamily::Ipv4,
            7,
            7,
            &[v4],
            BonjourType::Ipv6AndIpv4
        ));
        assert!(admit_resolved_instance(
            MulticastFamily::Ipv6,
            9,
            9,
            &[v6],
            BonjourType::Ipv6AndIpv4
        ));
        assert!(!admit_resolved_instance(MulticastFamily::Ipv4, 0, 7, &[v4], BonjourType::Ipv4));
        assert!(!admit_resolved_instance(MulticastFamily::Ipv4, 7, 8, &[v4], BonjourType::Ipv4));
        assert!(!admit_resolved_instance(MulticastFamily::Ipv4, 7, 7, &[v6], BonjourType::Ipv4));
        assert!(!admit_resolved_instance(MulticastFamily::Ipv6, 9, 9, &[v6], BonjourType::Ipv4));
    }
}
