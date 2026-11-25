//! Direct mirroring ingress, after CatPlay's authenticated transport and
//! existing crypto/clock layer. No RTP, GStreamer or foreign process.
//!
//! Video configuration records contain avcC and pictures are length-prefixed
//! AVC access units. This adapter deliberately supports only the same
//! validated H.264 subset as the RTP path. It does not implement pairing,
//! decryption, discovery or vehicle authority.
use super::unit::{START, check_nal};
use super::{AccessUnit, ConfigGate, Error, Limits, TimedFrame};
use std::time::{Duration, Instant};

const MAX_PARAMETER_SET: usize = 4096;

/// A direct source generation. Caller must bind it to one authenticated
/// connection and provide presentation time from the existing media clock.
/// No arrival-time replacement for synchronized media time.
pub struct NativeVideoIngress {
    epoch: u64,
    limits: Limits,
    codec: ConfigGate,
    max_skew: Duration,
    previous_pts: Option<Instant>,
    nal_length: Option<usize>,
    failed: bool,
}

impl NativeVideoIngress {
    pub fn new(epoch: u64, limits: Limits, max_skew: Duration) -> Result<Self, Error> {
        if max_skew.is_zero() || max_skew > Duration::from_secs(2) {
            return Err(Error::Clock);
        }
        Ok(Self {
            epoch,
            limits,
            codec: ConfigGate::default(),
            max_skew,
            previous_pts: None,
            nal_length: None,
            failed: false,
        })
    }

    pub fn invalidate(&mut self) {
        self.codec.reset();
        self.nal_length = None;
        self.failed = true;
    }

    pub fn is_failed(&self) -> bool {
        self.failed
    }

    fn check_epoch(&self, epoch: u64) -> Result<(), Error> {
        if self.failed || epoch != self.epoch {
            return Err(Error::Epoch);
        }
        Ok(())
    }

    /// Parse and stage one avcC record from an authenticated config packet.
    /// Any incompatible configuration terminates this generation.
    pub fn configure(&mut self, epoch: u64, config: &[u8]) -> Result<(), Error> {
        self.check_epoch(epoch)?;
        let result = self.configure_inner(config);
        if result.is_err() {
            self.invalidate();
        }
        result
    }

    fn configure_inner(&mut self, config: &[u8]) -> Result<(), Error> {
        let (length, unit) = config_unit(config, self.limits)?;
        if self.nal_length.is_some_and(|old| old != length) {
            return Err(Error::Configuration);
        }
        if self.codec.push(unit)?.is_some() {
            return Err(Error::Configuration);
        }
        self.nal_length = Some(length);
        Ok(())
    }

    /// Ingest one *decrypted* complete AVC picture packet, owned by this
    /// adapter. Four-byte prefixes are converted to Annex B in place.
    /// Smaller prefixes are supported with one bounded output allocation.
    /// No valid picture is emitted before configuration and a fresh IDR.
    pub fn push_picture(&mut self, epoch: u64, payload: Vec<u8>, pts: Instant, now: Instant) -> Result<Option<TimedFrame>, Error> {
        self.check_epoch(epoch)?;
        let result = self.picture_inner(payload, pts, now);
        if result.is_err() {
            self.invalidate();
        }
        result
    }

    fn picture_inner(&mut self, payload: Vec<u8>, pts: Instant, now: Instant) -> Result<Option<TimedFrame>, Error> {
        if pts
            .saturating_duration_since(now)
            .max(now.saturating_duration_since(pts))
            > self.max_skew
            || self.previous_pts.is_some_and(|p| pts <= p)
        {
            return Err(Error::Clock);
        }
        if payload.is_empty() || payload.len() > self.limits.bytes || payload.capacity() > self.limits.bytes {
            return Err(Error::Budget);
        }
        let Some(length) = self.nal_length else {
            return Ok(None);
        };
        let unit = picture_unit(payload, length, self.limits)?;
        let Some(frame) = self.codec.push(unit)? else {
            return Ok(None);
        };
        self.previous_pts = Some(pts);
        Ok(Some(TimedFrame {
            epoch: self.epoch,
            pts,
            frame,
        }))
    }
}

fn parameter_set<'a>(record: &'a [u8], offset: &mut usize, kind: u8) -> Result<&'a [u8], Error> {
    let len = record
        .get(*offset..*offset + 2)
        .ok_or(Error::Configuration)?;
    *offset += 2;
    let len = usize::from(u16::from_be_bytes([len[0], len[1]]));
    if !(2..=MAX_PARAMETER_SET).contains(&len) {
        return Err(Error::Configuration);
    }
    let nal = record
        .get(*offset..*offset + len)
        .ok_or(Error::Configuration)?;
    *offset += len;
    if nal[0] & 31 != kind {
        return Err(Error::Configuration);
    }
    check_nal(nal)?;
    Ok(nal)
}

