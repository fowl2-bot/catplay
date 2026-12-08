//! Bounded structural diagnostics for Annex-B access units. No payload or
//! raw parameter-set logging; NAL counts do not establish stitchability.
use std::time::{Duration, Instant};

pub(crate) struct BitstreamStats {
    hevc: bool,
    topology: super::topology::Topology,
    frames: u64,
    bytes: u64,
    nals: [u64; 64],
    multi_vcl: u64,
    max_vcl: u64,
    invalid_headers: u64,
    last_random_access: Option<Instant>,
    min_gap: Option<Duration>,
    max_gap: Option<Duration>,
    logged: Option<Instant>,
}

impl BitstreamStats {
    pub(crate) fn new(hevc: bool) -> Self {
        Self {
            hevc, topology: Default::default(), frames: 0, bytes: 0, nals: [0; 64], multi_vcl: 0, max_vcl: 0,
            invalid_headers: 0, last_random_access: None, min_gap: None,
            max_gap: None, logged: None,
        }
    }

    pub(crate) fn observe_nal(&mut self, nal: &[u8]) {
        self.topology.observe(self.hevc, nal);
    }

    pub(crate) fn observe(&mut self, nal_headers: impl Iterator<Item = (u8, Option<u8>)>, bytes: usize, pts: Instant) {
        let mut vcl = 0u64;
        let mut random_access = false;
        for (first, second) in nal_headers {
            if first & 0x80 != 0 || self.hevc && second.is_none_or(|b| b & 7 == 0) {
                self.invalid_headers = self.invalid_headers.saturating_add(1);
                continue;
            }
            let kind = usize::from(if self.hevc { (first >> 1) & 63 } else { first & 31 });
            self.nals[kind] = self.nals[kind].saturating_add(1);
            vcl += u64::from(if self.hevc { kind <= 31 } else { (1..=5).contains(&kind) });
            random_access |= if self.hevc { (16..=23).contains(&kind) } else { kind == 5 };
        }
        self.frames = self.frames.saturating_add(1);
        self.bytes = self.bytes.saturating_add(bytes as u64);
        self.multi_vcl = self.multi_vcl.saturating_add(u64::from(vcl > 1));
        self.max_vcl = self.max_vcl.max(vcl);
        if random_access {
            if let Some(gap) = self.last_random_access.and_then(|last| pts.checked_duration_since(last)) {
                self.min_gap = Some(self.min_gap.map_or(gap, |min| min.min(gap)));
                self.max_gap = Some(self.max_gap.map_or(gap, |max| max.max(gap)));
            }
            self.last_random_access = Some(pts);
        }
    }

    pub(crate) fn log_if_due(&mut self, now: Instant) {
        if self.logged.is_some_and(|last| now.saturating_duration_since(last) < Duration::from_secs(5)) {
            return;
        }
        self.logged = Some(now);
        eprintln!("video_wire_bitstream: codec={} access_units={} bytes={} multi_vcl={} max_vcl={} invalid_headers={} nal_counts_by_type={:?} random_access_gap_min_ms={:?} random_access_gap_max_ms={:?} topology={:?}",
            if self.hevc {"hevc"} else {"h264"}, self.frames, self.bytes, self.multi_vcl, self.max_vcl, self.invalid_headers,
            &self.nals[..if self.hevc {64} else {32}], self.min_gap.map(|d|d.as_millis()), self.max_gap.map(|d|d.as_millis()), self.topology);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hevc_headers_irap_and_vcl_counts() {
        let mut stats = BitstreamStats::new(true);
        let now = Instant::now();
        stats.observe([(32<<1,Some(1)),(33<<1,Some(1)),(34<<1,Some(1)),(19<<1,Some(1)),(19<<1,Some(1))].into_iter(), 100, now);
        stats.observe([(1<<1,Some(1)),(20<<1,None),(1<<1,Some(0))].into_iter(), 20, now+Duration::from_millis(33));
        stats.observe([(21<<1,Some(1))].into_iter(), 50, now+Duration::from_secs(2));
        assert_eq!((stats.frames,stats.bytes,stats.multi_vcl,stats.max_vcl,stats.invalid_headers),(3,170,1,2,2));
        assert_eq!((stats.nals[32],stats.nals[33],stats.nals[34],stats.nals[19],stats.nals[21]),(1,1,1,2,1));
        assert_eq!(stats.min_gap,Some(Duration::from_secs(2)));
    }

    #[test]
    fn h264_does_not_interpret_first_byte_as_hevc() {
        let mut stats = BitstreamStats::new(false);
        let now = Instant::now();
        stats.observe([(0x67,None),(0x68,None),(0x65,None),(0x41,None)].into_iter(), 100, now);
        assert_eq!((stats.nals[7],stats.nals[8],stats.nals[5],stats.nals[1]),(1,1,1,1));
        assert_eq!((stats.max_vcl,stats.invalid_headers),(2,0));
    }
}
