use log::{debug, warn};
use socket2::{Domain, SockAddr, Socket, Type};
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
#[cfg(test)]
use std::sync::atomic::AtomicBool;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::thread;
use std::time::{Duration, Instant};

use crate::MfiDevice;

// Even a localhost-only signing service must not allow an unbounded number
// of idle connections to exhaust threads or file descriptors.
const MAX_MFI_CLIENTS: usize = 16;
const MFI_CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(5);

struct MfiClientSlot(Arc<AtomicUsize>);

impl MfiClientSlot {
    fn acquire(active: &Arc<AtomicUsize>) -> Option<Self> {
        active
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < MAX_MFI_CLIENTS).then_some(count + 1)
            })
            .ok()
            .map(|_| Self(Arc::clone(active)))
    }
}

impl Drop for MfiClientSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn write_mfi_response(mut stream: impl Write, status: u8, data: &[u8]) -> io::Result<()> {
    let size =
        u16::try_from(data.len()).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "signer response exceeds 16-bit wire length"))?;
    stream.write_all(&[status])?;
    stream.write_all(&size.to_be_bytes())?;
    stream.write_all(data)
}

fn handle_mfi_server_client(mut stream: TcpStream, mfi_device: Arc<dyn MfiDevice>) {
    // Read and write calls should not hold a worker indefinitely when a
    // peer stalls after connecting, or disappears partway through a frame.
    if let Err(err) = stream.set_read_timeout(Some(MFI_CLIENT_IO_TIMEOUT)) {
        warn!("Could not set MFi client receive timeout: {err}");
        return;
    }
    if let Err(err) = stream.set_write_timeout(Some(MFI_CLIENT_IO_TIMEOUT)) {
        warn!("Could not set MFi client send timeout: {err}");
        return;
    }
    let mut buffer = [0; 1024];

    loop {
        if stream.read_exact(&mut buffer[..3]).is_err() {
            debug!("Client disconnected");
            break;
        }

        let cmd = buffer[0];
        let len = u16::from_be_bytes([buffer[1], buffer[2]]) as usize;

        if len > buffer.len() || stream.read_exact(&mut buffer[..len]).is_err() {
            warn!("Failed to parse payload");
            break;
        }

        let payload = &buffer[..len];
        let response = match cmd {
            0x01 => {
                // Read certificate
                debug!("Responding to certificate request");
                mfi_device.read_certificate()
            }
            0x02 => {
                // Generate challenge response
                let start = Instant::now();
                debug!("Generating challenge-response: started");
                let buf = mfi_device.generate_challenge_response(payload);
                debug!("Generating challenge-response: done in {}ms", start.elapsed().as_millis());
                buf
            }
            _ => Err("Unknown command".into()),
        };

        let (status, data) = match response {
            Ok(data) => (0u8, data),
            Err(e) => {
                warn!("Failed to process MFI command: {}", e);
                (1u8, e.to_string().into_bytes())
            }
        };
        let (status, data) = if data.len() > u16::MAX as usize {
            warn!("MFI response exceeds protocol limit");
            (1u8, b"signer response too large".as_slice())
        } else {
            (status, data.as_slice())
        };
        if let Err(err) = write_mfi_response(&mut stream, status, data) {
            debug!("MFI client response write failed: {err}");
            break;
        }
    }
}

pub struct MfiDeviceServer {
    addr: String,
    device: Arc<dyn MfiDevice>,
    listener: Option<TcpListener>,
}

impl MfiDeviceServer {
    pub fn new(addr: String, device: Arc<dyn MfiDevice>) -> Self {
        Self {
            addr,
            device,
            listener: None,
        }
    }

    pub fn bind(&mut self) -> Result<(), io::Error> {
        let mut last_err = None;

        for addr in self.addr.to_socket_addrs()? {
            if !addr.ip().is_loopback() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "MFi signer transport must bind a loopback address; use a private tunnel",
                ));
            }
            let socket = Socket::new(Domain::for_address(addr), Type::STREAM, None)?;
            socket.set_reuse_address(true)?;

            let sock_addr = SockAddr::from(addr);
            match socket.bind(&sock_addr) {
                Ok(()) => {
                    socket.listen(128)?;
                    self.listener = Some(socket.into());
                    return Ok(());
                }
                Err(err) => {
                    last_err = Some(err);
                }
            }
        }

        Err(last_err.unwrap_or_else(|| io::Error::new(io::ErrorKind::AddrNotAvailable, "failed to resolve bind address")))
    }

    pub fn listen(&mut self) -> Result<(), io::Error> {
        let listener = self
            .listener
            .take()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "MFi server must bind before listen"))?;
        debug!("Server listening on {}", self.addr);
        let active = Arc::new(AtomicUsize::new(0));

        for stream in listener.incoming() {
            match stream {
                Ok(stream) => {
                    let Some(_slot) = MfiClientSlot::acquire(&active) else {
                        warn!("MFI signer client limit reached, rejecting connection");
                        continue;
                    };
                    let mfi_clone = self.device.clone();
                    thread::spawn(move || {
                        let _slot = _slot;
                        handle_mfi_server_client(stream, mfi_clone);
                    });
                }
                Err(e) => {
                    warn!("Server error: {}", e);
                }
            }
        }

        Ok(())
    }
}

