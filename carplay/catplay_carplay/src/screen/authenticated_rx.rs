//! Restricted, receive-only adapter to CatPlay's existing ChaCha codec.
//! Pictures are authenticated by the codec; configuration is NOT AEAD
//! protected by this wire protocol. The control connection must authorize
//! the receiver and bind the socket before creating this decoder.
use crate::{
    rtsp_frame::{RtspError, RtspResult},
    screen::{ScreenFlag, ScreenFrameCodec, ScreenFrameHeader, ScreenOpCode},
};
use bytes::BytesMut;

const TAG_BYTES: usize = 16;
const MAX_CONFIG: usize = 8224;
const MAX_REPORT: usize = 65536;

/// Cannot be constructed externally from an arbitrary ScreenFrame.
pub struct AuthenticatedPicture {
    timestamp: u64,
    payload: BytesMut,
}

impl AuthenticatedPicture {
    pub fn timestamp(&self) -> u64 {
        self.timestamp
    }
    pub fn into_payload(self) -> BytesMut {
        self.payload
    }
}

pub enum RestrictedScreenEvent {
    /// Cleartext, untrusted codec metadata; must be validated.
    Configuration(BytesMut),
    Picture(AuthenticatedPicture),
    Ignored,
    Suspended,
}

pub struct AuthenticatedScreenDecoder {
    codec: Option<ScreenFrameCodec>,
    max_picture: usize,
}

impl AuthenticatedScreenDecoder {
    pub fn new(shared_secret: [u8; 32], stream_id: u64, max_picture: usize) -> RtspResult<Self> {
        if !(6..=2 * 1024 * 1024).contains(&max_picture) || stream_id == 0 {
            return Err(RtspError::ProtocolViolation("invalid restricted screen bounds"));
        }
        // Never enable best-effort authentication or speculative prefetch.
        Ok(Self {
            codec: Some(ScreenFrameCodec::chacha(shared_secret, stream_id, true)),
            max_picture,
        })
    }

    pub fn is_terminal(&self) -> bool {
        self.codec.is_none()
    }
    pub fn invalidate(&mut self) {
        self.codec.take();
    }

    /// Caller owns a bounded incremental read buffer. This function does
    /// not reserve based on the header or decrypt incomplete records.
    /// On a terminal result/error the caller closes the socket and revokes
    /// display ownership. A partial-record deadline is owned by the caller.
    pub fn decode(&mut self, input: &mut BytesMut) -> RtspResult<Option<RestrictedScreenEvent>> {
        if self.is_terminal() {
            return Err(RtspError::Closed);
        }
        let result = self.decode_inner(input);
        if result.is_err() {
            self.invalidate();
        }
        result
    }

