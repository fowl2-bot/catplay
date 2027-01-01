use super::unit::START;
use super::{AccessUnit, Error};
use std::sync::Arc;

const MAX_PARAMETER_SET: usize = 4096;

/// Reads RBSP lazily; slice header parsing does not allocate or copy a picture.
struct Bits<'a> {
    src: &'a [u8],
    pos: usize,
    zeroes: u8,
    byte: u8,
    remaining: u8,
}

impl<'a> Bits<'a> {
    fn new(nal: &'a [u8]) -> Result<Self, Error> {
        if nal.len() < 2 {
            return Err(Error::Nal);
        }
        Ok(Self {
            src: &nal[1..],
            pos: 0,
            zeroes: 0,
            byte: 0,
            remaining: 0,
        })
    }
    fn next_byte(&mut self) -> Result<u8, Error> {
        let mut b = *self.src.get(self.pos).ok_or(Error::Nal)?;
        self.pos += 1;
        if self.zeroes == 2 {
            if b == 3 {
                b = *self
                    .src
                    .get(self.pos)
                    .filter(|&&v| v <= 3)
                    .ok_or(Error::Nal)?;
                self.pos += 1;
                self.zeroes = 0;
            } else if b <= 2 {
                return Err(Error::Nal);
            }
        }
        self.zeroes = if b == 0 { (self.zeroes + 1).min(2) } else { 0 };
        Ok(b)
    }
    fn read(&mut self, n: u8) -> Result<u32, Error> {
        let mut v = 0;
        for _ in 0..n {
            if self.remaining == 0 {
                self.byte = self.next_byte()?;
                self.remaining = 8;
            }
            self.remaining -= 1;
            v = (v << 1) | u32::from((self.byte >> self.remaining) & 1);
        }
        Ok(v)
    }
    fn ue(&mut self, max: u32) -> Result<u32, Error> {
        let mut zeros = 0;
        while self.read(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return Err(Error::Nal);
            }
        }
        let v = ((1u32 << zeros) - 1) + self.read(zeros)?;
        if v > max {
            return Err(Error::Unsupported);
        }
        Ok(v)
    }
    fn se(&mut self) -> Result<i32, Error> {
        let n = self.ue(65_535)? as i32;
        Ok(if n & 1 != 0 { (n + 1) / 2 } else { -(n / 2) })
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Poc {
    Type0 { bits: u8 },
    Type1 { delta_always_zero: bool },
    Type2,
}

#[derive(Debug, PartialEq, Eq)]
struct Sps {
    id: u32,
    width: u32,
    height: u32,
    coded_macroblocks: u32,
    frame_num_bits: u8,
    poc: Poc,
    profile: u8,
    level: u8,
    nal: Vec<u8>,
}

fn sps(nal: &[u8]) -> Result<Sps, Error> {
    if nal.len() > MAX_PARAMETER_SET || nal.first().map(|v| v & 31) != Some(7) {
        return Err(Error::Configuration);
    }
    let mut b = Bits::new(nal)?;
    let profile = b.read(8)?;
    let constraints = b.read(8)?;
    let level = b.read(8)?;
    if !matches!(profile, 66 | 77 | 100) || constraints & 3 != 0 || !(10..=42).contains(&level) {
        return Err(Error::Unsupported);
    }
    let id = b.ue(31)?;
    if profile == 100 {
        if b.ue(3)? != 1 || b.ue(6)? != 0 || b.ue(6)? != 0 {
            return Err(Error::Unsupported);
        }
        b.read(1)?;
        if b.read(1)? != 0 {
            return Err(Error::Unsupported);
        }
    }
    let frame_num_bits = b.ue(12)? as u8 + 4;
    let poc = match b.ue(2)? {
        0 => Poc::Type0 { bits: b.ue(12)? as u8 + 4 },
        1 => {
            let delta_always_zero = b.read(1)? != 0;
            b.se()?;
            b.se()?;
            for _ in 0..b.ue(255)? {
                b.se()?;
            }
            Poc::Type1 { delta_always_zero }
        }
        _ => Poc::Type2,
    };
    b.ue(16)?;
    b.read(1)?;
    let mut width = (b.ue(119)? + 1) * 16;
    let mut height = (b.ue(67)? + 1) * 16;
    let coded_macroblocks = (width / 16) * (height / 16);
    if b.read(1)? != 1 {
        return Err(Error::Unsupported);
    }
    b.read(1)?;
    if b.read(1)? != 0 {
        let horizontal = 2 * (b.ue(2048)? + b.ue(2048)?);
        let vertical = 2 * (b.ue(2048)? + b.ue(2048)?);
        width = width.checked_sub(horizontal).ok_or(Error::Configuration)?;
        height = height.checked_sub(vertical).ok_or(Error::Configuration)?;
    }
    if !(16..=1920).contains(&width) || !(16..=1080).contains(&height) {
        return Err(Error::Unsupported);
    }
    Ok(Sps {
        id,
        width,
        height,
        coded_macroblocks,
        frame_num_bits,
        poc,
        profile: profile as u8,
        level: level as u8,
        nal: nal.to_vec(),
    })
}

#[derive(Debug, PartialEq, Eq)]
struct Pps {
    id: u32,
    sps_id: u32,
    bottom_field_poc: bool,
    nal: Vec<u8>,
}

fn pps(nal: &[u8]) -> Result<Pps, Error> {
    if nal.len() > MAX_PARAMETER_SET || nal.first().map(|v| v & 31) != Some(8) {
        return Err(Error::Configuration);
    }
    let mut b = Bits::new(nal)?;
    let id = b.ue(255)?;
    let sps_id = b.ue(31)?;
    b.read(1)?; // entropy_coding_mode_flag
    let bottom_field_poc = b.read(1)? != 0;
    if b.ue(7)? != 0 {
        return Err(Error::Unsupported);
    }
    b.ue(31)?; // num_ref_idx_l0_default_active_minus1
    b.ue(31)?;
    b.read(1)?; // weighted_pred_flag
    if b.read(2)? > 2 {
        return Err(Error::Nal);
    }
    b.se()?;
    b.se()?;
    b.se()?;
    b.read(1)?; // deblocking_filter_control_present_flag
    b.read(1)?; // constrained_intra_pred_flag
    if b.read(1)? != 0 {
        return Err(Error::Unsupported);
    } // redundant pictures
    Ok(Pps {
        id,
        sps_id,
        bottom_field_poc,
        nal: nal.to_vec(),
    })
}

#[derive(Debug, PartialEq, Eq)]
struct PictureIdentity {
    pps_id: u32,
    frame_num: u32,
    idr_id: Option<u32>,
    reference: bool,
    poc_lsb: u32,
    delta_poc: [i32; 2],
}

fn slice(nal: &[u8], sps: &Sps, pps: &Pps) -> Result<(u32, PictureIdentity), Error> {
    let mut b = Bits::new(nal)?;
    let first = b.ue(65_535)?;
    let kind = b.ue(9)? % 5;
    let idr = nal[0] & 31 == 5;
    if !matches!(kind, 0 | 2) || (idr && kind != 2) {
        return Err(Error::Unsupported);
    }
    let pps_id = b.ue(255)?;
    if pps_id != pps.id {
        return Err(Error::Configuration);
    }
    let frame_num = b.read(sps.frame_num_bits)?;
    let reference = nal[0] & 0x60 != 0;
    if idr && (!reference || frame_num != 0) {
        return Err(Error::Nal);
    }
    let idr_id = if idr { Some(b.ue(65_535)?) } else { None };
    let mut poc_lsb = 0;
    let mut delta_poc = [0; 2];
    match sps.poc {
        Poc::Type0 { bits } => {
            poc_lsb = b.read(bits)?;
            if pps.bottom_field_poc {
                delta_poc[0] = b.se()?;
            }
        }
        Poc::Type1 { delta_always_zero: false } => {
            delta_poc[0] = b.se()?;
            if pps.bottom_field_poc {
                delta_poc[1] = b.se()?;
            }
        }
        _ => {}
    }
    Ok((
        first,
        PictureIdentity {
            pps_id,
            frame_num,
            idr_id,
            reference,
            poc_lsb,
            delta_poc,
        },
    ))
}

/// Immutable validated SPS/PPS header subset shared across picture frames.
/// This is not a decoder-conformance or negotiated-head-unit capability check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Configuration {
    profile: u8,
    level: u8,
    width: u32,
    height: u32,
    annex_b: Vec<u8>,
}
impl Configuration {
    pub fn profile(&self) -> u8 {
        self.profile
    }
    pub fn level(&self) -> u8 {
        self.level
    }
    pub fn width(&self) -> u32 {
        self.width
    }
    pub fn height(&self) -> u32 {
        self.height
    }
    pub fn annex_b(&self) -> &[u8] {
        &self.annex_b
    }
}