/// Offline-only loopback signer transport for tests and local validation.
///
/// Binds `127.0.0.1:0`, serves the provided [`MfiDevice`] over the existing
/// unauthenticated TCP protocol, and stops accepting new connections when
/// dropped. This is intentionally loopback-only: the protocol has no peer
/// authentication and must never be exposed on a public listener.
#[cfg(test)]
pub struct OfflineLoopbackSigner {
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

#[cfg(test)]
impl OfflineLoopbackSigner {
    pub fn start(device: Arc<dyn MfiDevice>) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        if !addr.ip().is_loopback() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "offline signer transport must bind loopback",
            ));
        }

        let stop = Arc::new(AtomicBool::new(false));
        let stop_worker = Arc::clone(&stop);
        let active = Arc::new(AtomicUsize::new(0));
        let thread = thread::spawn(move || {
            while !stop_worker.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let Some(_slot) = MfiClientSlot::acquire(&active) else {
                            warn!("MFI signer client limit reached, rejecting connection");
                            continue;
                        };
                        let mfi_clone = device.clone();
                        thread::spawn(move || {
                            let _slot = _slot;
                            handle_mfi_server_client(stream, mfi_clone);
                        });
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                    Err(err) => {
                        if !stop_worker.load(Ordering::Acquire) {
                            warn!("Offline MFI signer accept error: {err}");
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        });

        Ok(Self {
            addr,
            stop,
            thread: Some(thread),
        })
    }

    pub fn addr(&self) -> std::net::SocketAddr {
        self.addr
    }
}

