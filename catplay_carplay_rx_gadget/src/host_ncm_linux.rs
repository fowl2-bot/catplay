//! Read-only, fail-closed association of a selected USB attachment and NCM
//! control interface with a Linux network interface. The caller must establish
//! the AV function from USB descriptors; this module never guesses between
//! multiple NCM functions or changes USB configurations.
use std::{
    fs, io,
    path::{Component, Path, PathBuf},
};

/// Identity captured by the USB provider from the selected physical attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostUsbAttachment {
    pub sysname: String,
    pub busnum: u32,
    pub devnum: u32,
    /// Descriptor-derived AV NCM control interface number, not an index into
    /// a descriptor list and not a fixed interface number.
    pub control_interface: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostNcmInterface {
    pub name: String,
    pub ifindex: u32,
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn one_component(name: &str) -> bool {
    let mut c = Path::new(name).components();
    matches!(c.next(), Some(Component::Normal(v)) if v == name) && c.next().is_none()
}

fn decimal(path: &Path) -> io::Result<u32> {
    fs::read_to_string(path)?
        .trim()
        .parse()
        .map_err(|_| invalid("invalid decimal sysfs attribute"))
}

fn hex(path: &Path) -> io::Result<u8> {
    u8::from_str_radix(fs::read_to_string(path)?.trim(), 16).map_err(|_| invalid("invalid hexadecimal sysfs attribute"))
}

fn check_attachment(device: &Path, expected: &HostUsbAttachment) -> io::Result<()> {
    if decimal(&device.join("busnum"))? != expected.busnum
        || decimal(&device.join("devnum"))? != expected.devnum
        || decimal(&device.join("bConfigurationValue"))? != 6
    {
        return Err(invalid("selected USB attachment or configuration changed"));
    }
    Ok(())
}

fn resolve_once(root: &Path, selected: &HostUsbAttachment) -> io::Result<(PathBuf, HostNcmInterface)> {
    if !one_component(&selected.sysname) || selected.busnum == 0 || selected.devnum == 0 {
        return Err(invalid("invalid USB attachment identity"));
    }

    let device = fs::canonicalize(root.join(&selected.sysname))?;
    check_attachment(&device, selected)?;

    let intf = fs::canonicalize(device.join(format!("{}:6.{}", selected.sysname, selected.control_interface)))?;
    if intf.parent() != Some(device.as_path())
        || hex(&intf.join("bInterfaceNumber"))? != selected.control_interface
        || hex(&intf.join("bInterfaceClass"))? != 0x02
        || hex(&intf.join("bInterfaceSubClass"))? != 0x0d
    {
        return Err(invalid("selected interface is not the expected CDC NCM control function"));
    }
    if fs::canonicalize(intf.join("driver"))?
        .file_name()
        .and_then(|v| v.to_str())
        != Some("cdc_ncm")
    {
        return Err(invalid("selected NCM function is not bound to cdc_ncm"));
    }

    let mut entries = fs::read_dir(intf.join("net"))?;
    let entry = entries
        .next()
        .transpose()?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "NCM netdev not ready"))?;
    if entries.next().transpose()?.is_some() {
        return Err(invalid("ambiguous network interfaces for selected NCM function"));
    }
    let name = entry
        .file_name()
        .into_string()
        .map_err(|_| invalid("non-UTF8 network interface name"))?;
    if !one_component(&name) {
        return Err(invalid("invalid network interface name"));
    }
    let ifindex = decimal(&entry.path().join("ifindex"))?;
    if ifindex == 0 {
        return Err(invalid("invalid network interface index"));
    }
    check_attachment(&device, selected)?;
    Ok((device, HostNcmInterface { name, ifindex }))
}

/// Resolve an explicit AV NCM control interface under the selected USB
/// attachment. No scans of unrelated NICs, network changes, or USB mutations.
/// Revalidate after listener setup and before admitting the peer; this
/// snapshot alone is not an atomic kernel handle or peer authentication.
pub fn resolve_host_ncm(selected: &HostUsbAttachment) -> io::Result<HostNcmInterface> {
    resolve_host_ncm_at(Path::new("/sys/bus/usb/devices"), selected)
}

fn resolve_host_ncm_at(root: &Path, selected: &HostUsbAttachment) -> io::Result<HostNcmInterface> {
    let first = resolve_once(root, selected)?;
    let second = resolve_once(root, selected)?;
    if first != second {
        return Err(invalid("USB/NCM association changed while resolving"));
    }
    Ok(second.1)
}

/// Correlate the daemon's selected UDID with the physical Apple USB attachment.
/// USB descriptors may omit the dash after the first eight hexadecimal digits
/// of modern 24-digit UDIDs. Do not perform arbitrary punctuation stripping.
pub(crate) fn canonical_udid(s: &str) -> Option<String> {
    let mut s = s.to_owned();
    if s.len() == 25 && s.as_bytes()[8] == b'-' {
        s.remove(8);
    }
    if !matches!(s.len(), 24 | 40) || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(s.to_ascii_lowercase())
}

