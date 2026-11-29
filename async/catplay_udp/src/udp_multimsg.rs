#[cfg(target_os = "linux")]
use libc::{iovec, mmsghdr, msghdr, sendmmsg, sockaddr_storage};
#[cfg(not(target_os = "linux"))]
use std::net::UdpSocket;
use std::{io, net::SocketAddr};
#[cfg(target_os = "linux")]
use std::{mem::MaybeUninit, os::fd::AsRawFd};

#[cfg(target_os = "linux")]
use super::{sockaddr_storage_to_std, socketaddr_to_storage};

#[cfg(target_os = "linux")]
const IOV_MAX: usize = 128;

/// Implements missing recvmmsg/sendmmsg functions from standard library to reduce overhead of RTP streaming.
pub trait UdpSender {
    /// Writes as many datagrams as possible into the socket and
    /// returns the number of datagrams that were successfuly sent.
    ///
    /// Datagrams past that success index may be retried again in another call if desired.
    ///
    /// If peer is `None`, it is assumed that `connect()` was called and the system will use that address instead.
    fn sendmmsg(&self, bufs: &[&[u8]], peer: Option<SocketAddr>) -> io::Result<usize>;

    /// Reads as many messages as possible into user buffers, runs a callback on each(sliced to the real size of data), and returns `true` if
    /// there is more data to read or `false` if everything was read.
    fn recvmmsg<F>(&self, bufs: &mut [&mut [u8]], on_data: &mut F) -> io::Result<bool>
    where
        F: FnMut(&mut [u8], Option<SocketAddr>);
}

#[cfg(target_os = "linux")]
fn sendmmsg_parts(fd: &dyn AsRawFd, bufs: &[&[u8]], peer: Option<SocketAddr>) -> io::Result<usize> {
    let iov_size = bufs.len().min(IOV_MAX);

    let mut iovecs: [_; IOV_MAX] = [MaybeUninit::<iovec>::uninit(); IOV_MAX];
    let mut hdrs: [_; IOV_MAX] = [MaybeUninit::<mmsghdr>::uninit(); IOV_MAX];
    let mut names: [_; IOV_MAX] = [MaybeUninit::<sockaddr_storage>::uninit(); IOV_MAX];

    let (peer_storage, peer_len) = if let Some(addr) = peer {
        let (storage, len) = socketaddr_to_storage(&addr);
        (Some(storage), len)
    } else {
        (None, 0)
    };

    for i in 0..iov_size {
        let buf = bufs[i];

        iovecs[i].write(iovec {
            iov_base: buf.as_ptr() as *mut _,
            iov_len: buf.len(),
        });

        let (msg_name, msg_namelen) = if let Some(storage) = peer_storage {
            names[i].write(storage);
            (names[i].as_mut_ptr() as *mut _, peer_len)
        } else {
            (std::ptr::null_mut(), 0)
        };

        hdrs[i].write(mmsghdr {
            msg_hdr: msghdr {
                msg_name,
                msg_namelen,
                msg_iov: iovecs[i].as_mut_ptr(),
                msg_iovlen: 1,
                msg_control: std::ptr::null_mut(),
                msg_controllen: 0,
                msg_flags: 0,
            },
            msg_len: 0,
        });
    }

    let ret = unsafe {
        sendmmsg(
            fd.as_raw_fd(),
            hdrs.as_mut_ptr() as *mut mmsghdr,
            iov_size as u32,
            libc::MSG_DONTWAIT as _,
        )
    };

    if ret < 0 {
        let err: io::Error = std::io::Error::last_os_error();
        if let Some(libc::EWOULDBLOCK) = err.raw_os_error() {
            return Ok(0); // nothing was written
        } else {
            return Err(err);
        }
    }

    Ok(ret as usize)
}

#[cfg(target_os = "linux")]
impl<S: AsRawFd> UdpSender for S {
    fn sendmmsg(&self, bufs: &[&[u8]], peer: Option<SocketAddr>) -> io::Result<usize> {
        if bufs.is_empty() {
            return Ok(0);
        }

        let mut total_sent = 0;

        for chunk in bufs.chunks(IOV_MAX) {
            let sent = sendmmsg_parts(self, chunk, peer)?;
            total_sent += sent;

            // if we sent less datagrams than the amount in chunk, the socket cannot accept any more datagrams at this time so stop
            if sent < chunk.len() {
                break;
            }
        }

        Ok(total_sent)
    }

    fn recvmmsg<F>(&self, bufs: &mut [&mut [u8]], on_data: &mut F) -> io::Result<bool>
    where
        F: FnMut(&mut [u8], Option<SocketAddr>),
    {
        if bufs.is_empty() {
            return Ok(false);
        }
        let mut iovecs: [_; IOV_MAX] = [MaybeUninit::<iovec>::uninit(); IOV_MAX];
        let mut addrs = [MaybeUninit::<sockaddr_storage>::uninit(); IOV_MAX];
        let mut hdrs = [MaybeUninit::<mmsghdr>::uninit(); IOV_MAX];

        let iov_size = bufs.len().min(IOV_MAX);

        for i in 0..iov_size {
            let buf = unsafe { &mut *bufs.as_mut_ptr().add(i) };

            iovecs[i].write(iovec {
                iov_base: buf.as_mut_ptr() as *mut _,
                iov_len: buf.len(),
            });

            let hdr = mmsghdr {
                msg_hdr: libc::msghdr {
                    msg_name: addrs[i].as_mut_ptr() as *mut _,
                    msg_namelen: std::mem::size_of::<sockaddr_storage>() as _,
                    msg_iov: iovecs[i].as_mut_ptr(),
                    msg_iovlen: 1,
                    msg_control: std::ptr::null_mut(),
                    msg_controllen: 0,
                    msg_flags: 0,
                },
                msg_len: 0,
            };
            hdrs[i].write(hdr);
        }

        let ret = unsafe {
            libc::recvmmsg(
                self.as_raw_fd(),
                hdrs.as_mut_ptr() as *mut mmsghdr,
                iov_size as u32,
                libc::MSG_DONTWAIT as _,
                std::ptr::null_mut(),
            )
        };

        if ret == 0 {
            return Ok(false); // no more data
        }

        if ret < 0 {
            let err: io::Error = std::io::Error::last_os_error();
            if let Some(libc::EWOULDBLOCK) = err.raw_os_error() {
                return Ok(false); // no more data
            } else {
                return Err(err);
            }
        }

        let received = ret as usize;
        for i in 0..received {
            let len = unsafe { hdrs[i].assume_init_ref().msg_len } as usize;
            let peer = unsafe { addrs[i].assume_init_ref() };
            let peer = sockaddr_storage_to_std(peer);

            let data = &mut bufs[i][..len];
            on_data(data, peer);
        }

        Ok(true) // more data
    }
}

