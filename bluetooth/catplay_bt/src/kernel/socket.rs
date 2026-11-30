//! Linux Bluetooth socket ABI. All descriptors are owned and close-on-exec.
use std::io;
use std::mem::{size_of, size_of_val};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

use macaddr::MacAddr6;
use tokio::io::unix::AsyncFd;

use crate::{AF_BLUETOOTH, BTPROTO_HCI, HCI_CHANNEL_CONTROL, MGMT_INDEX_NONE, SockAddrHci};

const BTPROTO_L2CAP: libc::c_int = 0;
const BTPROTO_RFCOMM: libc::c_int = 3;
const SOL_BLUETOOTH: libc::c_int = 274;
const BT_SECURITY: libc::c_int = 4;
pub const BT_SECURITY_MEDIUM: u8 = 2;
pub const BT_SECURITY_HIGH: u8 = 3;

#[repr(C)]
struct SockAddrL2 {
    family: libc::sa_family_t,
    psm: u16,
    address: [u8; 6],
    cid: u16,
    address_type: u8,
}

#[repr(C)]
struct SockAddrRc {
    family: libc::sa_family_t,
    address: [u8; 6],
    channel: u8,
}

pub fn to_wire(mac: MacAddr6) -> [u8; 6] {
    let mut bytes = mac.into_array();
    bytes.reverse();
    bytes
}

pub fn from_wire(mut bytes: [u8; 6]) -> MacAddr6 {
    bytes.reverse();
    MacAddr6::from(bytes)
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

fn open(kind: libc::c_int, protocol: libc::c_int) -> io::Result<OwnedFd> {
    let fd = unsafe { libc::socket(AF_BLUETOOTH, kind | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, protocol) };
    check(fd)?;
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn bind<T>(fd: &OwnedFd, address: &T) -> io::Result<()> {
    check(unsafe {
        libc::bind(
            fd.as_raw_fd(),
            (address as *const T).cast(),
            size_of_val(address) as libc::socklen_t,
        )
    })
}

fn listen(fd: OwnedFd) -> io::Result<AsyncFd<OwnedFd>> {
    check(unsafe { libc::listen(fd.as_raw_fd(), 8) })?;
    AsyncFd::new(fd)
}

async fn connect<T>(fd: OwnedFd, address: &T) -> io::Result<AsyncFd<OwnedFd>> {
    let result = unsafe {
        libc::connect(
            fd.as_raw_fd(),
            (address as *const T).cast(),
            size_of_val(address) as libc::socklen_t,
        )
    };
    if result == 0 {
        return AsyncFd::new(fd);
    }
    let error = io::Error::last_os_error();
    if !matches!(error.raw_os_error(), Some(libc::EINPROGRESS | libc::EAGAIN)) {
        return Err(error);
    }
    let fd = AsyncFd::new(fd)?;
    fd.async_io(tokio::io::Interest::WRITABLE, |fd| {
        let raw = fd.as_raw_fd();
        check_connect_ready(raw)?;
        let mut error = 0i32;
        let mut length = size_of::<i32>() as libc::socklen_t;
        check(unsafe { libc::getsockopt(raw, libc::SOL_SOCKET, libc::SO_ERROR, (&mut error as *mut i32).cast(), &mut length) })?;
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error));
        }
        // POLLOUT alone is not success: reject hangup or a lost peer.
        let mut peer = std::mem::MaybeUninit::<libc::sockaddr_storage>::uninit();
        let mut length = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        check(unsafe { libc::getpeername(raw, peer.as_mut_ptr().cast(), &mut length) })
    })
    .await?;
    Ok(fd)
}

// Tokio readiness may be speculative. Linux Bluetooth getpeername can
// succeed during BT_CONNECT, so require actual poll readiness first.
fn check_connect_ready(raw: RawFd) -> io::Result<()> {
    let mut pollfd = libc::pollfd { fd: raw, events: libc::POLLOUT, revents: 0 };
    let count = unsafe { libc::poll(&mut pollfd, 1, 0) };
    if count < 0 { return Err(io::Error::last_os_error()); }
    if count == 0 { return Err(io::ErrorKind::WouldBlock.into()); }
    if pollfd.revents & libc::POLLNVAL != 0 { return Err(io::ErrorKind::InvalidInput.into()); }
    if pollfd.revents & (libc::POLLERR | libc::POLLHUP) != 0 {
        return Err(io::ErrorKind::NotConnected.into());
    }
    if pollfd.revents & libc::POLLOUT == 0 { return Err(io::ErrorKind::WouldBlock.into()); }
    Ok(())
}

pub fn management() -> io::Result<AsyncFd<OwnedFd>> {
    let fd = open(libc::SOCK_RAW, BTPROTO_HCI)?;
    bind(
        &fd,
        &SockAddrHci {
            family: AF_BLUETOOTH as libc::sa_family_t,
            dev: MGMT_INDEX_NONE,
            channel: HCI_CHANNEL_CONTROL,
        },
    )?;
    AsyncFd::new(fd)
}