fn check_udid(device: &Path, udid: &str) -> io::Result<()> {
    let expected = canonical_udid(udid).ok_or_else(|| invalid("invalid Apple USB identifier"))?;
    if fs::read_to_string(device.join("idVendor"))?.trim() != "05ac"
        || canonical_udid(fs::read_to_string(device.join("serial"))?.trim()).as_deref() != Some(expected.as_str())
    {
        return Err(invalid("selected USB attachment does not match paired device"));
    }
    Ok(())
}

/// Read-only association between the selected paired phone and the explicitly
/// selected NCM function. The caller must still establish the AV descriptor
/// choice and revalidate before use. No network or USB mutations.
pub fn resolve_paired_host_ncm(selected: &HostUsbAttachment, udid: &str) -> io::Result<HostNcmInterface> {
    resolve_paired_host_ncm_at(Path::new("/sys/bus/usb/devices"), selected, udid)
}

fn resolve_paired_host_ncm_at(root: &Path, selected: &HostUsbAttachment, udid: &str) -> io::Result<HostNcmInterface> {
    let first = resolve_once(root, selected)?;
    check_udid(&first.0, udid)?;
    let second = resolve_once(root, selected)?;
    check_udid(&second.0, udid)?;
    if first != second {
        return Err(invalid("paired USB/NCM association changed"));
    }
    Ok(second.1)
}

/// Parse only usable, non-tentative link-local IPv6 addresses of this
/// exact Linux interface. A matching name with another index is stale.
fn ready_link_local(proc: &str, ncm: &HostNcmInterface, port: u16) -> io::Result<Vec<std::net::SocketAddrV6>> {
    use std::{
        collections::BTreeSet,
        net::{Ipv6Addr, SocketAddrV6},
    };
    let mut result = BTreeSet::new();
    for line in proc.lines() {
        let fields: Vec<_> = line.split_ascii_whitespace().collect();
        if fields.len() != 6 || fields[5] != ncm.name {
            continue;
        }
        let idx = u32::from_str_radix(fields[1], 16).map_err(|_| invalid("invalid IPv6 interface index"))?;
        if idx != ncm.ifindex {
            return Err(invalid("IPv6 interface index changed"));
        }
        let addr = u128::from_str_radix(fields[0], 16)
            .map(Ipv6Addr::from)
            .map_err(|_| invalid("invalid IPv6 address"))?;
        let scope = u32::from_str_radix(fields[3], 16).map_err(|_| invalid("invalid IPv6 scope"))?;
        let flags = u32::from_str_radix(fields[4], 16).map_err(|_| invalid("invalid IPv6 flags"))?;
        // OPTIMISTIC, DADFAILED, DEPRECATED, TENTATIVE.
        if addr.is_unicast_link_local() && scope == 0x20 && flags & (0x04 | 0x08 | 0x20 | 0x40) == 0 {
            result.insert(SocketAddrV6::new(addr, port, 0, idx));
        }
    }
    Ok(result.into_iter().collect())
}