#[cfg(test)]
impl Drop for OfflineLoopbackSigner {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MfiResult, server::MfiDeviceRemoteClient};

    // A synthetic signer proves loopback RPC works without any Apple identity,
    // I2C hardware, dongle, or production secrets.
    struct FakeSigner;

    impl MfiDevice for FakeSigner {
        fn read_certificate(&self) -> MfiResult<Vec<u8>> {
            Ok(vec![0x01, 0x02, 0x03])
        }

        fn generate_challenge_response(&self, challenge: &[u8]) -> MfiResult<Vec<u8>> {
            Ok(challenge.iter().rev().copied().collect())
        }
    }

    #[test]
    fn unbound_listener_returns_error() {
        let mut server = MfiDeviceServer::new("127.0.0.1:0".into(), Arc::new(FakeSigner));
        assert_eq!(server.listen().unwrap_err().kind(), io::ErrorKind::NotConnected);
    }

    #[test]
    fn client_limit_is_bounded_and_released_on_drop() {
        let active = Arc::new(AtomicUsize::new(0));
        let slots: Vec<_> = (0..MAX_MFI_CLIENTS)
            .map(|_| MfiClientSlot::acquire(&active).unwrap())
            .collect();
        assert_eq!(active.load(Ordering::Acquire), MAX_MFI_CLIENTS);
        assert!(MfiClientSlot::acquire(&active).is_none());
        drop(slots);
        assert_eq!(active.load(Ordering::Acquire), 0);
        let _one = MfiClientSlot::acquire(&active).unwrap();
        assert_eq!(active.load(Ordering::Acquire), 1);
    }

    #[test]
    fn response_framing_rejects_oversize_before_writing() {
        let mut output = Vec::new();
        write_mfi_response(&mut output, 0, b"abc").unwrap();
        assert_eq!(output, [0, 0, 3, b'a', b'b', b'c']);
        output.clear();
        let err = write_mfi_response(&mut output, 0, &vec![0xff; 65536]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(output.is_empty());
    }

    #[test]
    fn oversized_signer_certificate_returns_protocol_error_not_truncated_length() {
        struct Oversize;
        impl MfiDevice for Oversize {
            fn read_certificate(&self) -> MfiResult<Vec<u8>> {
                Ok(vec![0; 65536])
            }
            fn generate_challenge_response(&self, _: &[u8]) -> MfiResult<Vec<u8>> {
                Ok(Vec::new())
            }
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let worker = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            handle_mfi_server_client(stream, Arc::new(Oversize));
        });
        let client = MfiDeviceRemoteClient::new(addr.to_string()).unwrap();
        assert!(matches!(client.read_certificate(), Err(crate::MfiI2cError::Remote(_))));
        worker.join().unwrap();
    }

    #[test]
    fn loopback_listener_accepts_local_mfi_rpc_clients() {
        let signer: Arc<dyn MfiDevice> = Arc::new(FakeSigner);
        let mut server = MfiDeviceServer::new("127.0.0.1:0".into(), signer.clone());
        server.bind().expect("bind loopback listener");
        let listener = server.listener.take().unwrap();
        let addr = listener.local_addr().unwrap();
        assert!(addr.ip().is_loopback());

        let worker = thread::spawn(move || {
            // The reference client opens one connection per uncached command.
            for _ in 0..2 {
                let (stream, _) = listener.accept().expect("receive loopback client");
                handle_mfi_server_client(stream, signer.clone());
            }
        });

        let client = MfiDeviceRemoteClient::new(addr.to_string()).unwrap();
        assert_eq!(client.read_certificate().unwrap(), vec![0x01, 0x02, 0x03]);
        assert_eq!(client.generate_challenge_response(&[4, 5, 6]).unwrap(), vec![6, 5, 4]);
        worker.join().unwrap();
    }

    #[test]
    fn server_bind_rejects_non_loopback_addresses() {
        let signer: Arc<dyn MfiDevice> = Arc::new(FakeSigner);
        for bad in ["0.0.0.0:0", "192.168.1.10:9000", "[::]:0"] {
            let mut server = MfiDeviceServer::new(bad.into(), signer.clone());
            let err = server.bind().unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{bad}: {err}");
        }
    }

    #[test]
    fn listen_before_bind_returns_explicit_error() {
        let signer: Arc<dyn MfiDevice> = Arc::new(FakeSigner);
        let mut server = MfiDeviceServer::new("127.0.0.1:0".into(), signer);
        let err = server.listen().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotConnected);
    }

    #[test]
    fn offline_loopback_mock_serves_signer_transport() {
        let mock = OfflineLoopbackSigner::start(Arc::new(FakeSigner)).unwrap();
        assert!(mock.addr().ip().is_loopback());
        assert_ne!(mock.addr().port(), 0);

        let client = MfiDeviceRemoteClient::new(mock.addr().to_string()).unwrap();
        assert_eq!(client.read_certificate().unwrap(), vec![0x01, 0x02, 0x03]);
        assert_eq!(client.generate_challenge_response(&[9, 8, 7]).unwrap(), vec![7, 8, 9]);
        // Cached certificate should still be readable after server interaction.
        assert_eq!(client.read_certificate().unwrap(), vec![0x01, 0x02, 0x03]);
    }

    #[test]
    fn offline_loopback_mock_failure_after_drop_is_explicit() {
        let mock = OfflineLoopbackSigner::start(Arc::new(FakeSigner)).unwrap();
        let addr = mock.addr();
        drop(mock);
        // Give the accept thread a moment to observe stop; connect should fail
        // with a transport IO error rather than hanging or panicking.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            let client = MfiDeviceRemoteClient::new(addr.to_string()).unwrap();
            match client.read_certificate() {
                Err(crate::MfiI2cError::Io(_)) => break,
                Err(other) => panic!("unexpected error after mock drop: {other:?}"),
                Ok(_) if std::time::Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                Ok(_) => panic!("mock still accepted after drop"),
            }
        }
    }

    #[test]
    fn offline_loopback_mock_surfaces_signer_errors() {
        struct FailingSigner;
        impl MfiDevice for FailingSigner {
            fn read_certificate(&self) -> MfiResult<Vec<u8>> {
                Err(crate::MfiI2cError::Other("synthetic cert failure".into()))
            }
            fn generate_challenge_response(&self, _: &[u8]) -> MfiResult<Vec<u8>> {
                Err(crate::MfiI2cError::Other("synthetic sign failure".into()))
            }
        }

        let mock = OfflineLoopbackSigner::start(Arc::new(FailingSigner)).unwrap();
        let client = MfiDeviceRemoteClient::new(mock.addr().to_string()).unwrap();
        assert!(matches!(client.read_certificate(), Err(crate::MfiI2cError::Remote(msg)) if msg.contains("synthetic cert failure")));
        assert!(matches!(
            client.generate_challenge_response(&[1]),
            Err(crate::MfiI2cError::Remote(msg)) if msg.contains("synthetic sign failure")
        ));
    }
}