/// AVCDecoderConfigurationRecord, strict single SPS/PPS. Reject reserved
/// length encoding and unsupported extensions, not just trailing garbage.
/// High-profile optional extension must describe the supported 8-bit 4:2:0
/// configuration with no additional SPS extension NALs.
fn config_unit(record: &[u8], limits: Limits) -> Result<(usize, AccessUnit), Error> {
    if record.len() < 7
        || record.len() > 2 * MAX_PARAMETER_SET + 32
        || record[0] != 1
        || record[4] & 0xfc != 0xfc
        || record[5] & 0xe0 != 0xe0
        || record[5] & 31 != 1
    {
        return Err(Error::Configuration);
    }
    let length = usize::from(record[4] & 3) + 1;
    if length == 3 {
        return Err(Error::Unsupported);
    }
    let mut offset = 6;
    let sps = parameter_set(record, &mut offset, 7)?;
    if sps.get(1..4) != Some(&record[1..4]) || record.get(offset) != Some(&1) {
        return Err(Error::Configuration);
    }
    offset += 1;
    let pps = parameter_set(record, &mut offset, 8)?;
    let tail = &record[offset..];
    if !tail.is_empty() && (record[1] != 100 || tail != [0xfd, 0xf8, 0xf8, 0]) {
        return Err(Error::Unsupported);
    }
    let size = 8 + sps.len() + pps.len();
    if size > limits.bytes || limits.nals < 2 {
        return Err(Error::Budget);
    }
    let mut data = Vec::new();
    data.try_reserve_exact(size).map_err(|_| Error::Budget)?;
    let mut nals = Vec::with_capacity(2);
    for nal in [sps, pps] {
        data.extend_from_slice(&START);
        let start = data.len();
        data.extend_from_slice(nal);
        nals.push(start..data.len());
    }
    // The native source uses TimedFrame.pts, never this RTP-only timestamp.
    Ok((length, AccessUnit { timestamp: 0, data, nals }))
}

/// Clear avcC is only a hint. Require the authenticated first access
/// unit to begin with exactly the same SPS/PPS under the fixed four-byte
/// framing profile. Return the remaining authenticated VCL payload.
pub fn verify_initial_avcc(record: &[u8], picture: &mut Vec<u8>, limits: Limits) -> Result<(), Error> {
    let (length, unit) = config_unit(record, limits)?;
    if length != 4 || picture.len() > limits.bytes || picture.capacity() > limits.bytes {
        return Err(Error::Configuration);
    }
    let mut pos = 0usize;
    for range in &unit.nals {
        let prefix = picture.get(pos..pos + 4).ok_or(Error::Configuration)?;
        let size = u32::from_be_bytes(prefix.try_into().unwrap()) as usize;
        let start = pos + 4;
        let end = start.checked_add(size).ok_or(Error::Budget)?;
        if picture.get(start..end) != unit.data.get(range.clone()) {
            return Err(Error::Configuration);
        }
        pos = end;
    }
    if pos == picture.len() {
        return Err(Error::KeyframeRequired);
    }
    picture.drain(..pos);
    Ok(())
}

