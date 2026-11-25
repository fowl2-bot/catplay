//! Bounded native mirroring record framing. A peer must already have been
//! authorized by the control plane. Picture bytes are still encrypted;
//! this decoder neither decrypts nor authenticates the sender.
//!
//! The initial H.264-only subset follows the observed record types in the
//! pinned UxPlay receiver. Unsupported types/options terminate the epoch.
//! No attempt is made to resynchronize a damaged byte stream.
use super::{Error, Limits};
use std::{
    fmt,
    time::{Duration, Instant},
};

const HEADER_BYTES: usize = 128;
const CONFIG_BYTES: usize = 2 * 4096 + 32;
const REPORT_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Picture { keyframe_hint: bool },
    Configuration,
    Suspended,
    Heartbeat,
    Report,
}

#[derive(Clone, Copy)]
struct Header {
    kind: Kind,
    len: usize,
    raw_timestamp: u64,
}

impl Header {
    fn parse(bytes: &[u8; HEADER_BYTES], limits: Limits) -> Result<Self, Error> {
        let len = u32::from_le_bytes(bytes[..4].try_into().expect("fixed header")) as usize;
        let raw_timestamp = u64::from_le_bytes(bytes[8..16].try_into().expect("fixed header"));
        let kind = match bytes[4..8] {
            [0, hint @ (0 | 0x10), 0, 0] => Kind::Picture { keyframe_hint: hint != 0 },
            [1, 0, 0x16, 1] => Kind::Configuration,
            [1, 0, 0x56, 1] => Kind::Suspended,
            [2, 0, 0x1e | 0, 0] => Kind::Heartbeat,
            [5, 0, 0, 0] => Kind::Report,
            _ => return Err(Error::Unsupported),
        };
        match kind {
            Kind::Picture { .. } if !(1..=limits.bytes).contains(&len) => return Err(Error::Budget),
            Kind::Configuration if !(7..=CONFIG_BYTES.min(limits.bytes)).contains(&len) => return Err(Error::Configuration),
            Kind::Heartbeat if len != 0 => return Err(Error::Header),
            Kind::Report if len > REPORT_BYTES.min(limits.bytes) => return Err(Error::Budget),
            // Suspension revokes immediately on the complete header; its
            // payload is never read or allocated. The stream is terminal.
            _ => {}
        }
        Ok(Self { kind, len, raw_timestamp })
    }
}

/// Complete record, with opaque sender clock value. Picture hints are not
/// authoritative keyframe declarations; verify decrypted codec syntax.
/// Reports are skipped without allocation or parsing.
pub enum MirrorRecord {
    EncryptedPicture {
        raw_timestamp: u64,
        keyframe_hint: bool,
        payload: Vec<u8>,
    },
    Configuration {
        raw_timestamp: u64,
        avcc: Vec<u8>,
    },
    Heartbeat,
    Report {
        skipped_bytes: usize,
    },
    Suspended,
}

// Avoid accidentally logging video, configuration contents or sender timestamps.
impl fmt::Debug for MirrorRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EncryptedPicture { payload, .. } => f
                .debug_struct("EncryptedPicture")
                .field("bytes", &payload.len())
                .finish(),
            Self::Configuration { avcc, .. } => f
                .debug_struct("Configuration")
                .field("bytes", &avcc.len())
                .finish(),
            Self::Heartbeat => f.write_str("Heartbeat"),
            Self::Report { skipped_bytes } => f
                .debug_struct("Report")
                .field("skipped_bytes", skipped_bytes)
                .finish(),
            Self::Suspended => f.write_str("Suspended"),
        }
    }
}

/// Incremental decoder for one ordered TCP stream. The caller supplies
/// bounded read chunks, checks session authority before processing and
/// calls tick even during idle periods. Each call consumes at most one
/// record; any unconsumed bytes belong to the next call. On suspension or
/// failure the caller must revoke the source and close the connection.
pub struct MirrorDecoder {
    limits: Limits,
    timeout: Duration,
    header: [u8; HEADER_BYTES],
    header_len: usize,
    active: Option<Header>,
    received: usize,
    payload: Vec<u8>,
    partial_since: Option<Instant>,
    last_now: Option<Instant>,
    terminal: bool,
}

impl MirrorDecoder {
    pub fn new(limits: Limits, partial_timeout: Duration) -> Result<Self, Error> {
        if partial_timeout.is_zero() || partial_timeout > Duration::from_secs(10) {
            return Err(Error::Clock);
        }
        Ok(Self {
            limits,
            timeout: partial_timeout,
            header: [0; HEADER_BYTES],
            header_len: 0,
            active: None,
            received: 0,
            payload: Vec::new(),
            partial_since: None,
            last_now: None,
            terminal: false,
        })
    }