    fn decode_inner(&mut self, input: &mut BytesMut) -> RtspResult<Option<RestrictedScreenEvent>> {
        let Some(h) = ScreenFrameHeader::from_bytes(input) else {
            return Ok(None);
        };
        let size = h.body_size as usize;
        let flags = ScreenFlag::from_bits_truncate(h.small_param[1]);
        let maximum = match h.opcode {
            ScreenOpCode::VideoFrame => {
                if size <= TAG_BYTES {
                    return Err(RtspError::ProtocolViolation("missing authenticated picture body"));
                }
                self.max_picture + TAG_BYTES
            }
            ScreenOpCode::VideoConfig => {
                // Wire option byte 6 signals suspension/clear-screen.
                // Honor even if the rest of the record has not arrived.
                if flags.intersects(ScreenFlag::Suspended | ScreenFlag::ClearScreen) {
                    self.invalidate();
                    return Ok(Some(RestrictedScreenEvent::Suspended));
                }
                // Only raw avcC (not sample-entry/HEVC) in this profile.
                if flags.contains(ScreenFlag::UseFormatDescription) || size < 7 {
                    return Err(RtspError::ProtocolViolation("unsupported restricted configuration"));
                }
                MAX_CONFIG.min(self.max_picture)
            }
            ScreenOpCode::KeepAlive if size == 0 => 0,
            ScreenOpCode::KeepAliveWithBody => MAX_REPORT.min(self.max_picture),
            _ => return Err(RtspError::ProtocolViolation("unsupported restricted screen opcode")),
        };
        if size > maximum {
            return Err(RtspError::PayloadTooBig(size, maximum));
        }
        let total = ScreenFrameHeader::size() + size;
        if input.len() < total {
            return Ok(None);
        }
        let mut record = input.split_to(total);
        let decoded = self
            .codec
            .as_mut()
            .ok_or(RtspError::Closed)?
            .decode(&mut record)?
            .ok_or(RtspError::ProtocolViolation("complete screen record not decoded"))?;
        if !record.is_empty() {
            return Err(RtspError::ProtocolViolation("unconsumed screen record"));
        }
        match h.opcode {
            ScreenOpCode::VideoFrame => {
                if decoded.chacha_tag_buf.len() != TAG_BYTES || decoded.data.len() != size - TAG_BYTES {
                    return Err(RtspError::ProtocolViolation("invalid authenticated picture"));
                }
                Ok(Some(RestrictedScreenEvent::Picture(AuthenticatedPicture {
                    timestamp: decoded.header.params[0].as_u64(),
                    payload: decoded.data,
                })))
            }
            ScreenOpCode::VideoConfig => Ok(Some(RestrictedScreenEvent::Configuration(decoded.data))),
            _ => Ok(Some(RestrictedScreenEvent::Ignored)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::{ScreenFrame, Value64};
    const SECRET: [u8; 32] = [7; 32];
    const STREAM: u64 = 42;
    fn receiver() -> AuthenticatedScreenDecoder {
        AuthenticatedScreenDecoder::new(SECRET, STREAM, 512 * 1024).unwrap()
    }
    fn record(sender: &mut ScreenFrameCodec, timestamp: u64) -> BytesMut {
        let mut h = ScreenFrameHeader {
            opcode: ScreenOpCode::VideoFrame,
            ..Default::default()
        };
        h.params[0] = Value64::from_u64(timestamp);
        let f = ScreenFrame::new(h, BytesMut::from(&b"authenticated picture"[..]));
        let mut wire = BytesMut::new();
        sender.encode(f, &mut wire).unwrap();
        wire
    }
    #[test]
    fn authenticated_picture_roundtrip_and_fragmentation() {
        let mut sender = ScreenFrameCodec::chacha(SECRET, STREAM, false);
        let wire = record(&mut sender, 42);
        for n in 0..wire.len() {
            let mut decoder = receiver();
            let mut prefix = BytesMut::from(&wire[..n]);
            assert!(decoder.decode(&mut prefix).unwrap().is_none());
            prefix.extend_from_slice(&wire[n..]);
            match decoder.decode(&mut prefix).unwrap().unwrap() {
                RestrictedScreenEvent::Picture(p) => {
                    assert_eq!(p.timestamp(), 42);
                    assert_eq!(&p.into_payload()[..], b"authenticated picture");
                }
                _ => panic!("unexpected event"),
            }
            assert!(prefix.is_empty());
        }
    }
    #[test]
    fn authenticated_header_body_and_tag_tampering_is_terminal() {
        let mut sender = ScreenFrameCodec::chacha(SECRET, STREAM, false);
        let wire = record(&mut sender, 42);
        for index in [8, 128, wire.len() - 1] {
            let mut modified = wire.clone();
            modified[index] ^= 1;
            let mut decoder = receiver();
            assert!(decoder.decode(&mut modified).is_err());
            assert!(decoder.is_terminal());
            assert!(decoder.decode(&mut wire.clone()).is_err());
        }
    }
    #[test]
    fn replay_rejected_and_clear_config_not_authenticated_picture() {
        let mut sender = ScreenFrameCodec::chacha(SECRET, STREAM, false);
        let wire = record(&mut sender, 42);
        let mut decoder = receiver();
        let mut header = ScreenFrameHeader {
            opcode: ScreenOpCode::VideoConfig,
            body_size: 7,
            ..Default::default()
        };
        let mut config = BytesMut::new();
        header.write(&mut config);
        config.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7]);
        assert!(matches!(
            decoder.decode(&mut config).unwrap(),
            Some(RestrictedScreenEvent::Configuration(_))
        ));
        assert!(matches!(
            decoder.decode(&mut wire.clone()).unwrap(),
            Some(RestrictedScreenEvent::Picture(_))
        ));
        assert!(decoder.decode(&mut wire.clone()).is_err());
        header.small_param[1] = ScreenFlag::ClearScreen.bits();
        let mut suspend = BytesMut::new();
        header.write(&mut suspend);
        let mut decoder = receiver();
        assert!(matches!(
            decoder.decode(&mut suspend).unwrap(),
            Some(RestrictedScreenEvent::Suspended)
        ));
        assert!(decoder.is_terminal());
    }
    #[test]
    fn oversized_picture_and_short_tag_rejected_at_header() {
        for size in [16, 524288 + 17, u32::MAX] {
            let mut d = receiver();
            let h = ScreenFrameHeader {
                opcode: ScreenOpCode::VideoFrame,
                body_size: size,
                ..Default::default()
            };
            let mut b = BytesMut::new();
            h.write(&mut b);
            let cap = b.capacity();
            assert!(d.decode(&mut b).is_err());
            assert!(d.is_terminal());
            assert_eq!(b.capacity(), cap);
        }
    }
}
