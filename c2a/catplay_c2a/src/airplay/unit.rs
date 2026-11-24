//! Transport-independent, normalized H.264 access units.
use super::Error;
use std::ops::Range;

pub(super) const START: [u8; 4] = [0, 0, 0, 1];

/// One complete access unit with normalized four-byte Annex-B starts.
/// NAL ranges refer to the same allocation; fragmented NALs are appended in
/// place. No separate full-size fragment buffer or per-NAL copies.
#[derive(Debug)]
pub struct AccessUnit {
    pub(super) timestamp: u32,
    pub(super) data: Vec<u8>,
    pub(super) nals: Vec<Range<usize>>,
}

impl AccessUnit {
    /// RTP timestamp, or zero for native ingress (which carries Instant separately).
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

pub(super) fn check_nal(nal: &[u8]) -> Result<(), Error> {
    if nal.len() < 2 || nal[0] & 128 != 0 || !(1..=23).contains(&(nal[0] & 31)) || nal.windows(3).any(|w| w == [0, 0, 1]) {
        return Err(Error::Nal);
    }
    Ok(())
}
