//! Raw SDP data elements. WinRT supplies the service class and the protocol
//! descriptor with the RFCOMM channel allocated by the listener.
use macaddr::MacAddr6;
use std::io;

pub(crate) const SDP_ATTRIBUTES: &[(u32, &[u8])] = &[
    (0x0005, &[0x35, 3, 0x19, 0x10, 0x02]), // Public browse group
    (0x0008, &[0x08, 0xff]),                // Service availability
    (0x0009, &[0x35, 8, 0x35, 6, 0x19, 0x11, 0x01, 0x09, 0x01, 0x02]), // SPP 1.2
    (0x0100, b"\x25\x0cWireless iAP"),
];

pub(crate) fn mac_from_address(address: u64) -> io::Result<MacAddr6> {
    if address == 0 || address >> 48 != 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid Windows Bluetooth address"));
    }
    Ok(MacAddr6::from(<[u8; 6]>::try_from(&address.to_be_bytes()[2..]).unwrap()))
}

pub(crate) fn address_from_mac(mac: MacAddr6) -> u64 {
    let mut bytes = [0; 8];
    bytes[2..].copy_from_slice(mac.as_bytes());
    u64::from_be_bytes(bytes)
}

pub(crate) fn parse_host_name(name: &str) -> io::Result<MacAddr6> {
    let name = name.strip_prefix('(').and_then(|s| s.strip_suffix(')')).unwrap_or(name);
    let address = if name.len() == 12 {
        u64::from_str_radix(name, 16).ok()
    } else {
        name.parse::<MacAddr6>().ok().map(address_from_mac)
    };
    mac_from_address(address.unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bluetooth_address_preserves_display_byte_order() {
        let mac = "12:34:56:78:9A:BC".parse().unwrap();
        assert_eq!(mac_from_address(0x123456789abc).unwrap(), mac);
        assert_eq!(address_from_mac(mac), 0x123456789abc);
        for name in ["(12:34:56:78:9A:BC)", "12:34:56:78:9a:bc", "123456789abc"] {
            assert_eq!(parse_host_name(name).unwrap(), mac);
        }
        for name in ["", "localhost", "(12:34:56:78:9a:bc", "000000000000"] {
            assert!(parse_host_name(name).is_err());
        }
        assert!(mac_from_address(1 << 48).is_err());
    }

    #[test]
    fn sdp_adds_profile_metadata_without_overriding_winrt_channel() {
        assert_eq!(
            SDP_ATTRIBUTES.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [0x0005, 0x0008, 0x0009, 0x0100]
        );
        let profile = SDP_ATTRIBUTES[2].1;
        assert_eq!(profile, [0x35, 8, 0x35, 6, 0x19, 0x11, 0x01, 0x09, 0x01, 0x02]);
        let name = SDP_ATTRIBUTES[3].1;
        assert_eq!(name[0], 0x25);
        assert_eq!(usize::from(name[1]), name[2..].len());
        assert_eq!(&name[2..], b"Wireless iAP");
    }
}
