//! Private parent/child control channel. Setup launches the existing diagnostic
//! supervisor with a private stdin pipe, inherited by its live receiver child.
//! EOF requests shutdown, including if the control window process disappears.
use std::io::{self, Read};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

pub const ENABLED: &str = "CATPLAY_GUI_CONTROL_STDIN";
pub const EXPECTED_PEER: &str = "CATPLAY_GUI_EXPECTED_PEER";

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
