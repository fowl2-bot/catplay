// Offline prototype, not connected to the vehicle or receiver.
// Input is complete, four-byte Annex-B H.264 access units from a trusted
// depacketizer. This validates framing, not the H.264 bitstream or safety.
use std::time::{Duration, Instant};

const MAX_BYTES: usize = 512 * 1024;
const MAX_NALS: usize = 64;
const PREFIX: &[u8] = &[0, 0, 0, 1];

#[derive(Debug, PartialEq, Eq)]
pub enum Reject { Unsafe, Stale, Size, Framing, Unsupported, Startup, Clock }

#[derive(Clone, Copy)]
pub struct ParkPermit {
    pub epoch: u64,
    pub valid_until: Instant,
}

#[derive(Default)]
pub struct Admission {
    epoch: Option<u64>,
    last_epoch: Option<u64>,
    last_pts: Option<Instant>,
    started: bool,
}

impl Admission {
    // Never reuse an epoch, including after loss of permission.
    pub fn begin(&mut self, epoch: u64) -> Result<(), Reject> {
        if self.last_epoch.is_some_and(|old| epoch <= old) {
            return Err(Reject::Stale);
        }
        self.last_epoch = Some(epoch);
        self.epoch = Some(epoch);
        self.last_pts = None;
        self.started = false;
        Ok(())
    }

    pub fn revoke(&mut self) {
        self.epoch = None;
        self.last_pts = None;
        self.started = false;
    }

    pub fn admit(&mut self, epoch: u64, permit: Option<ParkPermit>,
                 now: Instant, pts: Instant, data: &[u8]) -> Result<bool, Reject> {
        if !permit.is_some_and(|p| p.epoch == epoch && now < p.valid_until) {
            self.revoke();
            return Err(Reject::Unsafe);
        }
        if self.epoch != Some(epoch) { return Err(Reject::Stale); }
        if self.last_pts.is_some_and(|last| pts <= last)
            || pts.saturating_duration_since(now) > Duration::from_millis(500)
            || now.saturating_duration_since(pts) > Duration::from_millis(500) {
            self.revoke();
            return Err(Reject::Clock);
        }
        let result = inspect(data);
        let (sps, pps, idr) = match result {
            Ok(v) => v,
            Err(e) => { self.revoke(); return Err(e); }
        };
        // Require fresh parameter sets before IDR on startup/recovery;
        // changed config also needs a fresh IDR. Never admit config-only data.
        if (!self.started || sps || pps) && !(sps && pps && idr) {
            self.revoke();
            return Err(Reject::Startup);
        }
        self.started = true;
        self.last_pts = Some(pts);
        Ok(idr)
    }
}

fn inspect(data: &[u8]) -> Result<(bool, bool, bool), Reject> {
    if data.len() > MAX_BYTES { return Err(Reject::Size); }
    let mut remaining = data;
    let (mut sps, mut pps, mut idr, mut delta) = (false, false, false, false);
    let mut count = 0;
    while !remaining.is_empty() {
        if !remaining.starts_with(PREFIX) { return Err(Reject::Framing); }
        remaining = &remaining[4..];
        let end = remaining.windows(4).position(|x| x == PREFIX).unwrap_or(remaining.len());
        let nal = &remaining[..end];
        // Three-byte prefixes are deliberately rejected, not guessed.
        if nal.len() < 2 || nal[0] & 0x80 != 0
            || nal.windows(3).any(|x| x == [0, 0, 1]) {
            return Err(Reject::Framing);
        }
        count += 1;
        if count > MAX_NALS { return Err(Reject::Size); }
        match nal[0] & 31 {
            7 if !idr && !delta => sps = true,
            8 if sps && !idr && !delta => pps = true,
            5 if !delta => idr = true,
            1 if !idr => delta = true,
            6 | 9 => {},
            _ => return Err(Reject::Unsupported),
        }
        remaining = &remaining[end..];
    }
    if !idr && !delta { return Err(Reject::Framing); }
    Ok((sps, pps, idr))
}

#[cfg(test)]
mod tests {
    use super::*;
    const IDR: &[u8] = &[0,0,0,1,0x67,0x42, 0,0,0,1,0x68,0x01, 0,0,0,1,0x65,0x01];
    const DELTA: &[u8] = &[0,0,0,1,0x41,0x01];
    fn permit(epoch: u64, now: Instant) -> Option<ParkPermit> {
        Some(ParkPermit { epoch, valid_until: now + Duration::from_secs(1) })
    }
    #[test]
    fn startup_and_delta() {
        let n = Instant::now();
        let mut a = Admission::default();
        a.begin(1).unwrap();
        assert_eq!(a.admit(1, permit(1,n), n,n,IDR), Ok(true));
        assert_eq!(a.admit(1, permit(1,n), n,n+Duration::from_millis(1),DELTA), Ok(false));
    }
    #[test]
    fn revoked_epoch_cannot_resume() {
        let n = Instant::now();
        let mut a = Admission::default();
        a.begin(1).unwrap();
        assert_eq!(a.admit(1,None,n,n,IDR), Err(Reject::Unsafe));
        assert_eq!(a.begin(1), Err(Reject::Stale));
        assert_eq!(a.admit(1,permit(1,n),n,n,IDR), Err(Reject::Stale));
    }
    #[test]
    fn delta_first_and_clock_regression() {
        let n = Instant::now();
        let mut a = Admission::default();
        a.begin(1).unwrap();
        assert_eq!(a.admit(1,permit(1,n),n,n,DELTA), Err(Reject::Startup));
        a.begin(2).unwrap();
        a.admit(2,permit(2,n),n,n,IDR).unwrap();
        assert_eq!(a.admit(2,permit(2,n),n,n,DELTA), Err(Reject::Clock));
    }
    #[test]
    fn malformed_and_bounded() {
        assert_eq!(inspect(&[0,0,1,0x65,1]), Err(Reject::Framing));
        assert_eq!(inspect(&[0,0,0,1,0x85,1]), Err(Reject::Framing));
        assert_eq!(inspect(&vec![0;MAX_BYTES+1]), Err(Reject::Size));
        assert_eq!(inspect(&[0,0,0,1,0x67,1]), Err(Reject::Framing));
    }
    #[test]
    fn expired_permit() {
        let n = Instant::now();
        let mut a = Admission::default();
        a.begin(1).unwrap();
        assert_eq!(a.admit(1,Some(ParkPermit {epoch:1,valid_until:n}),n,n,IDR), Err(Reject::Unsafe));
    }
}