    pub fn is_terminal(&self) -> bool {
        self.terminal
    }

    /// Capacity retained by the decoder, excluding the caller's read chunk
    /// and any previously returned record.
    pub fn retained_bytes(&self) -> usize {
        self.payload.capacity()
    }

    pub fn invalidate(&mut self) {
        self.terminal = true;
        self.active = None;
        self.payload = Vec::new();
        self.header_len = 0;
        self.received = 0;
        self.partial_since = None;
    }

    pub fn tick(&mut self, now: Instant) -> Result<(), Error> {
        if self.terminal {
            return Err(Error::Epoch);
        }
        if self.last_now.is_some_and(|t| now < t)
            || self
                .partial_since
                .is_some_and(|t| now.saturating_duration_since(t) >= self.timeout)
        {
            self.invalidate();
            return Err(Error::Clock);
        }
        self.last_now = Some(now);
        Ok(())
    }

    /// Return consumed bytes and at most one record. Incomplete records are
    /// retained only until their absolute deadline, not extended by trickles.
    pub fn feed(&mut self, input: &[u8], now: Instant) -> Result<(usize, Option<MirrorRecord>), Error> {
        self.tick(now)?;
        let result = self.feed_inner(input, now);
        if result.is_err() {
            self.invalidate();
        }
        result
    }

    fn feed_inner(&mut self, input: &[u8], now: Instant) -> Result<(usize, Option<MirrorRecord>), Error> {
        if input.is_empty() {
            return Ok((0, None));
        }
        self.partial_since.get_or_insert(now);
        let mut used = 0;
        if self.active.is_none() {
            let count = (HEADER_BYTES - self.header_len).min(input.len());
            self.header[self.header_len..self.header_len + count].copy_from_slice(&input[..count]);
            self.header_len += count;
            used += count;
            if self.header_len < HEADER_BYTES {
                return Ok((used, None));
            }
            let h = Header::parse(&self.header, self.limits)?;
            self.header_len = 0;
            if h.kind == Kind::Suspended {
                self.invalidate();
                return Ok((used, Some(MirrorRecord::Suspended)));
            }
            if matches!(h.kind, Kind::Configuration | Kind::Picture { .. }) {
                self.payload
                    .try_reserve_exact(h.len)
                    .map_err(|_| Error::Budget)?;
                if self.payload.capacity() > self.limits.bytes {
                    return Err(Error::Budget);
                }
            }
            self.active = Some(h);
        }
        let h = self.active.expect("complete header");
        let count = (h.len - self.received).min(input.len() - used);
        if matches!(h.kind, Kind::Picture { .. } | Kind::Configuration) {
            self.payload.extend_from_slice(&input[used..used + count]);
        }
        self.received += count;
        used += count;
        if self.received != h.len {
            return Ok((used, None));
        }

        let record = match h.kind {
            Kind::Picture { keyframe_hint } => MirrorRecord::EncryptedPicture {
                raw_timestamp: h.raw_timestamp,
                keyframe_hint,
                payload: std::mem::take(&mut self.payload),
            },
            Kind::Configuration => MirrorRecord::Configuration {
                raw_timestamp: h.raw_timestamp,
                avcc: std::mem::take(&mut self.payload),
            },
            Kind::Heartbeat => MirrorRecord::Heartbeat,
            Kind::Report => MirrorRecord::Report { skipped_bytes: h.len },
            Kind::Suspended => unreachable!("handled before allocation"),
        };
        self.active = None;
        self.received = 0;
        self.partial_since = None;
        Ok((used, Some(record)))
    }