fn picture_unit(mut data: Vec<u8>, length: usize, limits: Limits) -> Result<AccessUnit, Error> {
    let mut offset = 0;
    let mut normalized = 0usize;
    let mut nals = Vec::new();
    while offset < data.len() {
        let prefix = data.get(offset..offset + length).ok_or(Error::Nal)?;
        let size = prefix
            .iter()
            .fold(0usize, |v, b| (v << 8) | usize::from(*b));
        let start = offset + length;
        let end = start.checked_add(size).ok_or(Error::Budget)?;
        let nal = data.get(start..end).ok_or(Error::Nal)?;
        check_nal(nal)?;
        if matches!(nal[0] & 31, 7 | 8) {
            // Native transport must stage parameter sets via avcC. Don't
            // permit an in-band format change that bypasses that contract.
            return Err(Error::Configuration);
        }
        normalized = normalized.checked_add(4 + size).ok_or(Error::Budget)?;
        if normalized > limits.bytes || nals.len() >= limits.nals {
            return Err(Error::Budget);
        }
        nals.try_reserve_exact(1).map_err(|_| Error::Budget)?;
        nals.push(start..end);
        offset = end;
    }
    if nals.is_empty() {
        return Err(Error::Nal);
    }
    if length == 4 {
        for range in &nals {
            data[range.start - 4..range.start].copy_from_slice(&START);
        }
        return Ok(AccessUnit { timestamp: 0, data, nals });
    }
    let mut out = Vec::new();
    out.try_reserve_exact(normalized)
        .map_err(|_| Error::Budget)?;
    for range in &mut nals {
        out.extend_from_slice(&START);
        let start = out.len();
        out.extend_from_slice(&data[range.clone()]);
        *range = start..out.len();
    }
    Ok(AccessUnit {
        timestamp: 0,
        data: out,
        nals,
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::h264::tests::fixture_nals;
    use super::*;
    pub(crate) fn config(length: usize) -> Vec<u8> {
        let n = fixture_nals();
        let mut v = vec![1, n[0][1], n[0][2], n[0][3], 0xfc | (length as u8 - 1), 0xe1];
        v.extend((n[0].len() as u16).to_be_bytes());
        v.extend(n[0]);
        v.push(1);
        v.extend((n[1].len() as u16).to_be_bytes());
        v.extend(n[1]);
        v
    }
    pub(crate) fn picture(kind: u8, length: usize) -> Vec<u8> {
        let mut v = Vec::new();
        for n in fixture_nals().into_iter().filter(|n| n[0] & 31 == kind) {
            v.extend(&((n.len() as u32).to_be_bytes())[4 - length..]);
            v.extend(n);
        }
        v
    }
    fn ingress() -> NativeVideoIngress {
        NativeVideoIngress::new(8, Limits::default(), Duration::from_millis(500)).unwrap()
    }
    #[test]
    fn direct_fixture_in_place_and_preserves_clock() {
        let now = Instant::now();
        let mut i = ingress();
        i.configure(8, &config(4)).unwrap();
        let picture = picture(5, 4);
        let ptr = picture.as_ptr();
        let f = i.push_picture(8, picture, now, now).unwrap().unwrap();
        assert_eq!(f.pts, now);
        assert_eq!(f.epoch, 8);
        assert_eq!(f.frame.annex_b().as_ptr(), ptr);
        assert_eq!(f.frame.configuration().width(), 320);
        assert!(f.frame.is_keyframe());
    }
    #[test]
    fn smaller_prefixes_and_delta_wait() {
        for length in [1, 2] {
            let now = Instant::now();
            let mut i = ingress();
            i.configure(8, &config(length)).unwrap();
            assert!(
                i.push_picture(8, picture(1, length), now, now)
                    .unwrap()
                    .is_none()
            );
            assert!(
                i.push_picture(8, picture(5, length), now, now)
                    .unwrap()
                    .unwrap()
                    .frame
                    .is_keyframe()
            );
            let later = now + Duration::from_millis(33);
            assert!(
                !i.push_picture(8, picture(1, length), later, later)
                    .unwrap()
                    .unwrap()
                    .frame
                    .is_keyframe()
            );
        }
    }
    #[test]
    fn rejects_truncation_and_inband_config() {
        let now = Instant::now();
        for malformed in [vec![0, 0, 0, 6, 0x65, 1], vec![0, 0, 0, 0], picture(7, 4)] {
            let mut i = ingress();
            i.configure(8, &config(4)).unwrap();
            assert!(i.push_picture(8, malformed, now, now).is_err());
            assert!(i.is_failed());
            assert_eq!(i.configure(8, &config(4)), Err(Error::Epoch));
        }
    }
    #[test]
    fn wrong_epoch_does_not_poison_and_duplicate_pts_does() {
        let now = Instant::now();
        let mut i = ingress();
        assert_eq!(i.configure(7, &config(4)), Err(Error::Epoch));
        i.configure(8, &config(4)).unwrap();
        i.push_picture(8, picture(5, 4), now, now).unwrap().unwrap();
        assert_eq!(i.push_picture(8, picture(1, 4), now, now).unwrap_err(), Error::Clock);
        assert!(i.is_failed());
    }
    #[test]
    fn invalid_configurations_latch_failure() {
        let valid = config(4);
        for len in 0..valid.len() {
            let mut i = ingress();
            assert!(i.configure(8, &valid[..len]).is_err());
            assert!(i.is_failed());
        }
        let mut i = ingress();
        assert!(i.configure(8, &config(3)).is_err());
        let mut v = valid.clone();
        v[1] ^= 1;
        assert!(ingress().configure(8, &v).is_err());
        let mut v = valid;
        v.push(0);
        assert!(ingress().configure(8, &v).is_err());
    }
    #[test]
    fn allocation_bound_includes_normalized_prefixes() {
        let mut data = Vec::with_capacity(1024);
        data.extend(picture(5, 4));
        let now = Instant::now();
        let mut i = NativeVideoIngress::new(8, Limits::new(512, 64, 1024).unwrap(), Duration::from_millis(500)).unwrap();
        i.configure(8, &config(4)).unwrap();
        assert_eq!(i.push_picture(8, data, now, now).unwrap_err(), Error::Budget);
    }
}