/// Portable fallback for a nonblocking UDP socket. Retains datagram
/// boundaries and reports the successfully sent prefix (including empty
/// datagrams). A hard error before any progress is returned to the caller.
#[cfg(not(target_os = "linux"))]
impl UdpSender for UdpSocket {
    fn sendmmsg(&self, bufs: &[&[u8]], peer: Option<SocketAddr>) -> io::Result<usize> {
        let mut count = 0;
        for buf in bufs {
            let result = match peer {
                Some(addr) => self.send_to(buf, addr),
                None => self.send(buf),
            };
            match result {
                Ok(n) if n == buf.len() => count += 1,
                Ok(_) => {
                    return if count > 0 {
                        Ok(count)
                    } else {
                        Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "partial UDP datagram",
                        ))
                    };
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock || count > 0 => break,
                Err(e) => return Err(e),
            }
        }
        Ok(count)
    }

    fn recvmmsg<F>(&self, bufs: &mut [&mut [u8]], on_data: &mut F) -> io::Result<bool>
    where
        F: FnMut(&mut [u8], Option<SocketAddr>),
    {
        // A full-size scratch datagram avoids Winsock WSAEMSGSIZE on
        // caller buffers smaller than the received packet. Match Linux
        // recvmmsg's existing clipped-delivery behavior.
        let mut scratch = [0u8; 65536];
        for buf in bufs.iter_mut().take(128) {
            match self.recv_from(&mut scratch) {
                Ok((n, peer)) => {
                    let n = n.min(buf.len());
                    buf[..n].copy_from_slice(&scratch[..n]);
                    on_data(&mut buf[..n], Some(peer));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(e) => return Err(e),
            }
        }
        Ok(!bufs.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::UdpSocket;
    use std::time::{Duration, Instant};

    fn drain(socket: &UdpSocket, expected: usize) -> Vec<(Vec<u8>, Option<SocketAddr>)> {
        let mut packets = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while packets.len() < expected && Instant::now() < deadline {
            let mut a = [0u8; 8];
            let mut b = [0u8; 8];
            let mut bufs = [&mut a[..], &mut b[..]];
            socket
                .recvmmsg(&mut bufs, &mut |data, peer| {
                    packets.push((data.to_vec(), peer))
                })
                .unwrap();
            if packets.len() < expected {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        packets
    }
    fn roundtrip(addr: &str) {
        let sender = UdpSocket::bind(addr).unwrap();
        let receiver = UdpSocket::bind(addr).unwrap();
        sender.set_nonblocking(true).unwrap();
        receiver.set_nonblocking(true).unwrap();
        let local = sender.local_addr().unwrap();
        let peer = receiver.local_addr().unwrap();
        let large = [0x5a; 32];
        assert_eq!(sender.sendmmsg(&[], Some(peer)).unwrap(), 0);
        assert_eq!(
            sender.sendmmsg(&[b"one", b"", &large], Some(peer)).unwrap(),
            3
        );
        let received = drain(&receiver, 3);
        assert_eq!(
            received,
            vec![
                (b"one".to_vec(), Some(local)),
                (vec![], Some(local)),
                (vec![0x5a; 8], Some(local))
            ]
        );
        sender.connect(peer).unwrap();
        receiver.connect(local).unwrap();
        assert_eq!(sender.sendmmsg(&[b"two", b"three"], None).unwrap(), 2);
        assert_eq!(
            drain(&receiver, 2),
            vec![
                (b"two".to_vec(), Some(local)),
                (b"three".to_vec(), Some(local))
            ]
        );
        let mut bufs: [&mut [u8]; 0] = [];
        assert!(
            !receiver
                .recvmmsg(&mut bufs, &mut |_, _| panic!("unexpected datagram"))
                .unwrap()
        );
    }
    #[test]
    fn ipv4_batch_and_peer_identity() {
        roundtrip("127.0.0.1:0");
    }
    #[test]
    fn ipv6_batch_and_peer_identity() {
        roundtrip("[::1]:0");
    }
    #[test]
    fn send_reports_prefix_when_later_datagram_is_oversized() {
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        sender.set_nonblocking(true).unwrap();
        receiver.set_nonblocking(true).unwrap();
        let peer = receiver.local_addr().unwrap();
        let oversized = vec![1; 65536];
        assert_eq!(
            sender
                .sendmmsg(&[b"ok", &oversized, b"not sent"], Some(peer))
                .unwrap(),
            1
        );
        assert_eq!(
            drain(&receiver, 1),
            vec![(b"ok".to_vec(), Some(sender.local_addr().unwrap()))]
        );
        assert!(sender.sendmmsg(&[&oversized], Some(peer)).is_err());
    }
}
