extern crate alloc;

use alloc::vec::Vec;
use core::fmt::{self, Debug};

use crate::decoder::{CsmPayloadEncode, CsmWriter};

/// Represents a decoded CSM packet with unknown id and raw payload data.
///
/// It can be freely written to another socket in a "proxy" mode if desired.
#[derive(Clone, PartialEq, Eq)]
pub struct CsmUnknownPacket(pub u16, pub Vec<u8>);

impl CsmUnknownPacket {
    pub fn id(&self) -> u16 {
        self.0
    }

    pub fn payload(&self) -> &Vec<u8> {
        &self.1
    }

    /// Build an unknown-packet wrapper for a registry fallback without panicking.
    pub fn from_bytes(id: u16, data: Option<&[u8]>) -> Self {
        Self(id, data.map(Into::into).unwrap_or_default())
    }
}

impl CsmPayloadEncode for CsmUnknownPacket {
    fn encode_to_bytes(&self, writer: &mut CsmWriter) {
        writer.write_data_chunk(self.payload());
    }
}

impl Debug for CsmUnknownPacket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Unknown payloads may contain private metadata; never dump raw bytes.
        write!(f, "CsmUnknownPacket({:#06X}) {{ len: {} }}", self.0, self.1.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_dumps_unknown_payload_bytes() {
        let packet = CsmUnknownPacket::from_bytes(0x1234, Some(&[0xde, 0xad, 0xbe, 0xef]));
        let rendered = format!("{packet:?}");
        assert_eq!(rendered, "CsmUnknownPacket(0x1234) { len: 4 }");
        assert!(!rendered.contains("de"));
        assert!(!rendered.contains("222"));
    }
}