#[derive(Debug)]
pub struct VideoFrame {
    timestamp: u32,
    keyframe: bool,
    configuration: Arc<Configuration>,
    data: Vec<u8>,
}
impl VideoFrame {
    pub fn timestamp(&self) -> u32 {
        self.timestamp
    }
    pub fn is_keyframe(&self) -> bool {
        self.keyframe
    }
    pub fn configuration(&self) -> &Configuration {
        &self.configuration
    }
    pub fn annex_b(&self) -> &[u8] {
        &self.data
    }
    /// Conservative retained allocation budget; shared configuration is counted
    /// per frame so downstream queues cannot undercount it.
    pub fn retained_bytes(&self) -> usize {
        self.data
            .capacity()
            .saturating_add(self.configuration.annex_b.capacity())
    }
    pub fn into_annex_b(self) -> Vec<u8> {
        self.data
    }
}

/// Conservative single SPS/PPS configuration gate. Accepts progressive
/// 8-bit 4:2:0 I/P streams; stages config-only AUs; requires IDR on change.
/// Any malformed AU clears staged state. Checks picture identity across slices,
/// but does not attempt full decoder conformance or VUI validation.
#[derive(Default)]
pub struct ConfigGate {
    sps: Option<Sps>,
    pps: Option<Pps>,
    config: Option<Arc<Configuration>>,
    started: bool,
    ever_started: bool,
}

