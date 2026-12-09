//! Private parent/child control channel. Setup launches the existing diagnostic
//! supervisor with a private stdin pipe, inherited by its live receiver child.
//! EOF requests shutdown, including if the control window process disappears.
use std::io::{self, Read};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

pub const ENABLED: &str = "CATPLAY_GUI_CONTROL_STDIN";
pub const EXPECTED_PEER: &str = "CATPLAY_GUI_EXPECTED_PEER";
pub const EXPECTED_PROFILE_ID: &str = "CATPLAY_GUI_EXPECTED_PROFILE_ID";
pub const FALLBACK_ENABLED: &str = "CATPLAY_GUI_STARTUP_FALLBACK";
/// Reserved child exit code: the live receiver has sealed admission and
/// completed orderly shutdown, allowing the supervisor to try the next peer.
pub const FALLBACK_EXIT: i32 = 42;

#[derive(Debug)]
pub struct FallbackHandoff;
impl std::fmt::Display for FallbackHandoff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Startup phone paging window elapsed; receiver stopped")
    }
}
impl std::error::Error for FallbackHandoff {}

/// Optional switch pin, propagated only in the child environment.
pub fn validate_expected_peer(expected: Option<&str>, actual: u64) -> Result<(), &'static str> {
    if let Some(expected)=expected {
        if expected.parse::<u64>().ok()!=Some(actual) {
            return Err("Selected phone identity changed before restart");
        }
    }
    Ok(())
}


fn receive(mut input: impl Read, shutdown: &AtomicBool, reconnect: &AtomicBool) {
    let mut buf=[0u8;64];
    loop {
        match input.read(&mut buf) {
            Ok(0)=>break,
            Ok(n)=>{
                for &b in &buf[..n] {
                    match b {
                        b'S'=>{shutdown.store(true,Ordering::Release);return;},
                        b'R' if !shutdown.load(Ordering::Acquire)=>{reconnect.store(true,Ordering::Release);},
                        _=>{},
                    }
                }
            }
            Err(e) if e.kind()==io::ErrorKind::Interrupted=>continue,
            Err(_)=>break,
        }
    }
    shutdown.store(true,Ordering::Release);
}

pub fn start(shutdown: Arc<AtomicBool>, reconnect: Arc<AtomicBool>) -> io::Result<()> {
    if std::env::var(ENABLED).as_deref()==Ok("1") {
        std::thread::Builder::new().name("catplay-control".into()).spawn(move||
            receive(io::stdin().lock(),&shutdown,&reconnect))?;
    }
    Ok(())
}

/// Scoped discovery evidence is deliberately separate from projection state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Advertisement { Unavailable, NotObserved, Advertised, Ambiguous }

impl Advertisement {
    pub fn parse(line: &[u8]) -> Option<Self> {
        match line.strip_suffix(b"\r").unwrap_or(line) {
            b"RECEIVER_PHONE_ADVERTISEMENT=unavailable" => Some(Self::Unavailable),
            b"RECEIVER_PHONE_ADVERTISEMENT=not_observed" => Some(Self::NotObserved),
            b"RECEIVER_PHONE_ADVERTISEMENT=advertised" => Some(Self::Advertised),
            b"RECEIVER_PHONE_ADVERTISEMENT=ambiguous" => Some(Self::Ambiguous),
            _ => None,
        }
    }
    pub fn token(self) -> &'static str {
        match self {
            Self::Unavailable => "unavailable",
            Self::NotObserved => "not_observed",
            Self::Advertised => "advertised",
            Self::Ambiguous => "ambiguous",
        }
    }
}

pub const ADVERTISEMENT_FRESHNESS: std::time::Duration = std::time::Duration::from_secs(6);