fn l2cap(mac: MacAddr6, psm: u16) -> SockAddrL2 {
    SockAddrL2 {
        family: AF_BLUETOOTH as libc::sa_family_t,
        psm: psm.to_le(),
        address: to_wire(mac),
        cid: 0,
        address_type: 0, // BR/EDR
    }
}

fn rfcomm(mac: MacAddr6, channel: u8) -> SockAddrRc {
    SockAddrRc {
        family: AF_BLUETOOTH as libc::sa_family_t,
        address: to_wire(mac),
        channel,
    }
}

pub fn sdp_listener(local: MacAddr6) -> io::Result<AsyncFd<OwnedFd>> {
    let fd = open(libc::SOCK_SEQPACKET, BTPROTO_L2CAP)?;
    bind(&fd, &l2cap(local, 1))?;
    listen(fd)
}

pub async fn sdp_connect(local: MacAddr6, peer: MacAddr6) -> io::Result<AsyncFd<OwnedFd>> {
    let fd = open(libc::SOCK_SEQPACKET, BTPROTO_L2CAP)?;
    bind(&fd, &l2cap(local, 0))?;
    connect(fd, &l2cap(peer, 1)).await
}

pub fn set_security(fd: &impl AsRawFd, level: u8) -> io::Result<()> {
    let option = [level, 0];
    check(unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            SOL_BLUETOOTH,
            BT_SECURITY,
            option.as_ptr().cast(),
            option.len() as libc::socklen_t,
        )
    })
}

fn secure_rfcomm(level: u8) -> io::Result<OwnedFd> {
    let fd = open(libc::SOCK_STREAM, BTPROTO_RFCOMM)?;
    set_security(&fd, level)?;
    Ok(fd)
}

pub fn rfcomm_listener(local: MacAddr6, channel: u8, security: u8) -> io::Result<AsyncFd<OwnedFd>> {
    let fd = secure_rfcomm(security)?;
    bind(&fd, &rfcomm(local, channel))?;
    listen(fd)
}

pub async fn rfcomm_connect(local: MacAddr6, peer: MacAddr6, channel: u8, security: u8) -> io::Result<OwnedFd> {
    let fd = secure_rfcomm(security)?;
    bind(&fd, &rfcomm(local, 0))?;
    Ok(connect(fd, &rfcomm(peer, channel)).await?.into_inner())
}

pub async fn accept(listener: &AsyncFd<OwnedFd>) -> io::Result<OwnedFd> {
    listener
        .async_io(tokio::io::Interest::READABLE, |fd| {
            let fd = unsafe {
                libc::accept4(
                    fd.as_raw_fd(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                )
            };
            check(fd)?;
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        })
        .await
}

pub async fn read_packet(socket: &AsyncFd<OwnedFd>, buffer: &mut [u8]) -> io::Result<usize> {
    socket
        .async_io(tokio::io::Interest::READABLE, |fd| {
            let length = unsafe { libc::recv(fd.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len(), 0) };
            if length < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(length as usize)
        })
        .await
}

pub async fn write_packet(socket: &AsyncFd<OwnedFd>, bytes: &[u8]) -> io::Result<()> {
    socket
        .async_io(tokio::io::Interest::WRITABLE, |fd| send(fd.as_raw_fd(), bytes))
        .await
}

fn send(fd: RawFd, bytes: &[u8]) -> io::Result<()> {
    let length = unsafe { libc::send(fd, bytes.as_ptr().cast(), bytes.len(), libc::MSG_NOSIGNAL) };
    if length < 0 {
        return Err(io::Error::last_os_error());
    }
    if length as usize != bytes.len() {
        return Err(io::Error::new(io::ErrorKind::WriteZero, "partial Bluetooth packet"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speculative_writability_requires_actual_poll_ready() {
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) }, 0);
        let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        assert!(check_connect_ready(write.as_raw_fd()).is_ok());
        let buf = [0u8; 4096];
        loop {
            if unsafe { libc::write(write.as_raw_fd(), buf.as_ptr().cast(), buf.len()) } < 0 { break; }
        }
        assert_eq!(check_connect_ready(write.as_raw_fd()).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        drop(read);
        assert_eq!(check_connect_ready(write.as_raw_fd()).unwrap_err().kind(), io::ErrorKind::NotConnected);
    }

    #[test]
    fn linux_sockaddr_layout_and_address_order() {
        assert_eq!(size_of::<SockAddrL2>(), 14);
        assert_eq!(size_of::<SockAddrRc>(), 10);
        assert_eq!(size_of::<SockAddrHci>(), 6);
        let mac = MacAddr6::new(1, 2, 3, 4, 5, 6);
        assert_eq!(to_wire(mac), [6, 5, 4, 3, 2, 1]);
        assert_eq!(from_wire(to_wire(mac)), mac);
    }
}