impl ConfigGate {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn push(&mut self, unit: AccessUnit) -> Result<Option<VideoFrame>, Error> {
        let result = self.process(unit);
        if result.is_err() {
            self.reset();
        }
        result
    }

    fn process(&mut self, mut unit: AccessUnit) -> Result<Option<VideoFrame>, Error> {
        let mut last_slice = None;
        let mut picture = None;
        let mut saw_vcl = false;
        let mut skipped_picture = false;
        let mut idr = false;
        for nal in unit.nals() {
            let kind = nal[0] & 31;
            match kind {
                7 if !saw_vcl => {
                    if self.sps.as_ref().is_some_and(|old| old.nal == nal) {
                        continue;
                    }
                    self.sps = Some(sps(nal)?);
                    self.pps = None;
                    self.config = None;
                    self.started = false;
                }
                8 if !saw_vcl => {
                    if self.pps.as_ref().is_some_and(|old| old.nal == nal) {
                        continue;
                    }
                    let p = pps(nal)?;
                    let s = self
                        .sps
                        .as_ref()
                        .filter(|s| s.id == p.sps_id)
                        .ok_or(Error::Configuration)?;
                    let mut data = Vec::with_capacity(8 + s.nal.len() + p.nal.len());
                    data.extend(START);
                    data.extend(&s.nal);
                    data.extend(START);
                    data.extend(&p.nal);
                    self.config = Some(Arc::new(Configuration {
                        profile: s.profile,
                        level: s.level,
                        width: s.width,
                        height: s.height,
                        annex_b: data,
                    }));
                    self.pps = Some(p);
                    self.started = false;
                }
                1 | 5 => {
                    saw_vcl = true;
                    // Initial subscription can start mid-GOP. Drop pictures
                    // until a complete configuration plus IDR arrives.
                    // Once streaming has begun, a configuration loss or
                    // mid-stream discontinuity must invalidate the epoch.
                    if !self.ever_started && (self.pps.is_none() || kind == 1) {
                        if last_slice.is_some() {
                            return Err(Error::Nal);
                        }
                        skipped_picture = true;
                        continue;
                    }
                    if skipped_picture {
                        return Err(Error::Nal);
                    }
                    let p = self.pps.as_ref().ok_or(Error::Configuration)?;
                    let s = self.sps.as_ref().ok_or(Error::Configuration)?;
                    let (first, identity) = slice(nal, s, p)?;
                    if first >= s.coded_macroblocks {
                        return Err(Error::Nal);
                    }
                    if let Some(last) = last_slice {
                        if first <= last || picture.as_ref() != Some(&identity) {
                            return Err(Error::Nal);
                        }
                    } else {
                        if first != 0 {
                            return Err(Error::Nal);
                        }
                        idr = kind == 5;
                        picture = Some(identity);
                    }
                    last_slice = Some(first);
                }
                6 | 9 => {}
                7 | 8 => return Err(Error::Configuration),
                _ => return Err(Error::Unsupported),
            }
        }
        if skipped_picture || last_slice.is_none() {
            return Ok(None);
        }
        if !self.started && !idr {
            return Err(Error::KeyframeRequired);
        }
        let config = self.config.as_ref().ok_or(Error::Configuration)?.clone();
        // Strip SPS/PPS (car gets them via its separate configuration
        // message) in-place. Retain order of every remaining NAL.
        let mut end = 0;
        for range in &unit.nals {
            if matches!(unit.data[range.start] & 31, 7 | 8) {
                continue;
            }
            let source = range.start - START.len()..range.end;
            let len = source.len();
            unit.data.copy_within(source, end);
            end += len;
        }
        unit.data.truncate(end);
        self.started = true;
        self.ever_started = true;
        Ok(Some(VideoFrame {
            timestamp: unit.timestamp,
            keyframe: idr,
            configuration: config,
            data: unit.data,
        }))
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::rtp::{
        Limits,
        tests::{dep, packet, stap},
    };
    use super::*;
    const FIXTURE: &[u8] = include_bytes!("../../../../experiments/airplay/sample.h264");
    pub(crate) fn fixture_nals() -> Vec<&'static [u8]> {
        let mut starts: Vec<_> = FIXTURE
            .windows(4)
            .enumerate()
            .filter_map(|(i, w)| (w == START).then_some(i))
            .collect();
        starts.push(FIXTURE.len());
        starts
            .windows(2)
            .map(|r| &FIXTURE[r[0] + 4..r[1]])
            .collect()
    }
    #[test]
    fn real_encoder_fixture() {
        let nals = fixture_nals();
        let mut d = dep(Limits::default());
        let mut gate = ConfigGate::default();
        let start: Vec<_> = nals
            .iter()
            .copied()
            .filter(|n| matches!(n[0] & 31, 7 | 8 | 5))
            .collect();
        let f = gate
            .push(
                d.push(&packet(1, 3000, true, &stap(&start)))
                    .unwrap()
                    .unwrap(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            (f.configuration().width(), f.configuration().height(), f.is_keyframe()),
            (320, 240, true)
        );
        assert_eq!(f.annex_b()[4] & 31, 5);
        let delta: Vec<_> = nals.iter().copied().filter(|n| n[0] & 31 == 1).collect();
        let f2 = gate
            .push(
                d.push(&packet(2, 6000, true, &stap(&delta)))
                    .unwrap()
                    .unwrap(),
            )
            .unwrap()
            .unwrap();
        assert!(!f2.is_keyframe());
        assert!(Arc::ptr_eq(&f.configuration, &f2.configuration));
    }
    #[test]
    fn config_only_then_idr_and_drop_delta_after_reset() {
        let n = fixture_nals();
        let mut d = dep(Limits::default());
        let mut g = ConfigGate::default();
        assert!(
            g.push(d.push(&packet(1, 100, true, n[0])).unwrap().unwrap())
                .unwrap()
                .is_none()
        );
        assert!(
            g.push(d.push(&packet(2, 100, true, n[1])).unwrap().unwrap())
                .unwrap()
                .is_none()
        );
        let idr: Vec<_> = n.iter().copied().filter(|n| n[0] & 31 == 5).collect();
        assert!(
            g.push(d.push(&packet(3, 100, true, &stap(&idr))).unwrap().unwrap())
                .unwrap()
                .unwrap()
                .is_keyframe()
        );
        g.reset();
        let delta: Vec<_> = n.iter().copied().filter(|n| n[0] & 31 == 1).collect();
        assert!(
            g.push(
                d.push(&packet(4, 200, true, &stap(&delta)))
                    .unwrap()
                    .unwrap()
            )
            .unwrap()
            .is_none()
        );
    }
    #[test]
    fn waits_for_idr_without_losing_staged_parameter_sets() {
        let n = fixture_nals();
        let mut d = dep(Limits::default());
        let mut g = ConfigGate::default();
        let delta: Vec<_> = n.iter().copied().filter(|n| n[0] & 31 == 1).collect();
        let idr: Vec<_> = n.iter().copied().filter(|n| n[0] & 31 == 5).collect();
        assert!(
            g.push(
                d.push(&packet(1, 100, true, &stap(&delta)))
                    .unwrap()
                    .unwrap()
            )
            .unwrap()
            .is_none()
        );
        assert!(
            g.push(
                d.push(&packet(2, 200, true, &stap(&n[..2])))
                    .unwrap()
                    .unwrap()
            )
            .unwrap()
            .is_none()
        );
        assert!(
            g.push(
                d.push(&packet(3, 300, true, &stap(&delta)))
                    .unwrap()
                    .unwrap()
            )
            .unwrap()
            .is_none()
        );
        assert!(
            g.push(d.push(&packet(4, 400, true, &stap(&idr))).unwrap().unwrap())
                .unwrap()
                .unwrap()
                .is_keyframe()
        );
    }

    #[test]
    fn rejects_mixed_picture_reference_identity() {
        let n = fixture_nals();
        let mut d = dep(Limits::default());
        let mut g = ConfigGate::default();
        let start: Vec<_> = n
            .iter()
            .copied()
            .filter(|n| matches!(n[0] & 31, 7 | 8 | 5))
            .collect();
        g.push(
            d.push(&packet(1, 100, true, &stap(&start)))
                .unwrap()
                .unwrap(),
        )
        .unwrap()
        .unwrap();
        let mut delta: Vec<Vec<u8>> = n
            .iter()
            .filter(|n| n[0] & 31 == 1)
            .map(|n| n.to_vec())
            .collect();
        assert!(delta.len() >= 2);
        delta[1][0] ^= 0x60; // change nal_ref_idc zero/nonzero status
        // Ensure the zero/nonzero status actually differs.
        if delta[1][0] & 0x60 != 0 {
            delta[1][0] &= 0x9f;
        }
        if delta[0][0] & 0x60 == 0 {
            delta[1][0] |= 0x20;
        }
        let refs: Vec<_> = delta.iter().map(Vec::as_slice).collect();
        assert_eq!(
            g.push(
                d.push(&packet(2, 200, true, &stap(&refs)))
                    .unwrap()
                    .unwrap()
            )
            .unwrap_err(),
            Error::Nal
        );
    }
    #[test]
    fn malformed_config_clears_gate() {
        let mut d = dep(Limits::default());
        let mut g = ConfigGate::default();
        assert!(
            g.push(d.push(&packet(1, 1, true, &[0x67, 0])).unwrap().unwrap())
                .is_err()
        );
        assert!(g.sps.is_none());
    }
}
