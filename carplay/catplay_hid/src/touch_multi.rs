use crate::TouchScreenSingleReport;

/// Two fixed transducer slots, each carrying a touch bit and absolute LE axes.
/// Not a Windows contact-count report. The caller must advertise this descriptor
/// for the session before transmitting these reports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TouchContact {
    pub down: bool,
    pub x: u16,
    pub y: u16,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TouchScreenMultiReport(pub [TouchContact; 2]);

impl TouchScreenMultiReport {
    pub fn to_bytes(self) -> [u8; 12] {
        let mut out = [0; 12];
        for (index, contact) in self.0.into_iter().enumerate() {
            let offset = index * 6;
            out[offset] = index as u8;
            out[offset + 1..offset + 6].copy_from_slice(&TouchScreenSingleReport::new(contact.down, contact.x, contact.y).to_bytes());
        }
        out
    }

    pub fn descriptor(width: u16, height: u16) -> [u8; 141] {
        // Extend CatPlay's existing finger collection with a one-byte
        // Digitizer Transducer Index field, then repeat the collection.
        let single = TouchScreenSingleReport::descriptor(width, height);
        let mut out = [0; 141];
        out[..6].copy_from_slice(&single[..6]);
        for offset in [6, 73] {
            out[offset..offset + 8].copy_from_slice(&single[6..14]);
            out[offset + 8..offset + 20].copy_from_slice(&[
                0x09, 0x38, // Usage (Transducer Index)
                0x15, 0x00, // Logical Minimum (0)
                0x25, 0x01, // Logical Maximum (1)
                0x75, 0x08, // Report Size (8)
                0x95, 0x01, // Report Count (1)
                0x81, 0x02, // Input (Data, Variable, Absolute)
            ]);
            out[offset + 20..offset + 67].copy_from_slice(&single[14..61]);
        }
        out[140] = 0xc0;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_slots_and_independent_release() {
        let mut report = TouchScreenMultiReport([
            TouchContact {
                down: true,
                x: 0x1234,
                y: 0x5678,
            },
            TouchContact {
                down: true,
                x: 0xabcd,
                y: 0x1020,
            },
        ]);
        assert_eq!(report.to_bytes(), [0, 1, 0x34, 0x12, 0x78, 0x56, 1, 1, 0xcd, 0xab, 0x20, 0x10]);
        report.0[0].down = false;
        assert_eq!(report.to_bytes(), [0, 0, 0x34, 0x12, 0x78, 0x56, 1, 1, 0xcd, 0xab, 0x20, 0x10]);
        report.0[1].down = false;
        assert_eq!(report.to_bytes()[7], 0);
    }

    #[test]
    fn descriptor_has_two_48_bit_collections_with_matching_geometry() {
        let desc = TouchScreenMultiReport::descriptor(0x1234, 0x5678);
        assert_eq!(&desc[6..73], &desc[73..140]);
        assert_eq!(&desc[0x33..0x35], &[0x34, 0x12]);
        assert_eq!(&desc[0x40..0x42], &[0x78, 0x56]);
        assert_eq!(&desc[0x76..0x78], &[0x34, 0x12]);
        assert_eq!(&desc[0x83..0x85], &[0x78, 0x56]);
        // The transducer index is 0 or 1, in both collections. An inherited
        // range would make the two identical fields describe different ranges.
        for offset in [16, 83] {
            assert_eq!(&desc[offset..offset + 4], &[0x15, 0x00, 0x25, 0x01]);
        }
        // Application collection plus one logical collection per contact,
        // all closed: the descriptor must not rely on the report size alone.
        assert_eq!(&[desc[72], desc[139], desc[140]], &[0xc0, 0xc0, 0xc0]);
        let mut size = 0;
        let mut count = 0;
        let mut bits = 0;
        let mut i = 0;
        while i < desc.len() {
            let prefix = desc[i];
            let n = match prefix & 3 {
                3 => 4,
                n => usize::from(n),
            };
            match prefix {
                0x75 => size = usize::from(desc[i + 1]),
                0x95 => count = usize::from(desc[i + 1]),
                0x81 => bits += size * count,
                _ => (),
            }
            i += n + 1;
        }
        assert_eq!(bits, 96);
    }
}
