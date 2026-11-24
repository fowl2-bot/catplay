use super::Error;
use std::ops::Range;

pub(super) const START: [u8; 4] = [0, 0, 0, 1];
const MAX_DATAGRAM: usize = 65_507;

/// Stream parameters must come from an authenticated receiver control plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamId {
    ssrc: u32,
    payload_type: u8,
}

impl StreamId {
    pub fn new(ssrc: u32, payload_type: u8) -> Result<Self, Error> {
        if payload_type > 127 {
            return Err(Error::PayloadType);
        }
        Ok(Self { ssrc, payload_type })
    }
}

/// Hard allocation limits, chosen by the embedding application.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    bytes: usize,
    nals: usize,
    packets: usize,
}

impl Limits {
    pub fn new(bytes: usize, nals: usize, packets: usize) -> Result<Self, Error> {
        if !(6..=2 * 1024 * 1024).contains(&bytes) || !(1..=256).contains(&nals) || !(1..=4096).contains(&packets) {
            return Err(Error::Budget);
        }
        Ok(Self { bytes, nals, packets })
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            bytes: 512 * 1024,
            nals: 64,
            packets: 1024,
        }
    }
}

#[derive(Debug)]
pub struct Packet<'a> {
    pub sequence: u16,
    pub timestamp: u32,
    pub marker: bool,
    pub payload: &'a [u8],
}

impl<'a> Packet<'a> {
    pub fn parse(data: &'a [u8], stream: StreamId) -> Result<Self, Error> {
        if !(12..=MAX_DATAGRAM).contains(&data.len()) || data[0] >> 6 != 2 {
            return Err(Error::Header);
        }
        if data[1] & 127 != stream.payload_type {
            return Err(Error::PayloadType);
        }
        if u32::from_be_bytes([data[8], data[9], data[10], data[11]]) != stream.ssrc {
            return Err(Error::ForeignStream);
        }
        let mut offset = 12 + 4 * usize::from(data[0] & 15);
        if offset > data.len() {
            return Err(Error::Header);
        }
        if data[0] & 16 != 0 {
            let extension = data.get(offset..offset + 4).ok_or(Error::Header)?;
            let words = u16::from_be_bytes([extension[2], extension[3]]);
            offset += 4 + 4 * usize::from(words);
        }
        let mut end = data.len();
        if data[0] & 32 != 0 {
            let pad = usize::from(data[end - 1]);
            if pad == 0 || pad > end {
                return Err(Error::Header);
            }
            end -= pad;
        }
        let payload = data
            .get(offset..end)
            .filter(|p| !p.is_empty())
            .ok_or(Error::Header)?;
        Ok(Self {
            sequence: u16::from_be_bytes([data[2], data[3]]),
            timestamp: u32::from_be_bytes([data[4], data[5], data[6], data[7]]),
            marker: data[1] & 128 != 0,
            payload,
        })
    }
}

/// A complete, marker-delimited AU with normalized four-byte Annex-B starts.
/// NAL ranges refer to the same allocation; fragmented NALs are appended in
/// place. No separate full-size fragment buffer or per-NAL copies.
#[derive(Debug)]
pub struct AccessUnit {
    pub(super) timestamp: u32,
    pub(super) data: Vec<u8>,
    pub(super) nals: Vec<Range<usize>>,
}

impl AccessUnit {
    pub fn timestamp(&self) -> u32 {
        self.timestamp
    }
    pub fn annex_b(&self) -> &[u8] {
        &self.data
    }
    pub fn nals(&self) -> impl ExactSizeIterator<Item = &[u8]> {
        self.nals.iter().map(|r| &self.data[r.clone()])
    }
}

#[derive(Debug)]
struct Fragment {
    start: usize,
    header: u8,
}

/// Strict in-order RFC 6184 packetization mode 1 (single, STAP-A, FU-A).
/// Initial synchronization discards through a marker. Errors invalidate all
/// partial state. On a discontinuity, the embedding session must also discard
/// downstream configuration and wait for a fresh IDR. No jitter buffer.
pub struct Depacketizer {
    stream: StreamId,
    limits: Limits,
    next_seq: Option<u16>,
    synced: bool,
    timestamp: Option<u32>,
    data: Vec<u8>,
    nals: Vec<Range<usize>>,
    fragment: Option<Fragment>,
    packets: usize,
}

impl Depacketizer {
    pub fn new(stream: StreamId, limits: Limits) -> Self {
        Self {
            stream,
            limits,
            next_seq: None,
            synced: false,
            timestamp: None,
            data: Vec::new(),
            nals: Vec::new(),
            fragment: None,
            packets: 0,
        }
    }

    pub fn reset(&mut self) {
        self.next_seq = None;
        self.synced = false;
        self.timestamp = None;
        self.data.clear();
        self.nals.clear();
        self.fragment = None;
        self.packets = 0;
    }

    pub fn buffered_bytes(&self) -> usize {
        self.data.len()
    }