pub(crate) fn host_link_local(ncm: &HostNcmInterface, port: u16) -> io::Result<Vec<std::net::SocketAddrV6>> {
    ready_link_local(&fs::read_to_string("/proc/net/if_inet6")?, ncm, port)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::symlink,
        sync::Mutex,
    };

    static NEXT: Mutex<u64> = Mutex::new(0);

    fn next_fixture_id() -> u64 {
        let mut next = NEXT.lock().unwrap();
        let value = *next;
        *next = value.wrapping_add(1);
        value
    }

    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "catplay-ncm-{}-{}",
                std::process::id(),
                next_fixture_id()
            ));
            fs::create_dir(&root).unwrap();
            Self(root)
        }
        fn file(&self, path: &str, data: &str) {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, data).unwrap();
        }
        fn device(&self, name: &str, devnum: u32, intf: u8, net: &str, ifindex: u32) {
            self.file(&format!("{name}/busnum"), "1");
            self.file(&format!("{name}/devnum"), &devnum.to_string());
            self.file(&format!("{name}/bConfigurationValue"), "6");
            let base = format!("{name}/{name}:6.{intf}");
            self.file(&format!("{base}/bInterfaceNumber"), &format!("{intf:02x}"));
            self.file(&format!("{base}/bInterfaceClass"), "02");
            self.file(&format!("{base}/bInterfaceSubClass"), "0d");
            self.file(&format!("{base}/net/{net}/ifindex"), &ifindex.to_string());
            let driver = self.0.join("drivers/cdc_ncm");
            fs::create_dir_all(&driver).unwrap();
            symlink(driver, self.0.join(format!("{base}/driver"))).unwrap();
        }
    }

    fn selected() -> HostUsbAttachment {
        HostUsbAttachment {
            sysname: "1-2".into(),
            busnum: 1,
            devnum: 9,
            control_interface: 10,
        }
    }

    #[test]
    fn selects_exact_attachment_and_control_function() {
        let f = Fixture::new();
        f.device("1-2", 9, 10, "enxav", 20);
        f.device("1-2", 9, 5, "enxother", 21);
        f.device("1-3", 11, 10, "enxwrong", 22);
        assert_eq!(
            resolve_host_ncm_at(&f.0, &selected()).unwrap(),
            HostNcmInterface {
                name: "enxav".into(),
                ifindex: 20
            }
        );
    }

    #[test]
    fn rejects_reenumerated_device_and_wrong_configuration() {
        let f = Fixture::new();
        f.device("1-2", 9, 10, "enxav", 20);
        f.file("1-2/devnum", "11");
        assert!(resolve_host_ncm_at(&f.0, &selected()).is_err());
        f.file("1-2/devnum", "9");
        f.file("1-2/bConfigurationValue", "5");
        assert!(resolve_host_ncm_at(&f.0, &selected()).is_err());
    }

    #[test]
    fn rejects_ambiguous_or_wrong_class_or_driver() {
        let f = Fixture::new();
        f.device("1-2", 9, 10, "enxav", 20);
        f.file("1-2/1-2:6.10/net/another/ifindex", "21");
        assert!(resolve_host_ncm_at(&f.0, &selected()).is_err());
        fs::remove_dir_all(f.0.join("1-2/1-2:6.10/net/another")).unwrap();
        f.file("1-2/1-2:6.10/bInterfaceSubClass", "06");
        assert!(resolve_host_ncm_at(&f.0, &selected()).is_err());
        f.file("1-2/1-2:6.10/bInterfaceSubClass", "0d");
        fs::remove_file(f.0.join("1-2/1-2:6.10/driver")).unwrap();
        assert!(resolve_host_ncm_at(&f.0, &selected()).is_err());
    }

    #[test]
    fn rejects_path_traversal_and_missing_expected_function() {
        let f = Fixture::new();
        f.device("1-2", 9, 5, "enxother", 21);
        assert!(resolve_host_ncm_at(&f.0, &selected()).is_err());
        let mut bad = selected();
        bad.sysname = "../1-2".into();
        assert!(resolve_host_ncm_at(&f.0, &bad).is_err());
    }
    #[test]
    fn paired_resolver_checks_vendor_serial_and_modern_udid_format() {
        let f = Fixture::new();
        f.device("1-2", 9, 10, "enxav", 20);
        f.device("1-3", 11, 10, "enxwrong", 21);
        let udid = "00008140-0011223344556677";
        f.file("1-2/idVendor", "05ac");
        f.file("1-2/serial", "000081400011223344556677");
        assert_eq!(
            resolve_paired_host_ncm_at(&f.0, &selected(), udid)
                .unwrap()
                .ifindex,
            20
        );
        f.file("1-2/serial", "000081400011223344556678");
        assert!(resolve_paired_host_ncm_at(&f.0, &selected(), udid).is_err());
        f.file("1-2/serial", "000081400011223344556677");
        f.file("1-2/idVendor", "1234");
        assert!(resolve_paired_host_ncm_at(&f.0, &selected(), udid).is_err());
        assert!(canonical_udid("0000-81400011223344556677").is_none());
        assert!(canonical_udid("00008140--0011223344556677").is_none());
        assert!(canonical_udid("abc").is_none());
    }
    #[test]
    fn link_local_requires_ready_address_and_exact_index() {
        let ncm = HostNcmInterface {
            name: "enxav".into(),
            ifindex: 20,
        };
        let lines = "fe800000000000000000000000000001 14 40 20 80 enxav\nfe800000000000000000000000000002 14 40 20 40 enxav\nfe800000000000000000000000000003 15 40 20 80 other";
        assert_eq!(
            ready_link_local(lines, &ncm, 7000).unwrap(),
            vec!["[fe80::1%20]:7000".parse().unwrap()]
        );
        assert!(ready_link_local("fe800000000000000000000000000001 15 40 20 80 enxav", &ncm, 7000).is_err());
        assert!(
            ready_link_local("fe800000000000000000000000000001 14 40 20 08 enxav", &ncm, 7000)
                .unwrap()
                .is_empty()
        );
    }
    #[test]
    fn optimistic_addresses_are_not_ready() {
        let ncm = HostNcmInterface {
            name: "enxav".into(),
            ifindex: 20,
        };
        let line = "fe800000000000000000000000000001 14 40 20 84 enxav";
        assert!(ready_link_local(line, &ncm, 7000).unwrap().is_empty());
    }
}
