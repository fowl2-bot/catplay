use log::debug;
use std::{
    io::{self, Read, Write},
    net::{SocketAddr, ToSocketAddrs},
    sync::Mutex,
};
use std::{net::TcpStream, time::Duration};

use crate::{MfiDevice, MfiI2cError, MfiResult};

fn send_command(stream: &mut TcpStream, cmd: u8, payload: &[u8]) -> MfiResult<Vec<u8>> {
    // The wire length is 16-bit; reject rather than silently truncating a challenge.
    let len = u16::try_from(payload.len())
        .map_err(|_| MfiI2cError::UnexpectedSize(payload.len()))?
        .to_be_bytes();
    stream.write_all(&[cmd])?;
    stream.write_all(&len)?;
    stream.write_all(payload)?;

    let mut status_buf = [0u8; 1];
    stream.read_exact(&mut status_buf)?;
    if status_buf[0] > 1 {
        return Err(MfiI2cError::Other(format!("unexpected remote signer status: {}", status_buf[0])));
    }
    let ok = status_buf[0] == 0;

    let mut len_buf = [0u8; 2];
    stream.read_exact(&mut len_buf)?;
    let resp_len = u16::from_be_bytes(len_buf) as usize;

    let mut resp = vec![0u8; resp_len];
    stream.read_exact(&mut resp)?;

    if !ok {
        // Remote peers are untrusted even when configured for localhost.
        let msg = String::from_utf8(resp).map_err(|_| MfiI2cError::Other("invalid UTF-8 from remote signer".into()))?;
        return Err(MfiI2cError::Remote(msg));
    }

    Ok(resp)
}

pub struct MfiDeviceRemoteClient {
    addr: String,
    certificate: Mutex<Vec<u8>>,
}

impl MfiDeviceRemoteClient {
    pub fn new(addr: String) -> MfiResult<Self> {
        // The remote signer protocol is unauthenticated; only loopback targets
        // reached through a private tunnel are permitted.
        let _ = first_socket_addr(&addr)?;
        Ok(Self {
            addr,
            certificate: Mutex::new(Vec::new()),
        })
    }
}

fn ensure_loopback_signer_addr(addr: SocketAddr) -> io::Result<SocketAddr> {
    if !addr.ip().is_loopback() || addr.port() == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "MFi signer transport must use a nonzero loopback address; use a private tunnel",
        ));
    }
    Ok(addr)
}

fn first_socket_addr(remote: &str) -> io::Result<SocketAddr> {
    let addr = remote
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "remote signer has no socket address"))?;
    ensure_loopback_signer_addr(addr)
}

impl MfiDevice for MfiDeviceRemoteClient {
    fn read_certificate(&self) -> MfiResult<Vec<u8>> {
        let mut cached_cert = self.certificate.lock().unwrap();
        if !cached_cert.is_empty() {
            return Ok(cached_cert.clone());
        }

        let socket_addr = first_socket_addr(&self.addr)?;
        let mut stream = TcpStream::connect_timeout(&socket_addr, Duration::from_millis(1000))?;
        stream.set_write_timeout(Some(Duration::from_millis(1000)))?;
        stream.set_read_timeout(Some(Duration::from_millis(5000)))?;

        debug!("Sending MFI remote command: read certificate");
        let ret = send_command(&mut stream, 0x01, &[])?;
        debug!("Sending MFI remote command: read certificate: OK");

        *cached_cert = ret.clone();
        Ok(ret)
    }

    fn generate_challenge_response(&self, challenge: &[u8]) -> MfiResult<Vec<u8>> {
        debug!("Sending MFI remote command: generate challenge response");
        let socket_addr = first_socket_addr(&self.addr)?;
        let mut stream = TcpStream::connect_timeout(&socket_addr, Duration::from_millis(1000))?;
        stream.set_write_timeout(Some(Duration::from_millis(1000)))?;
        stream.set_read_timeout(Some(Duration::from_millis(5000)))?;

        let ret = send_command(&mut stream, 0x02, challenge)?;
        debug!("Sending MFI remote command: generate challenge response: OK");
        Ok(ret)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::TcpListener, thread};

    #[test]
    fn rejects_oversize_challenge_without_truncating_length() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut byte = [0u8; 1];
            // No command bytes should have been written.
            assert_eq!(stream.read(&mut byte).unwrap(), 0);
        });
        let mut stream = TcpStream::connect(addr).unwrap();
        let result = send_command(&mut stream, 0x02, &vec![1u8; 65536]);
        assert!(matches!(result, Err(MfiI2cError::UnexpectedSize(65536))));
        drop(stream);
        worker.join().unwrap();
    }

    fn fake_remote_response(response: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 3];
            stream.read_exact(&mut request).unwrap();
            assert_eq!(request, [1, 0, 0]);
            stream.write_all(&response).unwrap();
        });
        addr
    }

    #[test]
    fn rejects_malformed_remote_error_instead_of_unsafe_utf8() {
        let client = MfiDeviceRemoteClient::new(fake_remote_response(vec![1, 0, 2, 0xff, 0xfe])).unwrap();
        assert!(matches!(client.read_certificate(), Err(MfiI2cError::Other(_))));
    }

    #[test]
    fn rejects_unknown_remote_status() {
        let client = MfiDeviceRemoteClient::new(fake_remote_response(vec![2, 0, 0])).unwrap();
        assert!(matches!(client.read_certificate(), Err(MfiI2cError::Other(_))));
    }

    #[test]
    fn unavailable_remote_signer_is_an_error_not_a_panic() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let client = MfiDeviceRemoteClient::new(addr.to_string()).unwrap();
        assert!(matches!(client.read_certificate(), Err(MfiI2cError::Io(_))));
        assert!(matches!(client.generate_challenge_response(&[1, 2]), Err(MfiI2cError::Io(_))));
    }

    #[test]
    fn empty_remote_address_fails_without_panicking() {
        let err = first_socket_addr("").unwrap_err();
        assert!(matches!(err.kind(), io::ErrorKind::InvalidInput | io::ErrorKind::AddrNotAvailable));
    }

    #[test]
    fn rejects_non_loopback_signer_addresses() {
        for bad in ["0.0.0.0:9000", "192.168.1.10:9000", "[::]:9000", "[2001:db8::1]:9000"] {
            let err = MfiDeviceRemoteClient::new(bad.to_string())
                .err()
                .expect("should fail");
            assert!(
                matches!(err, MfiI2cError::Io(ref io_err) if io_err.kind() == io::ErrorKind::PermissionDenied),
                "{bad}: {err:?}"
            );
        }
    }

    #[test]
    fn rejects_loopback_port_zero() {
        let err = MfiDeviceRemoteClient::new("127.0.0.1:0".to_string())
            .err()
            .expect("should fail");
        assert!(matches!(err, MfiI2cError::Io(ref io_err) if io_err.kind() == io::ErrorKind::PermissionDenied));
    }
}