    pub fn push(&mut self, datagram: &[u8]) -> Result<Option<AccessUnit>, Error> {
        let p = match Packet::parse(datagram, self.stream) {
            Ok(p) => p,
            Err(e @ (Error::ForeignStream | Error::PayloadType)) => return Err(e),
            Err(e) => {
                self.reset();
                return Err(e);
            }
        };
        let result = self.push_packet(p);
        if result.is_err() {
            self.reset();
        }
        result
    }

    fn push_packet(&mut self, p: Packet<'_>) -> Result<Option<AccessUnit>, Error> {
        if self.next_seq.is_some_and(|seq| seq != p.sequence) {
            return Err(Error::Sequence);
        }
        self.next_seq = Some(p.sequence.wrapping_add(1));
        if !self.synced {
            self.synced = p.marker;
            return Ok(None);
        }
        if self.timestamp.is_some_and(|ts| ts != p.timestamp) {
            return Err(Error::Timestamp);
        }
        self.timestamp = Some(p.timestamp);
        self.packets += 1;
        if self.packets > self.limits.packets {
            return Err(Error::Budget);
        }
        self.payload(p.payload)?;
        if !p.marker {
            return Ok(None);
        }
        if self.fragment.is_some() || self.nals.is_empty() {
            return Err(Error::Packetization);
        }
        let unit = AccessUnit {
            timestamp: p.timestamp,
            data: std::mem::take(&mut self.data),
            nals: std::mem::take(&mut self.nals),
        };
        self.timestamp = None;
        self.packets = 0;
        Ok(Some(unit))
    }

    fn reserve(&mut self, more: usize) -> Result<(), Error> {
        let total = self.data.len().checked_add(more).ok_or(Error::Budget)?;
        if total > self.limits.bytes {
            return Err(Error::Budget);
        }
        // Control geometric growth so capacity stays within the configured cap.
        if total > self.data.capacity() {
            let target = total
                .max(self.data.capacity().saturating_mul(2))
                .min(self.limits.bytes);
            self.data
                .try_reserve_exact(target - self.data.len())
                .map_err(|_| Error::Budget)?;
        }
        Ok(())
    }

    fn start_nal(&mut self, bytes: usize) -> Result<usize, Error> {
        if self.nals.len() >= self.limits.nals {
            return Err(Error::Budget);
        }
        self.reserve(START.len().checked_add(bytes).ok_or(Error::Budget)?)?;
        self.nals.try_reserve_exact(1).map_err(|_| Error::Budget)?;
        self.data.extend_from_slice(&START);
        Ok(self.data.len())
    }

    fn check_nal(nal: &[u8]) -> Result<(), Error> {
        if nal.len() < 2 || nal[0] & 128 != 0 || !(1..=23).contains(&(nal[0] & 31)) || nal.windows(3).any(|w| w == [0, 0, 1]) {
            return Err(Error::Nal);
        }
        Ok(())
    }

    fn add_nal(&mut self, nal: &[u8]) -> Result<(), Error> {
        Self::check_nal(nal)?;
        let start = self.start_nal(nal.len())?;
        self.data.extend_from_slice(nal);
        self.nals.push(start..self.data.len());
        Ok(())
    }

    fn payload(&mut self, payload: &[u8]) -> Result<(), Error> {
        let head = payload[0];
        let kind = head & 31;
        if head & 128 != 0 {
            return Err(Error::Nal);
        }
        if self.fragment.is_some() && kind != 28 {
            return Err(Error::Packetization);
        }
        match kind {
            1..=23 => self.add_nal(payload),
            24 => {
                let mut rest = &payload[1..];
                if rest.is_empty() {
                    return Err(Error::Packetization);
                }
                while !rest.is_empty() {
                    let len = rest.get(..2).ok_or(Error::Packetization)?;
                    let len = usize::from(u16::from_be_bytes([len[0], len[1]]));
                    let nal = rest.get(2..2 + len).ok_or(Error::Packetization)?;
                    self.add_nal(nal)?;
                    rest = &rest[2 + len..];
                }
                Ok(())
            }
            28 => self.fragment(payload),
            _ => Err(Error::Packetization),
        }
    }