    /// EOF is terminal even at a record boundary. A truncated record is
    /// additionally a protocol error. Never admit more bytes after EOF.
    pub fn finish(&mut self) -> Result<(), Error> {
        let truncated = self.header_len != 0 || self.active.is_some();
        self.invalidate();
        if truncated { Err(Error::Header) } else { Ok(()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn header(len: u32, kind: [u8; 4], timestamp: u64) -> Vec<u8> {
        let mut b = vec![0; HEADER_BYTES];
        b[..4].copy_from_slice(&len.to_le_bytes());
        b[4..8].copy_from_slice(&kind);
        b[8..16].copy_from_slice(&timestamp.to_le_bytes());
        b
    }
    fn decoder() -> MirrorDecoder {
        MirrorDecoder::new(Limits::default(), Duration::from_millis(100)).unwrap()
    }

    #[test]
    fn every_split_and_coalesced_records() {
        let now = Instant::now();
        let mut input = header(5, [0, 0x10, 0, 0], 0x123456789abcdef0);
        input.extend([1, 2, 3, 4, 5]);
        let first_len = input.len();
        input.extend(header(0, [2, 0, 0x1e, 0], 0));
        for split in 0..first_len {
            let mut d = decoder();
            let (n, r) = d.feed(&input[..split], now).unwrap();
            assert_eq!(n, split);
            assert!(r.is_none());
            let (n, r) = d.feed(&input[split..], now).unwrap();
            assert_eq!(n, first_len - split);
            match r.unwrap() {
                MirrorRecord::EncryptedPicture {
                    raw_timestamp,
                    keyframe_hint,
                    payload,
                } => {
                    assert_eq!(raw_timestamp, 0x123456789abcdef0);
                    assert!(keyframe_hint);
                    assert_eq!(payload, [1, 2, 3, 4, 5]);
                }
                _ => panic!("wrong record"),
            }
            let (n, r) = d.feed(&input[first_len..], now).unwrap();
            assert_eq!(n, HEADER_BYTES);
            assert!(matches!(r, Some(MirrorRecord::Heartbeat)));
        }
    }

    #[test]
    fn oversize_and_unknown_header_fail_before_allocation() {
        let now = Instant::now();
        for h in [
            header(u32::MAX, [0, 0, 0, 0], 0),
            header(1024, [1, 0, 0x1e, 1], 0),
            header(0, [3, 0, 0, 0], 0),
            header(65_537, [5, 0, 0, 0], 0),
        ] {
            let mut d = decoder();
            assert!(d.feed(&h, now).is_err());
            assert_eq!(d.retained_bytes(), 0);
            assert!(d.is_terminal());
        }
    }

    #[test]
    fn reports_are_discarded_without_allocation() {
        let now = Instant::now();
        let mut d = decoder();
        let h = header(30_000, [5, 0, 0, 0], 0);
        assert!(d.feed(&h, now).unwrap().1.is_none());
        assert_eq!(d.retained_bytes(), 0);
        for _ in 0..2 {
            assert!(d.feed(&[0; 10_000], now).unwrap().1.is_none());
            assert_eq!(d.retained_bytes(), 0);
        }
        let r = d.feed(&[0; 10_000], now).unwrap().1;
        assert!(matches!(r, Some(MirrorRecord::Report { skipped_bytes: 30_000 })));
        assert_eq!(d.retained_bytes(), 0);
    }

    #[test]
    fn suspension_is_terminal_before_body() {
        let now = Instant::now();
        let mut d = decoder();
        let mut h = header(400, [1, 0, 0x56, 1], 0);
        h.extend([0; 10]);
        let (n, r) = d.feed(&h, now).unwrap();
        assert_eq!(n, HEADER_BYTES);
        assert!(matches!(r, Some(MirrorRecord::Suspended)));
        assert!(d.is_terminal());
        assert_eq!(d.retained_bytes(), 0);
        assert!(d.feed(&h[n..], now).is_err());
    }

    #[test]
    fn absolute_partial_deadline_and_truncated_eof() {
        let now = Instant::now();
        let h = header(400, [0, 0, 0, 0], 0);
        let mut d = decoder();
        d.feed(&h[..1], now).unwrap();
        d.feed(&h[1..], now + Duration::from_millis(99)).unwrap();
        assert_eq!(d.retained_bytes(), 400);
        assert_eq!(d.tick(now + Duration::from_millis(100)), Err(Error::Clock));
        assert_eq!(d.retained_bytes(), 0);
        let mut d = decoder();
        d.feed(&h, now).unwrap();
        assert_eq!(d.finish(), Err(Error::Header));
        assert!(d.is_terminal());
        let mut d = decoder();
        assert_eq!(d.finish(), Ok(()));
        assert!(d.feed(&h, now).is_err());
    }

    #[test]
    fn real_config_record_stages_native_ingress() {
        use super::super::native::{
            NativeVideoIngress,
            tests::{config, picture},
        };
        let now = Instant::now();
        let avcc = config(4);
        let mut wire = header(avcc.len() as u32, [1, 0, 0x16, 1], 42);
        wire.extend(avcc);
        let mut d = decoder();
        let r = d.feed(&wire, now).unwrap().1.unwrap();
        let mut i = NativeVideoIngress::new(5, Limits::default(), Duration::from_millis(500)).unwrap();
        match r {
            MirrorRecord::Configuration { raw_timestamp, avcc } => {
                assert_eq!(raw_timestamp, 42);
                i.configure(5, &avcc).unwrap();
            }
            _ => panic!("wrong record"),
        }
        assert!(
            i.push_picture(5, picture(5, 4), now, now)
                .unwrap()
                .unwrap()
                .frame
                .is_keyframe()
        );
    }
}