#[derive(Default)]
pub struct AdvertisementSample(Option<(Advertisement, std::time::Instant)>);
impl AdvertisementSample {
    pub fn update(&mut self, line: &[u8], now: std::time::Instant) {
        if let Some(value) = Advertisement::parse(line) {
            self.0 = Some((value, now));
        }
    }
    pub fn clear(&mut self) { self.0 = None; }
    pub fn current(&self, now: std::time::Instant) -> Option<Advertisement> {
        self.0.filter(|(_, at)| now.saturating_duration_since(*at) < ADVERTISEMENT_FRESHNESS)
            .map(|(value, _)| value)
    }
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Phase { Starting, Waiting, WaitingTrustedLan, WaitingPairedPhone, Inviting, Ready, Connected, Error }

/// Strict, bounded interpretation of the existing receiver status stream.
/// Never present arbitrary log content or infer connectivity from a PID.
pub fn phase(line:&[u8],previous:Phase)->Phase {
    let line=line.strip_suffix(b"\r").unwrap_or(line);
    match line {
        b"RECEIVER_PROJECTION=active"=>Phase::Connected,
        b"RECEIVER_PROJECTION=inactive" if previous==Phase::Connected=>Phase::Ready,
        b"RECEIVER_PHASE=receiving" if previous==Phase::Connected=>Phase::Connected,
        b"RECEIVER_PHASE=receiving"=>Phase::Ready,
        b"RECEIVER_PHASE=waiting_trusted_lan"=>Phase::WaitingTrustedLan,
        b"RECEIVER_PHASE=waiting_paired_phone"=>Phase::WaitingPairedPhone,
        b"RECEIVER_PHASE=inviting"=>Phase::Inviting,
        b"RECEIVER_PHASE=initial"|b"RECEIVER_PHASE=starting_bluetooth"|b"RECEIVER_PHASE=powering_bluetooth"|b"RECEIVER_PHASE=starting_server"|b"RECEIVER_PHASE=starting_last_connect"=>Phase::Starting,
        b"RECEIVER_PHASE=waiting_bluetooth"|b"RECEIVER_PHASE=waiting_interface"|b"RECEIVER_PHASE=waiting_interface_running"|b"RECEIVER_PHASE=waiting_multicast"|b"RECEIVER_PHASE=passive"=>Phase::Waiting,
        b"RECEIVER_PHASE=error"=>Phase::Error,
        _=>previous,
    }
}

impl Phase {
    pub fn label_with_advertisement(self, evidence: Option<Advertisement>) -> &'static str {
        // Do not overwrite connected, error, recovery or shutdown status.
        if matches!(self, Self::Ready | Self::Inviting) {
            match evidence {
                Some(Advertisement::Advertised) => return "Selected phone advertised; waiting for projection...",
                Some(Advertisement::NotObserved) => return "Selected phone not yet observed on this network.",
                Some(Advertisement::Ambiguous) => return "Ambiguous phone advertisements; waiting for projection.",
                Some(Advertisement::Unavailable) => return "Phone discovery unavailable; waiting for projection.",
                None => {}
            }
        }
        self.label()
    }
    pub fn label(self)->&'static str {
        match self {
            Self::Starting=>"Starting receiver...",
            Self::Waiting=>"Waiting for Bluetooth / Wi-Fi / phone...",
            Self::WaitingTrustedLan=>"Waiting up to two minutes for the configured Wi-Fi network...",
            Self::WaitingPairedPhone=>"Waiting up to two minutes to verify selected phone pairing...",
            Self::Inviting=>"Connecting to paired iPhone...",
            Self::Ready=>"Receiver ready; waiting for projection...",
            Self::Connected=>"CarPlay projection active",
            Self::Error=>"Connection error. Check diagnostic logs or reconnect.",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn eof_and_stop_request_shutdown() {
        for input in [b"".as_slice(),b"S".as_slice(),b"R".as_slice()] {
            let shutdown=AtomicBool::new(false);
            let reconnect=AtomicBool::new(false);
            receive(input,&shutdown,&reconnect);
            assert!(shutdown.load(Ordering::Acquire));
            assert_eq!(reconnect.load(Ordering::Acquire),input==b"R");
        }
    }
    #[test]
    fn status_is_strict_and_projection_is_distinct_from_receiver_ready() {
        assert_eq!(phase(b"RECEIVER_PHASE=receiving",Phase::Starting),Phase::Ready);
        assert_eq!(phase(b"RECEIVER_PROJECTION=active",Phase::Ready),Phase::Connected);
        assert_eq!(phase(b"RECEIVER_PHASE=receiving",Phase::Connected),Phase::Connected);
        assert_eq!(phase(b"RECEIVER_PROJECTION=inactive",Phase::Connected),Phase::Ready);
        assert_eq!(phase(b"RECEIVER_PHASE=error",Phase::Ready),Phase::Error);
        assert_eq!(phase(b"RECEIVER_PHASE=waiting_trusted_lan", Phase::Connected), Phase::WaitingTrustedLan);
        assert_eq!(phase(b"RECEIVER_PHASE=waiting_trusted_lan extra", Phase::Ready), Phase::Ready);
        assert_eq!(phase(b"RECEIVER_PHASE=waiting_paired_phone", Phase::Connected), Phase::WaitingPairedPhone);
        assert_eq!(phase(b"prefix RECEIVER_PHASE=receiving",Phase::Error),Phase::Error);
        assert_eq!(phase(b"RECEIVER_PHASE=receiving extra",Phase::Error),Phase::Error);
    }
}

#[cfg(test)]
mod switch_pin_tests {
    #[test]
    fn expected_peer_is_optional_but_fails_closed_when_present() {
        assert!(super::validate_expected_peer(None,42).is_ok());
        assert!(super::validate_expected_peer(Some("42"),42).is_ok());
        assert!(super::validate_expected_peer(Some("43"),42).is_err());
        assert!(super::validate_expected_peer(Some("bad"),42).is_err());
    }
}


#[cfg(test)]
mod advertisement_tests {
    use super::*;
    use std::time::{Duration, Instant};
    #[test]
    fn advertisement_is_not_projection_and_expires() {
        let now = Instant::now();
        let mut sample = AdvertisementSample::default();
        sample.update(b"RECEIVER_PHONE_ADVERTISEMENT=advertised", now);
        assert_eq!(sample.current(now), Some(Advertisement::Advertised));
        assert_eq!(Phase::Connected.label_with_advertisement(sample.current(now)), Phase::Connected.label());
        assert_eq!(Phase::WaitingPairedPhone.label_with_advertisement(sample.current(now)), Phase::WaitingPairedPhone.label());
        assert_eq!(phase(b"RECEIVER_PHONE_ADVERTISEMENT=advertised", Phase::Ready), Phase::Ready);
        sample.update(b"prefix RECEIVER_PHONE_ADVERTISEMENT=ambiguous", now);
        assert_eq!(sample.current(now), Some(Advertisement::Advertised));
        assert_eq!(sample.current(now + Duration::from_secs(6)), None);
        sample.clear();
        assert_eq!(sample.current(now), None);
    }
    #[test]
    fn strict_evidence_roundtrip() {
        for value in [Advertisement::Unavailable, Advertisement::NotObserved, Advertisement::Advertised, Advertisement::Ambiguous] {
            let line = format!("RECEIVER_PHONE_ADVERTISEMENT={}", value.token());
            assert_eq!(Advertisement::parse(line.as_bytes()), Some(value));
        }
        assert_eq!(Advertisement::parse(b"RECEIVER_PHONE_ADVERTISEMENT=offline"), None);
        assert_ne!(Phase::Ready.label_with_advertisement(Some(Advertisement::NotObserved)), Phase::Connected.label());
    }
}