    fn fragment(&mut self, p: &[u8]) -> Result<(), Error> {
        if p.len() < 3 {
            return Err(Error::Packetization);
        }
        let control = p[1];
        let start = control & 128 != 0;
        let end = control & 64 != 0;
        let header = (p[0] & 224) | (control & 31);
        if control & 32 != 0 || (start && end) || !(1..=23).contains(&(header & 31)) {
            return Err(Error::Packetization);
        }
        if start {
            if self.fragment.is_some() {
                return Err(Error::Packetization);
            }
            let offset = self.start_nal(p.len() - 1)?;
            self.data.push(header);
            self.fragment = Some(Fragment { start: offset, header });
        }
        let fragment = self.fragment.as_ref().ok_or(Error::Packetization)?;
        if fragment.header != header {
            return Err(Error::Packetization);
        }
        let offset = fragment.start;
        self.reserve(p.len() - 2)?;
        self.data.extend_from_slice(&p[2..]);
        if end {
            Self::check_nal(&self.data[offset..])?;
            self.nals.push(offset..self.data.len());
            self.fragment = None;
        }
        Ok(())
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    pub(crate) fn packet(seq: u16, ts: u32, marker: bool, payload: &[u8]) -> Vec<u8> {
        let mut v = vec![128, 96 | if marker { 128 } else { 0 }];
        v.extend(seq.to_be_bytes());
        v.extend(ts.to_be_bytes());
        v.extend(42u32.to_be_bytes());
        v.extend(payload);
        v
    }
    pub(crate) fn stap(nals: &[&[u8]]) -> Vec<u8> {
        let mut v = vec![0x78];
        for n in nals {
            v.extend((n.len() as u16).to_be_bytes());
            v.extend(*n);
        }
        v
    }
    pub(crate) fn dep(limits: Limits) -> Depacketizer {
        let mut d = Depacketizer::new(StreamId::new(42, 96).unwrap(), limits);
        assert!(d.push(&packet(0, 0, true, &[0x41, 1])).unwrap().is_none());
        d
    }
    #[test]
    fn single_stap_and_fu() {
        let mut d = dep(Limits::default());
        let a = d.push(&packet(1, 100, true, &[0x41, 1])).unwrap().unwrap();
        assert_eq!(a.annex_b(), &[0, 0, 0, 1, 0x41, 1]);
        let a = d
            .push(&packet(2, 200, true, &stap(&[&[0x67, 1], &[0x68, 2]])))
            .unwrap()
            .unwrap();
        assert_eq!(a.nals().collect::<Vec<_>>(), [&[0x67, 1][..], &[0x68, 2]]);
        assert!(
            d.push(&packet(3, 300, false, &[0x7c, 0x85, 1]))
                .unwrap()
                .is_none()
        );
        assert!(
            d.push(&packet(4, 300, false, &[0x7c, 0x05, 2]))
                .unwrap()
                .is_none()
        );
        let a = d
            .push(&packet(5, 300, true, &[0x7c, 0x45, 3]))
            .unwrap()
            .unwrap();
        assert_eq!(a.nals().next(), Some(&[0x65, 1, 2, 3][..]));
    }
    #[test]
    fn discontinuity_discards_partial() {
        let mut d = dep(Limits::default());
        d.push(&packet(1, 100, false, &[0x7c, 0x85, 1])).unwrap();
        assert_eq!(d.push(&packet(3, 100, true, &[0x7c, 0x45, 2])).unwrap_err(), Error::Sequence);
        assert_eq!(d.buffered_bytes(), 0);
        assert!(d.push(&packet(4, 200, true, &[0x41, 1])).unwrap().is_none());
        assert!(d.push(&packet(5, 300, true, &[0x41, 1])).unwrap().is_some());
    }
    #[test]
    fn limits_include_fragment_and_prefix() {
        let mut d = dep(Limits::new(8, 1, 2).unwrap());
        d.push(&packet(1, 100, false, &[0x7c, 0x85, 1, 2])).unwrap();
        assert_eq!(
            d.push(&packet(2, 100, true, &[0x7c, 0x45, 3, 4]))
                .unwrap_err(),
            Error::Budget
        );
        assert_eq!(d.buffered_bytes(), 0);
        let mut d = dep(Limits::new(20, 1, 2).unwrap());
        assert_eq!(
            d.push(&packet(1, 100, true, &stap(&[&[0x67, 1], &[0x68, 1]])))
                .unwrap_err(),
            Error::Budget
        );
    }
    #[test]
    fn malformed_never_emits_partial_au() {
        for p in [
            &[0x78][..],
            &[0x78, 0, 2, 0x67],
            &[0x7c, 0xc5, 1],
            &[0x7c, 0x45, 1],
            &[0x65, 0, 0, 1],
            &[0x7c, 0x85, 1],
        ] {
            let mut d = dep(Limits::default());
            assert!(d.push(&packet(1, 100, true, p)).is_err());
            assert_eq!(d.buffered_bytes(), 0);
        }
    }
    #[test]
    fn sequence_wrap_and_foreign_stream() {
        let mut d = Depacketizer::new(StreamId::new(42, 96).unwrap(), Limits::default());
        d.push(&packet(u16::MAX, 0, true, &[0x41, 1])).unwrap();
        let mut foreign = packet(0, 1, true, &[0x41, 1]);
        foreign[11] = 99;
        assert_eq!(d.push(&foreign).unwrap_err(), Error::ForeignStream);
        assert!(d.push(&packet(0, 1, true, &[0x41, 1])).unwrap().is_some());
    }
    #[test]
    fn extension_and_padding() {
        let mut p = packet(1, 2, true, &[]);
        p[0] = 0xb1;
        p.extend([0, 0, 0, 1, 0xbe, 0xde, 0, 1, 1, 2, 3, 4, 0x41, 1, 0, 2]);
        assert_eq!(
            Packet::parse(&p, StreamId::new(42, 96).unwrap())
                .unwrap()
                .payload,
            &[0x41, 1]
        );
        *p.last_mut().unwrap() = 255;
        assert_eq!(Packet::parse(&p, StreamId::new(42, 96).unwrap()).unwrap_err(), Error::Header);
    }
}
