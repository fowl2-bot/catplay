//! Bounded, nonblocking reads from an already accepted TCP media socket.
//! The owner checks authenticated control endpoint binding before adopting it.
//! No listener, task, or implicit authority is created.
use std::io::{self, Read};
use std::net::{Shutdown, TcpStream};

const CHUNK_BYTES: usize = 16 * 1024;

pub enum SocketRead<'a> {
    Pending,
    Data(&'a [u8]),
    Eof,
}

/// Sole socket owner. Does not clone the TCP handle. Closing the owner
/// shuts down the connection even when a read error occurred.
pub struct MediaSocket {
    stream: Option<TcpStream>,
    scratch: Box<[u8; CHUNK_BYTES]>,
}

impl MediaSocket {
    pub fn adopt(stream: TcpStream) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream: Some(stream),
            scratch: Box::new([0; CHUNK_BYTES]),
        })
    }

    pub fn close(&mut self) {
        if let Some(stream) = self.stream.take() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    pub fn is_closed(&self) -> bool {
        self.stream.is_none()
    }

    /// A single read; never waits and never exceeds caller's remaining
    /// input budget. Interrupted reads are retried on a later poll.
    pub fn read(&mut self, remaining: usize) -> io::Result<SocketRead<'_>> {
        if remaining == 0 {
            self.close();
            return Err(io::Error::new(io::ErrorKind::InvalidData, "media input budget exhausted"));
        }
        let Some(stream) = self.stream.as_mut() else {
            return Ok(SocketRead::Eof);
        };
        let len = remaining.min(CHUNK_BYTES);
        match stream.read(&mut self.scratch[..len]) {
            Ok(0) => {
                self.close();
                Ok(SocketRead::Eof)
            }
            Ok(n) => Ok(SocketRead::Data(&self.scratch[..n])),
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => Ok(SocketRead::Pending),
            Err(e) => {
                self.close();
                Err(e)
            }
        }
    }
}

impl Drop for MediaSocket {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Write,
        net::{Ipv4Addr, TcpListener},
        time::{Duration, Instant},
    };
    fn pair() -> (MediaSocket, TcpStream) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let tx = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (rx, _) = listener.accept().unwrap();
        (MediaSocket::adopt(rx).unwrap(), tx)
    }
    fn receive(socket: &mut MediaSocket, limit: usize) -> Vec<u8> {
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut result = Vec::new();
        while result.len() < limit {
            match socket.read(limit - result.len()).unwrap() {
                SocketRead::Data(b) => result.extend_from_slice(b),
                SocketRead::Pending if Instant::now() < deadline => std::thread::yield_now(),
                _ => panic!("no data"),
            }
        }
        result
    }
    #[test]
    fn bounded_nonblocking_reads_and_close() {
        let (mut rx, mut tx) = pair();
        assert!(matches!(rx.read(10).unwrap(), SocketRead::Pending));
        tx.write_all(&[1, 2, 3, 4]).unwrap();
        assert_eq!(receive(&mut rx, 2), [1, 2]);
        assert_eq!(receive(&mut rx, 2), [3, 4]);
        rx.close();
        assert!(rx.is_closed());
        tx.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        assert_eq!(tx.read(&mut [0; 1]).unwrap(), 0);
    }
    #[test]
    fn budget_exhaustion_closes_without_reading() {
        let (mut rx, _tx) = pair();
        assert_eq!(rx.read(0).err().unwrap().kind(), io::ErrorKind::InvalidData);
        assert!(rx.is_closed());
    }
    #[test]
    fn eof_and_drop_close_connection() {
        let (mut rx, tx) = pair();
        tx.shutdown(Shutdown::Write).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            match rx.read(1).unwrap() {
                SocketRead::Eof => break,
                SocketRead::Pending if Instant::now() < deadline => std::thread::yield_now(),
                _ => panic!("expected EOF"),
            }
        }
        assert!(rx.is_closed());
        let (rx, mut tx) = pair();
        drop(rx);
        tx.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        assert_eq!(tx.read(&mut [0; 1]).unwrap(), 0);
    }
}
