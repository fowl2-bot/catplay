//! Sole writer for a newly negotiated, dedicated screen transport.
//! This is not a queue shared with CarPlay: dropping already serialized
//! ciphertext while continuing the same stream can desynchronize the cipher.
use super::Error;
use std::{
    io::{ErrorKind, Write},
    net::{Shutdown, TcpStream},
    time::Instant,
};

const MAX_WIRE_BYTES: usize = 2 * 1024 * 1024;
const MAX_WRITE_CHUNK: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteIdentity {
    pub epoch: u64,
    pub pts: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteProgress {
    Idle,
    Pending,
    Complete(WriteIdentity),
}

struct Pending {
    identity: WriteIdentity,
    bytes: Vec<u8>,
    offset: usize,
}

/// Holds the actual socket, not just a serializer queue. The permission
/// callback must be supplied by the serialized source owner. Revocation
/// closes the whole transport; queued kernel bytes cannot be recalled.
pub struct ScreenWireWriter {
    socket: Option<TcpStream>,
    pending: Option<Pending>,
    epoch: u64,
}

impl ScreenWireWriter {
    pub fn adopt(socket: TcpStream, epoch: u64) -> Result<Self, Error> {
        if epoch == 0 || socket.set_nonblocking(true).is_err() {
            let _ = socket.shutdown(Shutdown::Both);
            return Err(Error::Header);
        }
        Ok(Self {
            socket: Some(socket),
            pending: None,
            epoch,
        })
    }

    pub fn is_closed(&self) -> bool {
        self.socket.is_none()
    }
    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }
    pub fn pending_bytes(&self) -> usize {
        self.pending
            .as_ref()
            .map_or(0, |p| p.bytes.len() - p.offset)
    }

    pub fn close(&mut self) {
        self.pending.take();
        if let Some(socket) = self.socket.take() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }

    /// Accept only a single already serialized configuration/picture
    /// batch, including all framing and authentication bytes.
    pub fn stage(&mut self, identity: WriteIdentity, bytes: Vec<u8>) -> Result<(), Error> {
        let error = if self.is_closed() || identity.epoch != self.epoch {
            Some(Error::Epoch)
        } else if self.pending.is_some() || bytes.is_empty() || bytes.capacity() > MAX_WIRE_BYTES {
            Some(Error::Budget)
        } else {
            None
        };
        if let Some(error) = error {
            self.close();
            return Err(error);
        }
        self.pending = Some(Pending {
            identity,
            bytes,
            offset: 0,
        });
        Ok(())
    }

    /// Make at most one nonblocking write syscall. Check actual monotonic
    /// time immediately before the syscall, not a timestamp captured when
    /// the picture was queued. Never retry a write after revocation.
    pub fn flush(&mut self, mut check: impl FnMut(WriteIdentity, Instant) -> Result<(), Error>) -> Result<WriteProgress, Error> {
        if self.is_closed() {
            return Err(Error::Epoch);
        }
        let Some(p) = self.pending.as_mut() else {
            return Ok(WriteProgress::Idle);
        };
        if let Err(error) = check(p.identity, Instant::now()) {
            self.close();
            return Err(error);
        }
        let end = p.offset.saturating_add(MAX_WRITE_CHUNK).min(p.bytes.len());
        let result = self
            .socket
            .as_mut()
            .expect("open socket")
            .write(&p.bytes[p.offset..end]);
        match result {
            Ok(0) => {
                self.close();
                Err(Error::Header)
            }
            Ok(n) => {
                p.offset += n;
                if p.offset == p.bytes.len() {
                    let identity = p.identity;
                    self.pending = None;
                    Ok(WriteProgress::Complete(identity))
                } else {
                    Ok(WriteProgress::Pending)
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => Ok(WriteProgress::Pending),
            Err(_) => {
                self.close();
                Err(Error::Header)
            }
        }
    }
}

impl Drop for ScreenWireWriter {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Read,
        net::{Ipv4Addr, TcpListener},
        time::Duration,
    };
    fn pair() -> (ScreenWireWriter, TcpStream) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (writer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        (ScreenWireWriter::adopt(writer, 42).unwrap(), peer)
    }
    fn identity() -> WriteIdentity {
        WriteIdentity {
            epoch: 42,
            pts: Instant::now(),
        }
    }
    #[test]
    fn denied_before_first_write_closes_without_leaking_bytes() {
        let (mut w, mut peer) = pair();
        w.stage(identity(), vec![1; 1024]).unwrap();
        assert_eq!(w.flush(|_, _| Err(Error::Permission)), Err(Error::Permission));
        assert!(w.is_closed());
        assert_eq!(peer.read(&mut [0; 1]).unwrap(), 0);
    }
    #[test]
    fn revoked_after_partial_write_never_sends_remaining_ciphertext() {
        let (mut w, mut peer) = pair();
        let id = identity();
        w.stage(id, vec![42; MAX_WRITE_CHUNK * 2]).unwrap();
        let mut checks = 0;
        // The syscall may write less than the allowed chunk.
        let before = w.pending_bytes();
        assert_eq!(
            w.flush(|i, now| {
                assert_eq!(i, id);
                assert!(now >= id.pts);
                checks += 1;
                Ok(())
            })
            .unwrap(),
            WriteProgress::Pending
        );
        let sent = before - w.pending_bytes();
        assert!(sent <= MAX_WRITE_CHUNK);
        assert_eq!(
            w.flush(|_, _| {
                checks += 1;
                Err(Error::Permission)
            }),
            Err(Error::Permission)
        );
        assert_eq!(checks, 2);
        let mut received = Vec::new();
        peer.read_to_end(&mut received).unwrap();
        assert_eq!(received, vec![42; sent]);
        assert!(w.is_closed());
    }
    #[test]
    fn completion_releases_exact_identity_and_next_batch_is_serialized() {
        let (mut w, mut peer) = pair();
        let id = identity();
        w.stage(id, vec![7; 100]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            match w
                .flush(|i, _| {
                    assert_eq!(i, id);
                    Ok(())
                })
                .unwrap()
            {
                WriteProgress::Complete(i) => {
                    assert_eq!(i, id);
                    break;
                }
                WriteProgress::Pending if Instant::now() < deadline => std::thread::yield_now(),
                _ => panic!("no progress"),
            }
        }
        assert!(!w.has_pending());
        let mut buf = [0; 100];
        peer.read_exact(&mut buf).unwrap();
        assert_eq!(buf, [7; 100]);
        assert_eq!(w.flush(|_, _| panic!("idle must not write")).unwrap(), WriteProgress::Idle);
        w.close();
        assert_eq!(peer.read(&mut [0; 1]).unwrap(), 0);
    }
    #[test]
    fn stale_epoch_and_second_pending_batch_are_terminal() {
        let (mut w, _) = pair();
        let mut id = identity();
        id.epoch = 43;
        assert_eq!(w.stage(id, vec![1]), Err(Error::Epoch));
        assert!(w.is_closed());
        let (mut w, _) = pair();
        w.stage(identity(), vec![1]).unwrap();
        assert_eq!(w.stage(identity(), vec![2]), Err(Error::Budget));
        assert!(w.is_closed());
    }
}
