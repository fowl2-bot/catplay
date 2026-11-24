//! RFC 4571 framing on a private, inherited Unix socket. The media socket
//! is never bound to a filesystem pathname or a listening network port.
use std::io::{self, Read};
use std::time::{Duration, Instant};

const MAX_RTP: usize = 65_507;
const READ_BUDGET: usize = 8;

#[derive(Debug, PartialEq, Eq)]
pub enum ReadEvent<'a> {
    Pending,
    Packet(&'a [u8]),
    Eof,
}

/// Incremental, allocation-bounded framing. The reader must be nonblocking.
/// A framing error or timeout is terminal; never scan media for resync.
/// An empty RFC 4571 record is a legal null packet, not a media packet.
pub struct FramedRtp {
    header: [u8; 2],
    header_len: usize,
    payload: Vec<u8>,
    payload_len: usize,
    expected: Option<usize>,
    max_packet: usize,
    partial_since: Option<Instant>,
    partial_timeout: Duration,
    eof: bool,
    failed: bool,
}

impl FramedRtp {
    pub fn new(max_packet: usize, partial_timeout: Duration) -> io::Result<Self> {
        if !(12..=MAX_RTP).contains(&max_packet) || partial_timeout.is_zero() || partial_timeout > Duration::from_secs(10) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid RTP framing limits"));
        }
        let mut payload = Vec::new();
        payload
            .try_reserve_exact(max_packet)
            .map_err(io::Error::other)?;
        payload.resize(max_packet, 0);
        Ok(Self {
            header: [0; 2],
            header_len: 0,
            payload,
            payload_len: 0,
            expected: None,
            max_packet,
            partial_since: None,
            partial_timeout,
            eof: false,
            failed: false,
        })
    }

    pub fn poll<'a>(&'a mut self, reader: &mut impl Read, now: Instant) -> io::Result<ReadEvent<'a>> {
        if self.failed {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "RTP framing invalidated"));
        }
        if self.eof {
            return Ok(ReadEvent::Eof);
        }
        if self
            .partial_since
            .is_some_and(|t| now.saturating_duration_since(t) >= self.partial_timeout)
        {
            return self.fail(io::ErrorKind::TimedOut, "partial RTP record expired");
        }
        for _ in 0..READ_BUDGET {
            if self.expected.is_none() {
                let n = match reader.read(&mut self.header[self.header_len..]) {
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(ReadEvent::Pending),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        self.failed = true;
                        return Err(e);
                    }
                };
                if n == 0 {
                    if self.header_len != 0 {
                        return self.fail(io::ErrorKind::UnexpectedEof, "truncated RTP record length");
                    }
                    self.eof = true;
                    return Ok(ReadEvent::Eof);
                }
                self.partial_since.get_or_insert(now);
                self.header_len += n;
                if self.header_len != 2 {
                    continue;
                }
                let expected = usize::from(u16::from_be_bytes(self.header));
                self.header_len = 0;
                if expected == 0 {
                    self.partial_since = None;
                    continue;
                }
                if !(12..=self.max_packet).contains(&expected) {
                    return self.fail(io::ErrorKind::InvalidData, "RTP record exceeds framing limits");
                }
                self.expected = Some(expected);
            }
            let expected = self.expected.expect("record length initialized");
            let n = match reader.read(&mut self.payload[self.payload_len..expected]) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(ReadEvent::Pending),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    self.failed = true;
                    return Err(e);
                }
            };
            if n == 0 {
                return self.fail(io::ErrorKind::UnexpectedEof, "truncated RTP record");
            }
            self.payload_len += n;
            if self.payload_len == expected {
                self.expected = None;
                self.payload_len = 0;
                self.partial_since = None;
                return Ok(ReadEvent::Packet(&self.payload[..expected]));
            }
        }
        Ok(ReadEvent::Pending)
    }

    fn fail<T>(&mut self, kind: io::ErrorKind, message: &'static str) -> io::Result<T> {
        self.failed = true;
        Err(io::Error::new(kind, message))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, os::unix::net::UnixStream};

    fn pair() -> (UnixStream, UnixStream, FramedRtp) {
        let (a, b) = UnixStream::pair().unwrap();
        a.set_nonblocking(true).unwrap();
        (a, b, FramedRtp::new(128, Duration::from_millis(100)).unwrap())
    }
    fn record(n: u8) -> Vec<u8> {
        let mut v = vec![0, 12];
        v.extend([n; 12]);
        v
    }
    #[test]
    fn split_header_payload_and_coalesced_records() {
        let (mut a, mut b, mut f) = pair();
        let now = Instant::now();
        let r = record(7);
        b.write_all(&r[..1]).unwrap();
        assert_eq!(f.poll(&mut a, now).unwrap(), ReadEvent::Pending);
        b.write_all(&r[1..7]).unwrap();
        assert_eq!(f.poll(&mut a, now).unwrap(), ReadEvent::Pending);
        b.write_all(&r[7..]).unwrap();
        b.write_all(&record(8)).unwrap();
        assert_eq!(f.poll(&mut a, now).unwrap(), ReadEvent::Packet(&[7; 12]));
        assert_eq!(f.poll(&mut a, now).unwrap(), ReadEvent::Packet(&[8; 12]));
        assert_eq!(f.poll(&mut a, now).unwrap(), ReadEvent::Pending);
        drop(b);
        assert_eq!(f.poll(&mut a, now).unwrap(), ReadEvent::Eof);
    }
    #[test]
    fn invalid_length_latches_failure() {
        let (mut a, mut b, mut f) = pair();
        b.write_all(&[0, 129]).unwrap();
        assert_eq!(f.poll(&mut a, Instant::now()).unwrap_err().kind(), io::ErrorKind::InvalidData);
        b.write_all(&record(9)).unwrap();
        assert!(f.poll(&mut a, Instant::now()).is_err());
    }
    #[test]
    fn timeout_is_absolute_from_first_byte() {
        let (mut a, mut b, mut f) = pair();
        let now = Instant::now();
        b.write_all(&[0]).unwrap();
        assert_eq!(f.poll(&mut a, now).unwrap(), ReadEvent::Pending);
        b.write_all(&[12, 9]).unwrap();
        assert_eq!(f.poll(&mut a, now + Duration::from_millis(90)).unwrap(), ReadEvent::Pending);
        assert_eq!(
            f.poll(&mut a, now + Duration::from_millis(100))
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
    }
    #[test]
    fn truncated_header_or_payload_is_not_clean_eof() {
        for prefix in [&[0][..], &[0, 12, 9][..]] {
            let (mut a, mut b, mut f) = pair();
            b.write_all(prefix).unwrap();
            drop(b);
            assert_eq!(f.poll(&mut a, Instant::now()).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        }
    }
    #[test]
    fn null_packets_have_work_budget() {
        let (mut a, mut b, mut f) = pair();
        b.write_all(&[0; READ_BUDGET * 2]).unwrap();
        b.write_all(&record(1)).unwrap();
        let now = Instant::now();
        assert_eq!(f.poll(&mut a, now).unwrap(), ReadEvent::Pending);
        assert_eq!(f.poll(&mut a, now).unwrap(), ReadEvent::Packet(&[1; 12]));
    }
}
